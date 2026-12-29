//! PDF viewer: continuously scrolling pages with highlighted hits.
//!
//! A background thread opens documents and draws pages. It only ever gets one request; `render`
//! decides which one is next, based on what is visible right now. Outdated requests therefore
//! never come into existence.

use std::{
    collections::HashMap,
    ops::Range,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use async_channel::Sender;
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Disableable, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    menu::ContextMenuExt,
    scroll::Scrollbar,
    tooltip::Tooltip,
    v_flex,
};

use crate::{
    app::Copy,
    pdf::{Document, OpenError, PageGeometry, Rect},
    platform::SHORTCUT,
};

/// Margin around the pages and gap between them.
const PAD: f32 = 16.;
const GAP: f32 = 12.;
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 6.;
/// Limit per page image; beyond it the page gets blurry instead of filling the memory.
const MAX_PIXELS: f32 = 24e6;
const CACHE_BYTES: usize = 160 << 20;
const SELECTION: u32 = 0x2f7cf65c;

type Marks = Rc<Vec<(usize, Vec<Rect>)>>;

/// `key` stands for one loaded version of a file.
enum Request {
    Open { key: u64, path: PathBuf },
    Page { key: u64, path: PathBuf, page: usize, scale: Option<f32>, geometry: bool },
    /// Text of a selection that is not completely in memory.
    Text { key: u64, path: PathBuf, from: Caret, to: Caret },
}

enum Reply {
    Opened { key: u64, result: Result<(u128, Vec<(f32, f32)>), OpenError> },
    Page {
        key: u64,
        page: usize,
        /// Scale and image if one was requested; no image if drawing failed.
        image: Option<(f32, Option<Arc<RenderImage>>)>,
        geometry: Option<Arc<PageGeometry>>,
    },
    Text(Option<String>),
}

enum Next {
    Request(Request),
    Document(u64, Document),
}

fn worker(requests: mpsc::Receiver<Request>, replies: Sender<Reply>) {
    let mut next = requests.recv().ok().map(Next::Request);
    while let Some(now) = next {
        next = match now {
            Next::Document(key, doc) => serve(key, &doc, None, &requests, &replies),
            Next::Request(Request::Open { key, path }) => {
                match open(key, &path, &replies) {
                    Some(doc) => Some(Next::Document(key, doc)),
                    None => requests.recv().ok().map(Next::Request),
                }
            }
            Next::Request(request) => {
                let (Request::Page { key, ref path, .. } | Request::Text { key, ref path, .. }) =
                    request
                else {
                    return;
                };
                match guarded(|| Document::open(path)) {
                    Some(Ok(doc)) => serve(key, &doc, Some(request), &requests, &replies),
                    _ => {
                        let _ = replies.send_blocking(failure(&request));
                        requests.recv().ok().map(Next::Request)
                    }
                }
            }
        };
    }
}

fn guarded<T>(f: impl FnOnce() -> T) -> Option<T> {
    catch_unwind(AssertUnwindSafe(f)).ok()
}

fn failure(request: &Request) -> Reply {
    match request {
        Request::Page { key, page, scale, .. } => {
            Reply::Page { key: *key, page: *page, image: scale.map(|s| (s, None)), geometry: None }
        }
        _ => Reply::Text(None),
    }
}

fn open(key: u64, path: &Path, replies: &Sender<Reply>) -> Option<Document> {
    let doc = guarded(|| Document::open(path)).unwrap_or(Err(OpenError::Broken));
    let result = doc.as_ref().map(|d| (d.hash, d.page_sizes())).map_err(|e| *e);
    replies.send_blocking(Reply::Opened { key, result }).ok()?;
    doc.ok()
}

/// Handles requests as long as they concern the same document. Returns what comes after it.
fn serve(
    held: u64,
    doc: &Document,
    first: Option<Request>,
    requests: &mpsc::Receiver<Request>,
    replies: &Sender<Reply>,
) -> Option<Next> {
    let mut reader = doc.reader();
    let mut drawn = 0;
    let mut request = first.or_else(|| requests.recv().ok())?;
    loop {
        let reply = match &request {
            Request::Open { key, path } => {
                if let Some(new) = open(*key, path, replies) {
                    return Some(Next::Document(*key, new));
                }
                // A new version that cannot be read: carry on with this one.
                request = requests.recv().ok()?;
                continue;
            }
            Request::Page { key, .. } | Request::Text { key, .. } if *key != held => {
                return Some(Next::Request(request));
            }
            Request::Page { key, page, scale, geometry, .. } => {
                let image = scale.map(|scale| {
                    let image = guarded(|| {
                        let bmp = reader.render(*page, scale);
                        let buffer = image::RgbaImage::from_raw(bmp.width, bmp.height, bmp.bgra)?;
                        Some(Arc::new(RenderImage::new([image::Frame::new(buffer)])))
                    });
                    (scale, image.flatten())
                });
                let geometry =
                    geometry.then(|| guarded(|| Arc::new(reader.geometry(*page)))).flatten();
                drawn += 1;
                // Otherwise hayro's cache grows with every page.
                if matches!(image, Some((_, None))) || drawn % 40 == 0 {
                    reader = doc.reader();
                }
                Reply::Page { key: *key, page: *page, image, geometry }
            }
            Request::Text { from, to, .. } => Reply::Text(guarded(|| {
                let pages = from.page..(to.page + 1).min(doc.page_count());
                join(pages.map(|page| {
                    reader.geometry(page).text_in(part_of(page, *from, *to))
                }))
            })),
        };
        if replies.send_blocking(reply).is_err() {
            return None;
        }
        request = requests.recv().ok()?;
    }
}

/// Position in the text of the document, see [`crate::select`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Caret {
    page: usize,
    index: usize,
}

/// The part of a page that lies between two positions.
fn part_of(page: usize, from: Caret, to: Caret) -> Range<usize> {
    let start = if page == from.page { from.index } else { 0 };
    let end = if page == to.page { to.index } else { usize::MAX };
    start..end
}

fn join(pages: impl Iterator<Item = String>) -> String {
    let pages: Vec<String> = pages.collect();
    match &pages[..] {
        [page] => page.clone(),
        // The text of a page ends with a space.
        _ => pages.iter().map(|p| p.trim_end()).collect::<Vec<_>>().join("\n"),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Unit {
    Char,
    Word,
    Line,
}

struct Drag {
    unit: Unit,
    /// What was selected by pressing the button; stays selected while dragging.
    origin: (Caret, Caret),
    pointer: Point<Pixels>,
}

struct Pages {
    sizes: Vec<(f32, f32)>,
    /// Top of every page in points, without gaps; one more entry than pages.
    tops: Vec<f32>,
    max_width: f32,
}

impl Pages {
    fn new(sizes: Vec<(f32, f32)>) -> Self {
        let mut tops = vec![0.];
        for (_, h) in &sizes {
            tops.push(tops[tops.len() - 1] + h);
        }
        let max_width = sizes.iter().map(|s| s.0).fold(1., f32::max);
        Self { sizes, tops, max_width }
    }

    fn top(&self, page: usize, scale: f32) -> f32 {
        PAD + self.tops[page] * scale + page as f32 * GAP
    }

    fn height(&self, scale: f32) -> f32 {
        self.top(self.sizes.len(), scale) - GAP + PAD
    }

    /// Last page whose top is not below `y`.
    fn page_at(&self, y: f32, scale: f32) -> usize {
        let (mut lo, mut hi) = (0, self.sizes.len());
        while hi - lo > 1 {
            let mid = (lo + hi) / 2;
            if self.top(mid, scale) <= y { lo = mid } else { hi = mid }
        }
        lo
    }

    fn visible(&self, y: f32, height: f32, scale: f32) -> Range<usize> {
        self.page_at(y, scale)..self.page_at(y + height, scale) + 1
    }
}

enum State {
    Loading,
    Failed(OpenError),
    Ready(Pages),
}

struct Doc {
    /// The document as the index knows it.
    id: u64,
    /// The loaded version of the file.
    key: u64,
    hash: u128,
    /// A newer version is waiting to be loaded under this key.
    reload: Option<u64>,
    deleted: bool,
    path: PathBuf,
    name: SharedString,
    state: State,
}

struct Cached {
    scale: f32,
    /// `None`: the page cannot be displayed.
    image: Option<Arc<RenderImage>>,
    geometry: Option<Arc<PageGeometry>>,
    /// The text has changed since, e.g. because it has been recognised.
    outdated: bool,
    marks: Option<(SharedString, Marks)>,
    used: u64,
}

impl Cached {
    fn bytes(&self) -> usize {
        self.image.as_ref().and_then(|i| i.as_bytes(0)).map_or(0, <[u8]>::len)
    }
}

struct Jump {
    page: usize,
    start: Option<usize>,
    /// The page has been scrolled to, only the exact position of the hit is missing.
    coarse_done: bool,
}

pub struct Viewer {
    requests: mpsc::Sender<Request>,
    busy: bool,
    doc: Option<Doc>,
    query: SharedString,
    /// Current hit: page and position in the normalised text.
    current: Option<(usize, usize)>,
    jump: Option<Jump>,
    scroll: ScrollHandle,
    viewport: Size<Pixels>,
    /// `None`: fit to the window width.
    zoom: Option<f32>,
    /// Scale of the last drawn frame (logical pixels per point).
    scale: f32,
    /// Point in the viewport that stays in place while zooming.
    anchor: Option<Point<Pixels>>,
    cache: HashMap<(u64, usize), Cached>,
    next_key: u64,
    focus: FocusHandle,
    selection: Option<(Caret, Caret)>,
    drag: Option<Drag>,
    drag_scroll: Option<Task<()>>,
    /// The pointer is over text.
    over_text: bool,
    copy_waiting: bool,
    dropped: Vec<Arc<RenderImage>>,
    frame: u64,
    _replies: Task<()>,
}

impl Viewer {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let (requests, request_rx) = mpsc::channel();
        let (reply_tx, replies) = async_channel::bounded(1);
        thread::spawn(move || worker(request_rx, reply_tx));
        let task = cx.spawn(async move |this, cx| {
            while let Ok(reply) = replies.recv().await {
                if this.update(cx, |this, cx| this.on_reply(reply, cx)).is_err() {
                    break;
                }
            }
        });
        Self {
            requests,
            busy: false,
            doc: None,
            query: SharedString::default(),
            current: None,
            jump: None,
            scroll: ScrollHandle::new(),
            viewport: Size::default(),
            zoom: None,
            scale: 1.,
            anchor: None,
            cache: HashMap::new(),
            next_key: 1,
            focus: cx.focus_handle(),
            selection: None,
            drag: None,
            drag_scroll: None,
            over_text: false,
            copy_waiting: false,
            dropped: Vec::new(),
            frame: 0,
            _replies: task,
        }
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.doc = None;
        self.current = None;
        self.jump = None;
        self.selection = None;
        self.drag = None;
        self.dropped.extend(self.cache.drain().filter_map(|(_, c)| c.image));
        cx.notify();
    }

    /// The document being shown.
    pub fn doc_id(&self) -> Option<u64> {
        self.doc.as_ref().map(|d| d.id)
    }

    fn new_key(&mut self) -> u64 {
        self.next_key += 1;
        self.next_key
    }

    /// The index has read the shown document again. Reloads it if its content has changed;
    /// otherwise only its text may have, through text recognition.
    pub fn content_changed(&mut self, hash: u128, cx: &mut Context<Self>) {
        let key = self.new_key();
        let Some(doc) = &mut self.doc else { return };
        doc.deleted = false;
        if doc.hash == hash {
            for ((key, _), cached) in &mut self.cache {
                let waiting = cached.geometry.as_ref().is_none_or(|g| g.wants_ocr);
                cached.outdated |= *key == doc.key && waiting;
            }
        } else if matches!(doc.state, State::Ready(_)) {
            doc.reload = Some(key);
        } else {
            doc.key = key;
            doc.state = State::Loading;
        }
        cx.notify();
    }

    /// The shown document has a new path, or none if it was deleted.
    pub fn moved(&mut self, path: Option<&Path>, cx: &mut Context<Self>) {
        let Some(doc) = &mut self.doc else { return };
        if let Some(path) = path.filter(|p| **p != doc.path) {
            doc.path = path.to_path_buf();
            doc.name = file_name(path);
        }
        if doc.deleted != path.is_none() {
            doc.deleted = path.is_none();
        }
        cx.notify();
    }

    /// Marks a different hit as the current one without scrolling there.
    pub fn set_current(&mut self, hit: Option<(usize, usize)>, cx: &mut Context<Self>) {
        self.current = hit;
        cx.notify();
    }

    /// Shows a document, optionally at a certain hit.
    pub fn show(
        &mut self,
        id: u64,
        path: &Path,
        hit: Option<(usize, usize)>,
        cx: &mut Context<Self>,
    ) {
        if self.doc_id() != Some(id) {
            self.doc = Some(Doc {
                id,
                key: self.new_key(),
                hash: 0,
                reload: None,
                deleted: false,
                path: path.to_path_buf(),
                name: file_name(path),
                state: State::Loading,
            });
            self.selection = None;
            self.drag = None;
            self.scroll.set_offset(Point::default());
        }
        self.current = hit;
        let (page, start) = hit.map_or((0, None), |(p, s)| (p, Some(s)));
        self.jump = Some(Jump { page, start, coarse_done: false });
        cx.notify();
    }

    /// `query` is normalised and belongs to the hits shown at the moment.
    pub fn set_query(&mut self, query: SharedString, cx: &mut Context<Self>) {
        self.query = query;
        cx.notify();
    }

    fn pages(&self) -> Option<&Pages> {
        match &self.doc.as_ref()?.state {
            State::Ready(pages) => Some(pages),
            _ => None,
        }
    }

    fn scroll_y(&self) -> f32 {
        -f32::from(self.scroll.offset().y)
    }

    fn set_scroll_y(&self, y: f32) {
        let offset = self.scroll.offset();
        self.scroll.set_offset(point(offset.x, px(-y.max(0.))));
    }

    fn current_page(&self) -> Option<usize> {
        let y = self.scroll_y() + f32::from(self.viewport.height) * 0.3;
        self.pages().map(|p| p.page_at(y, self.scale))
    }

    pub fn step_page(&mut self, delta: isize, cx: &mut Context<Self>) {
        if let (Some(page), Some(pages)) = (self.current_page(), self.pages()) {
            let page = page.saturating_add_signed(delta).min(pages.sizes.len() - 1);
            self.jump = Some(Jump { page, start: None, coarse_done: false });
            cx.notify();
        }
    }

    pub fn scroll_by(&mut self, dy: f32, cx: &mut Context<Self>) {
        self.jump = None;
        self.set_scroll_y(self.scroll_y() + dy);
        cx.notify();
    }

    /// Scrolls to the very beginning or end.
    pub fn scroll_to_edge(&mut self, end: bool, cx: &mut Context<Self>) {
        if let Some(pages) = self.pages() {
            let y = if end { pages.height(self.scale) } else { 0. };
            self.jump = None;
            self.set_scroll_y(y);
            cx.notify();
        }
    }

    pub fn zoom_by(&mut self, factor: f32, cx: &mut Context<Self>) {
        if self.pages().is_some() && self.scale > 0. {
            // Several steps before the next frame must add up.
            let scale = self.zoom.unwrap_or(self.scale);
            self.zoom = Some((scale * factor).clamp(MIN_ZOOM, MAX_ZOOM));
            cx.notify();
        }
    }

    /// Zooms so that the point under the mouse pointer stays in place.
    fn zoom_at(&mut self, factor: f32, position: Point<Pixels>, cx: &mut Context<Self>) {
        self.anchor = Some(position - self.scroll.bounds().origin);
        self.zoom_by(factor, cx);
    }

    pub fn zoom_fit(&mut self, cx: &mut Context<Self>) {
        self.zoom = None;
        cx.notify();
    }

    fn on_reply(&mut self, reply: Reply, cx: &mut Context<Self>) {
        self.busy = false;
        match reply {
            Reply::Opened { key, result } => self.on_opened(key, result),
            Reply::Page { key, page, image, geometry } => {
                let known = self.doc.as_ref().is_some_and(|d| d.key == key);
                if !known {
                    // Belongs to a version that has been replaced meanwhile.
                    self.dropped.extend(image.and_then(|(_, i)| i));
                } else {
                    let frame = self.frame;
                    let cached = self.cache.entry((key, page)).or_insert_with(|| Cached {
                        scale: 0.,
                        image: None,
                        geometry: None,
                        outdated: false,
                        marks: None,
                        used: frame,
                    });
                    if let Some((scale, image)) = image {
                        self.dropped.extend(std::mem::replace(&mut cached.image, image));
                        cached.scale = scale;
                    }
                    if let Some(geometry) = geometry {
                        cached.geometry = Some(geometry);
                        cached.marks = None;
                    }
                    cached.outdated = false;
                }
            }
            Reply::Text(text) => {
                if let Some(text) = text {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
        }
        cx.notify();
    }

    fn on_opened(&mut self, key: u64, result: Result<(u128, Vec<(f32, f32)>), OpenError>) {
        let Some(doc) = self.doc.as_mut().filter(|d| d.key == key || d.reload == Some(key)) else {
            return;
        };
        if doc.key == key {
            doc.state = match result {
                Ok((hash, sizes)) => {
                    doc.hash = hash;
                    self.scale = 0.;
                    State::Ready(Pages::new(sizes))
                }
                Err(error) => State::Failed(error),
            };
            return;
        }
        doc.reload = None;
        // An unreadable new version: keep showing the old one.
        let Ok((hash, sizes)) = result else { return };
        let (old_key, scale) = (doc.key, self.scale);
        let y = -f32::from(self.scroll.offset().y);
        let State::Ready(old) = &doc.state else { return };
        let page = old.page_at(y, scale);
        let in_page = y - old.top(page, scale);
        let new = Pages::new(sizes);
        let page = page.min(new.sizes.len() - 1);
        // Same place on the same page; a page that has shrunk ends earlier.
        let y = new.top(page, scale) + in_page.min(new.sizes[page].1 * scale);
        doc.key = key;
        doc.hash = hash;
        let count = new.sizes.len();
        doc.state = State::Ready(new);
        // The old images stay until the new ones are drawn, so nothing flickers.
        for ((of, page), mut cached) in std::mem::take(&mut self.cache) {
            if of == old_key && page < count {
                cached.scale = 0.;
                cached.geometry = None;
                cached.marks = None;
                self.cache.insert((key, page), cached);
            } else {
                self.dropped.extend(cached.image);
            }
        }
        self.scroll.set_offset(point(self.scroll.offset().x, px(-y.max(0.))));
        self.selection = None;
        self.drag = None;
    }

    fn geometry(&self, page: usize) -> Option<&Arc<PageGeometry>> {
        self.cache.get(&(self.doc.as_ref()?.key, page))?.geometry.as_ref()
    }

    /// Page and position on it in points.
    fn locate(&self, position: Point<Pixels>) -> Option<(usize, f32, f32)> {
        let pages = self.pages()?;
        let at = position - self.scroll.bounds().origin - self.scroll.offset();
        let page = pages.page_at(f32::from(at.y), self.scale);
        let left = (self.content_width() - pages.sizes[page].0 * self.scale) / 2.;
        let (x, y) = (f32::from(at.x) - left, f32::from(at.y) - pages.top(page, self.scale));
        Some((page, x / self.scale, y / self.scale))
    }

    fn content_width(&self) -> f32 {
        let pages = self.pages().map_or(0., |p| p.max_width * self.scale + 2. * PAD);
        pages.max(f32::from(self.viewport.width))
    }

    /// What a click at this place selects.
    fn unit_at(&self, position: Point<Pixels>, unit: Unit) -> Option<(Caret, Caret)> {
        let (page, x, y) = self.locate(position)?;
        let geometry = self.geometry(page)?;
        let range = match unit {
            Unit::Char => {
                let index = geometry.caret_at(x, y)?;
                index..index
            }
            Unit::Word => geometry.word_at(geometry.char_at(x, y)?),
            Unit::Line => geometry.row_at(geometry.char_at(x, y)?),
        };
        Some((Caret { page, index: range.start }, Caret { page, index: range.end }))
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let unit = match event.click_count {
            0 | 1 => Unit::Char,
            2 => Unit::Word,
            _ => Unit::Line,
        };
        let origin = match (self.unit_at(event.position, unit), self.selection) {
            (Some((_, to)), Some((anchor, _))) if event.modifiers.shift => {
                self.selection = Some((anchor, to));
                (anchor, anchor)
            }
            (Some(origin), _) => {
                self.selection = Some(origin);
                origin
            }
            (None, _) => {
                self.selection = None;
                cx.notify();
                return;
            }
        };
        self.drag = Some(Drag { unit, origin, pointer: event.position });
        cx.notify();
    }

    fn drag_to(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(drag) = &mut self.drag else { return };
        drag.pointer = position;
        let (unit, (from, to)) = (drag.unit, drag.origin);
        // Between words the nearest character decides.
        let target =
            self.unit_at(position, unit).or_else(|| self.unit_at(position, Unit::Char)).or_else(
                || {
                    // Empty or not loaded yet: up to where the page begins.
                    let start = Caret { page: self.locate(position)?.0, index: 0 };
                    Some((start, start))
                },
            );
        if let Some((start, end)) = target {
            // The first value is the fixed end.
            self.selection = Some(if start < from { (to, start) } else { (from, end.max(to)) });
            cx.notify();
        }
        self.scroll_while_dragging(cx);
    }

    /// Scrolls as long as the pointer is held above or below the pages.
    fn scroll_while_dragging(&mut self, cx: &mut Context<Self>) {
        if self.drag_scroll.is_some() || self.overshoot() == 0. {
            return;
        }
        self.drag_scroll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(30)).await;
                let go_on = this.update(cx, |this, cx| {
                    let step = this.overshoot().clamp(-120., 120.) * 0.4;
                    if step == 0. {
                        this.drag_scroll = None;
                        return false;
                    }
                    this.scroll_by(step, cx);
                    if let Some(pointer) = this.drag.as_ref().map(|d| d.pointer) {
                        this.drag_to(pointer, cx);
                    }
                    true
                });
                if !go_on.unwrap_or(false) {
                    break;
                }
            }
        }));
    }

    fn overshoot(&self) -> f32 {
        let (Some(drag), area) = (&self.drag, self.scroll.bounds()) else { return 0. };
        let (y, top, bottom) = (drag.pointer.y, area.top(), area.bottom());
        f32::from(if y < top { y - top } else { (y - bottom).max(px(0.)) })
    }

    fn selected(&self) -> Option<(Caret, Caret)> {
        let (a, b) = self.selection?;
        (a != b).then(|| (a.min(b), a.max(b)))
    }

    #[cfg(test)]
    pub fn is_ready(&self, page: usize) -> bool {
        self.geometry(page).is_some()
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        if let Some(pages) = self.pages() {
            let end = Caret { page: pages.sizes.len() - 1, index: usize::MAX };
            self.selection = Some((Caret { page: 0, index: 0 }, end));
            cx.notify();
        }
    }

    pub fn copy(&mut self, cx: &mut Context<Self>) {
        let Some((from, to)) = self.selected() else { return };
        let pages: Option<Vec<_>> =
            (from.page..=to.page).map(|p| self.geometry(p).map(|g| (p, g))).collect();
        match pages {
            Some(pages) => {
                let text = join(pages.iter().map(|(p, g)| g.text_in(part_of(*p, from, to))));
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            None => {
                self.copy_waiting = true;
                cx.notify();
            }
        }
    }

    /// Discards the page images that have not been shown for the longest time.
    fn trim_cache(&mut self) {
        let mut total: usize = self.cache.values().map(Cached::bytes).sum();
        while total > CACHE_BYTES {
            let oldest = self
                .cache
                .iter()
                .filter(|(_, c)| c.used < self.frame)
                .min_by_key(|(_, c)| c.used)
                .map(|(k, _)| *k);
            let Some(old) = oldest.and_then(|k| self.cache.remove(&k)) else { break };
            total -= old.bytes();
            self.dropped.extend(old.image);
        }
    }

    fn marks(&mut self, key: u64, page: usize) -> Marks {
        let Some(cached) = self.cache.get_mut(&(key, page)) else { return Marks::default() };
        match &cached.marks {
            Some((query, marks)) if *query == self.query => marks.clone(),
            _ => {
                let marks: Marks = Rc::new(
                    cached.geometry.as_ref().map_or(Vec::new(), |g| g.highlights(&self.query)),
                );
                cached.marks = Some((self.query.clone(), marks.clone()));
                marks
            }
        }
    }

    /// Adapts scale and scroll position to window, zoom and jump target.
    fn update_layout(&mut self) {
        let (vw, vh) = (f32::from(self.viewport.width), f32::from(self.viewport.height));
        if vw < 1. {
            return;
        }
        let Some(pages) = self.pages() else { return };
        let fit = ((vw - 2. * PAD) / pages.max_width).clamp(MIN_ZOOM, MAX_ZOOM);
        let scale = self.zoom.unwrap_or(fit);
        if self.scale == 0. {
            // Freshly opened: nothing that would have to stay in place.
            self.scale = scale;
        } else if scale != self.scale {
            let anchor = self.anchor.unwrap_or(point(px(vw / 2.), px(vh * 0.35)));
            let (ax, ay) = (f32::from(anchor.x), f32::from(anchor.y));
            let y = self.scroll_y() + ay;
            let page = pages.page_at(y, self.scale);
            let in_page = (y - pages.top(page, self.scale)) / self.scale;
            let new_y = pages.top(page, scale) + in_page * scale - ay;
            // Horizontally the page is centred as long as it is narrower than the window.
            let left = |s: f32| ((vw - pages.max_width * s) / 2.).max(PAD);
            let old_x = -f32::from(self.scroll.offset().x) + ax;
            let new_x = left(scale) + (old_x - left(self.scale)) / self.scale * scale - ax;
            self.scroll.set_offset(point(px(-new_x.max(0.)), px(-new_y.max(0.))));
            self.scale = scale;
        }
        self.anchor = None;

        let Some(mut jump) = self.jump.take() else { return };
        let (Some(pages), Some(key)) = (self.pages(), self.doc.as_ref().map(|d| d.key)) else { return };
        if jump.page >= pages.sizes.len() {
            return;
        }
        let (top, y) = (pages.top(jump.page, scale), self.scroll_y());
        let (left, max_w) = (((vw - pages.sizes[jump.page].0 * scale) / 2.).max(PAD), pages.max_width);
        let Some(start) = jump.start else {
            self.set_scroll_y(top - GAP / 2.);
            return;
        };
        let known = self.cache.get(&(key, jump.page)).is_some_and(|c| !c.outdated && (c.geometry.is_some() || (c.image.is_none() && c.scale > 0.)));
        if known {
            let marks = self.marks(key, jump.page);
            let rect = marks.iter().find(|m| m.0 == start).and_then(|m| m.1.first().copied());
            let Some(r) = rect else {
                self.set_scroll_y(top - GAP / 2.);
                return;
            };
            let (y0, y1) = (top + r.y0 * scale, top + r.y1 * scale);
            if y0 < y + vh * 0.08 || y1 > y + vh * 0.92 {
                self.set_scroll_y(y0 - vh * 0.35);
            }
            if max_w * scale > vw {
                let (x0, x1) = (left + r.x0 * scale, left + r.x1 * scale);
                let x = -f32::from(self.scroll.offset().x);
                if x0 < x + 20. || x1 > x + vw - 20. {
                    let x = (x0 - vw * 0.3).max(0.);
                    self.scroll.set_offset(point(px(-x), self.scroll.offset().y));
                }
            }
        } else {
            if !jump.coarse_done {
                self.set_scroll_y(top - GAP / 2.);
                jump.coarse_done = true;
            }
            self.jump = Some(jump);
        }
    }

    /// Issues the next request: open the document, visible pages, then neighbouring pages.
    fn request_next(&mut self, visible: &Range<usize>, device_scale: f32) {
        if self.busy {
            return;
        }
        let Some(doc) = &self.doc else { return };
        let request = match &doc.state {
            State::Failed(_) => return,
            State::Loading => Request::Open { key: doc.key, path: doc.path.clone() },
            State::Ready(_) if self.copy_waiting => {
                self.copy_waiting = false;
                let Some((from, to)) = self.selected() else { return };
                Request::Text { key: doc.key, path: doc.path.clone(), from, to }
            }
            State::Ready(_) if doc.reload.is_some() => {
                Request::Open { key: doc.reload.unwrap(), path: doc.path.clone() }
            }
            State::Ready(pages) => {
                let first = self.jump.as_ref().map(|j| j.page).filter(|p| *p < pages.sizes.len());
                let next = first
                    .into_iter()
                    .chain(visible.clone())
                    .chain(visible.end..(visible.end + 1).min(pages.sizes.len()))
                    .chain(visible.start.saturating_sub(1)..visible.start)
                    .find_map(|page| {
                        let scale = image_scale(pages.sizes[page], self.scale * device_scale);
                        let Some(c) = self.cache.get(&(doc.key, page)) else {
                            return Some((page, Some(scale), true));
                        };
                        // Pages that failed once are not tried again.
                        let failed = c.image.is_none() && c.scale > 0.;
                        let draw = !failed && c.scale != scale;
                        let read = c.outdated || (c.geometry.is_none() && c.scale == 0.);
                        (draw || read).then_some((page, draw.then_some(scale), read))
                    });
                let Some((page, scale, geometry)) = next else { return };
                Request::Page { key: doc.key, path: doc.path.clone(), page, scale, geometry }
            }
        };
        self.busy = self.requests.send(request).is_ok();
    }

    fn render_page(
        &mut self,
        key: u64,
        page: usize,
        bounds: Bounds<Pixels>,
        device_scale: f32,
    ) -> impl IntoElement + use<> {
        let marks = self.marks(key, page);
        let current = self.current.filter(|c| c.0 == page).map(|c| c.1);
        let cached = self.cache.get_mut(&(key, page));
        let failed = cached.as_ref().is_some_and(|c| c.image.is_none() && c.scale > 0.);
        let image = cached.and_then(|c| {
            c.used = self.frame;
            c.image.clone()
        });
        let selected = self
            .selected()
            .filter(|(from, to)| (from.page..=to.page).contains(&page))
            .zip(self.geometry(page))
            .map(|((from, to), g)| g.rects(part_of(page, from, to)))
            .unwrap_or_default();
        let scale = self.scale;
        div()
            .absolute()
            .left(bounds.origin.x)
            .top(bounds.origin.y)
            .w(bounds.size.width)
            .h(bounds.size.height)
            .bg(white())
            .shadow_md()
            .when(failed, |d| {
                d.flex().items_center().justify_center().text_color(rgb(0x666666)).child(
                    "This page cannot be displayed.",
                )
            })
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        if let Some(image) = image {
                            // Map sharply drawn images exactly to device pixels.
                            let native = image.size(0).map(|v| px(v.0 as f32 / device_scale));
                            let close = (native.width - bounds.size.width).abs() < px(2.);
                            let size = if close { native } else { bounds.size };
                            let target = Bounds { origin: bounds.origin, size };
                            let _ = window.paint_image(
                                target,
                                target,
                                Corners::default(),
                                image,
                                0,
                                false,
                            );
                        }
                        let place = |r: &Rect| {
                            Bounds::from_corners(
                                bounds.origin + point(px(r.x0 * scale), px(r.y0 * scale)),
                                bounds.origin + point(px(r.x1 * scale), px(r.y1 * scale)),
                            )
                        };
                        for (start, rects) in marks.iter() {
                            let is_current = current == Some(*start);
                            for r in rects {
                                let area = place(r);
                                window.paint_quad(if is_current {
                                    quad(
                                        area.dilate(px(2.)),
                                        px(3.),
                                        rgba(0xff6a0066),
                                        px(2.),
                                        rgb(0xe04e00),
                                        BorderStyle::default(),
                                    )
                                } else {
                                    fill(area, rgba(0xffd60066)).corner_radii(px(2.))
                                });
                            }
                        }
                        for r in &selected {
                            window.paint_quad(fill(place(r), rgba(SELECTION)));
                        }
                    },
                )
                .absolute()
                .inset_0(),
            )
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let page = self.current_page();
        let count = self.pages().map_or(0, |p| p.sizes.len());
        let none = page.is_none();
        let muted = cx.theme().muted_foreground;
        let recognised = page
            .and_then(|p| self.geometry(p))
            .is_some_and(|g| g.text.ocr_from.is_some());
        let deleted = self.doc.as_ref().is_some_and(|d| d.deleted);
        h_flex()
            .h(px(44.))
            .flex_none()
            .px_3()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div().flex_1().min_w_0().truncate().text_sm().font_weight(FontWeight::MEDIUM).child(
                    self.doc.as_ref().map_or(SharedString::default(), |d| d.name.clone()),
                ),
            )
            .when(deleted, |d| {
                d.child(div().mr_2().text_xs().text_color(muted).child("File deleted"))
            })
            .when(recognised, |d| {
                d.child(
                    div()
                        .id("ocr")
                        .mr_2()
                        .px_1()
                        .rounded(px(4.))
                        .border_1()
                        .border_color(cx.theme().border)
                        .text_xs()
                        .text_color(muted)
                        .child("OCR")
                        .tooltip(|window, cx| {
                            Tooltip::new(
                                "The text of this page was recognized from an image \
                                 and may contain errors",
                            )
                            .build(window, cx)
                        }),
                )
            })
            .child(
                Button::new("prev-page")
                    .ghost()
                    .small()
                    .icon(IconName::ChevronUp)
                    .tooltip("Previous page (Page Up)")
                    .disabled(none || page == Some(0))
                    .on_click(cx.listener(|this, _, _, cx| this.step_page(-1, cx))),
            )
            .child(div().min_w(px(76.)).text_center().text_sm().text_color(muted).children(
                page.map(|p| format!("{} / {count}", p + 1)),
            ))
            .child(
                Button::new("next-page")
                    .ghost()
                    .small()
                    .icon(IconName::ChevronDown)
                    .tooltip("Next page (Page Down)")
                    .disabled(page.is_none_or(|p| p + 1 == count))
                    .on_click(cx.listener(|this, _, _, cx| this.step_page(1, cx))),
            )
            .child(div().w(px(1.)).h(px(18.)).mx_2().bg(cx.theme().border))
            .child(
                Button::new("zoom-out")
                    .ghost()
                    .small()
                    .icon(IconName::Minus)
                    .tooltip(format!("Zoom out ({SHORTCUT} -)"))
                    .disabled(none)
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_by(1. / 1.2, cx))),
            )
            .child(div().min_w(px(48.)).text_center().text_sm().text_color(muted).when(
                !none,
                // 100% is the paper size at 96 dpi.
                |d| d.child(format!("{:.0}%", self.scale * 72. / 96. * 100.)),
            ))
            .child(
                Button::new("zoom-in")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .tooltip(format!("Zoom in ({SHORTCUT} +)"))
                    .disabled(none)
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_by(1.2, cx))),
            )
            .child(
                Button::new("zoom-fit")
                    .ghost()
                    .small()
                    .label("Fit width")
                    .tooltip(format!("Fit to window width ({SHORTCUT} 0)"))
                    .disabled(none || self.zoom.is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_fit(cx))),
            )
    }
}

fn file_name(path: &Path) -> SharedString {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned().into()
}

fn image_scale((w, h): (f32, f32), scale: f32) -> f32 {
    scale.min((MAX_PIXELS / (w * h)).sqrt())
}

impl Focusable for Viewer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Viewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frame += 1;
        let device_scale = window.scale_factor();
        self.update_layout();
        let (vw, vh) = (f32::from(self.viewport.width), f32::from(self.viewport.height));

        let mut content = Size::new(px(0.), px(0.));
        let mut layout = Vec::new();
        let mut visible = 0..0;
        if let Some(pages) = self.pages().filter(|_| vw >= 1.) {
            let scale = self.scale;
            // The limit applies to the new layout; the scroll element only clamps afterwards.
            let y = self.scroll_y().min((pages.height(scale) - vh).max(0.));
            visible = pages.visible(y, vh, scale);
            content = size(
                px(self.content_width()),
                px(pages.height(scale).max(vh)),
            );
            for page in visible.clone() {
                let (w, h) = pages.sizes[page];
                let origin = point(
                    px((f32::from(content.width) - w * scale) / 2.),
                    px(pages.top(page, scale)),
                );
                layout.push((page, Bounds::new(origin, size(px(w * scale), px(h * scale)))));
            }
        }
        self.request_next(&visible, device_scale);
        let key = self.doc.as_ref().map_or(0, |d| d.key);
        let pages: Vec<_> = layout
            .into_iter()
            .map(|(page, bounds)| self.render_page(key, page, bounds, device_scale))
            .collect();
        self.trim_cache();
        for image in self.dropped.drain(..) {
            cx.drop_image(image, Some(window));
        }

        let message = match self.doc.as_ref().map(|d| &d.state) {
            None => Some("Click a result to see its page here."),
            Some(State::Failed(OpenError::Locked)) => Some("This PDF is password-protected."),
            Some(State::Failed(OpenError::Broken)) => {
                Some("This PDF is damaged or unreadable.")
            }
            Some(State::Failed(OpenError::Unavailable)) => {
                Some("This file is missing or in use by another program.")
            }
            Some(State::Loading | State::Ready(_)) => None,
        };
        let entity = cx.entity().downgrade();
        let listener = self.drag.is_some().then(|| entity.clone());
        let (focus, can_copy) = (self.focus.clone(), self.selected().is_some());
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .child(self.render_toolbar(cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .bg(cx.theme().muted)
                    // Measures the viewport; if it changes, the layout is redone.
                    .child(
                        canvas(
                            move |bounds, _, cx| {
                                let _ = entity.update(cx, |this, cx| {
                                    if this.viewport != bounds.size {
                                        this.viewport = bounds.size;
                                        cx.notify();
                                    }
                                });
                            },
                            // While dragging, the mouse matters in the whole window.
                            move |_, _, window, _| {
                                let Some(entity) = listener else { return };
                                let viewer = entity.clone();
                                window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                                    if phase == DispatchPhase::Capture {
                                        let _ = viewer.update(cx, |this, cx| {
                                            if e.pressed_button == Some(MouseButton::Left) {
                                                this.drag_to(e.position, cx);
                                            } else {
                                                this.drag = None;
                                            }
                                        });
                                    }
                                });
                                window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                                    if phase == DispatchPhase::Capture {
                                        let _ = entity.update(cx, |this, cx| {
                                            this.drag = None;
                                            cx.notify();
                                        });
                                    }
                                });
                            },
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .child(
                        div()
                            .id("pages")
                            .size_full()
                            .overflow_scroll()
                            // Determines the step size of the mouse wheel.
                            .line_height(px(34.))
                            .track_scroll(&self.scroll)
                            .when(self.over_text, |d| d.cursor_text())
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|this, _, window, cx| window.focus(&this.focus, cx)),
                            )
                            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                                let over = this.drag.is_some()
                                    || this.locate(e.position).is_some_and(|(page, x, y)| {
                                        this.geometry(page).is_some_and(|g| g.char_at(x, y).is_some())
                                    });
                                if over != this.over_text {
                                    this.over_text = over;
                                    cx.notify();
                                }
                            }))
                            .child(
                                div()
                                    .relative()
                                    .w(content.width)
                                    .h(content.height)
                                    .children(pages)
                                    // Is inside and therefore gets its turn before scrolling.
                                    .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                                        this.jump = None;
                                        if event.modifiers.control || event.modifiers.platform {
                                            cx.stop_propagation();
                                            let lines = event.delta.pixel_delta(px(1.)).y;
                                            this.zoom_at(
                                                1.1f32.powf(f32::from(lines) / 3.),
                                                event.position,
                                                cx,
                                            );
                                        }
                                    }))
                                    .on_pinch(cx.listener(|this, event: &PinchEvent, _, cx| {
                                        this.zoom_at(1. + event.delta, event.position, cx);
                                    })),
                            )
                            .context_menu(move |menu, _, _| {
                                menu.action_context(focus.clone())
                                    .menu_with_disabled("Copy", Box::new(Copy), !can_copy)
                            }),
                    )
                    .child(Scrollbar::new(&self.scroll))
                    .when_some(message, |d, message| {
                        d.child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(cx.theme().muted_foreground)
                                .child(message),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf, time::Duration};

    use super::{Doc, GAP, PAD, Pages, State, Viewer};
    use crate::pdf::tests::pdf;
    use gpui::{
        Entity, Modifiers, MouseButton, MouseDownEvent, Pixels, Point, ScrollDelta,
        ScrollEvent, TestAppContext, VisualTestContext, point, px, size,
    };

    /// Shows a real file with the real worker.
    struct Fixture<'a> {
        path: PathBuf,
        viewer: Entity<Viewer>,
        cx: &'a mut VisualTestContext,
    }

    impl<'a> Fixture<'a> {
        fn new(name: &str, pages: &[&str], cx: &'a mut TestAppContext) -> Self {
            cx.update(gpui_component::init);
            cx.executor().allow_parking();
            let name = format!("pdf-search-viewer-{}-{name}.pdf", std::process::id());
            let path = std::env::temp_dir().join(name);
            fs::write(&path, pdf(pages, "0 0 200 300")).unwrap();
            let (viewer, cx) = cx.add_window_view(|_, cx| Viewer::new(cx));
            cx.simulate_resize(size(px(432.), px(644.)));
            let mut fixture = Self { path, viewer, cx };
            let path = fixture.path.clone();
            fixture.update(|v, cx| v.show(1, &path, None, cx));
            fixture.until("first page", |v| v.geometry(0).is_some());
            fixture
        }

        fn update<R>(&mut self, f: impl FnOnce(&mut Viewer, &mut gpui::Context<Viewer>) -> R) -> R {
            self.viewer.update(self.cx, f)
        }

        #[track_caller]
        fn until(&mut self, what: &str, condition: impl Fn(&Viewer) -> bool) {
            for _ in 0..2000 {
                self.cx.run_until_parked();
                if self.viewer.read_with(self.cx, |v, _| condition(v)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("waited in vain for: {what}");
        }

        /// Window position of a place on a page.
        fn at(&self, page: usize, x: f32, y: f32) -> Point<Pixels> {
            self.viewer.read_with(self.cx, |v, _| {
                let pages = v.pages().unwrap();
                let left = (v.content_width() - pages.sizes[page].0 * v.scale) / 2.;
                let place = point(
                    px(left + x * v.scale),
                    px(pages.top(page, v.scale) + y * v.scale),
                );
                v.scroll.bounds().origin + v.scroll.offset() + place
            })
        }

        fn drag(&mut self, from: Point<Pixels>, to: Point<Pixels>) {
            self.cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
            self.cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::default());
            self.cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
        }

        fn click(&mut self, at: Point<Pixels>, click_count: usize) {
            self.cx.simulate_event(MouseDownEvent {
                position: at,
                button: MouseButton::Left,
                click_count,
                ..Default::default()
            });
            self.cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::default());
        }

        #[track_caller]
        fn copied(&mut self) -> String {
            self.cx.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string("-".into())));
            self.update(|v, cx| v.copy(cx));
            for _ in 0..2000 {
                self.cx.run_until_parked();
                let text = self.cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
                if text != "-" {
                    return text;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("nothing was copied");
        }
    }

    impl Drop for Fixture<'_> {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    const FIRST: &str = "BT /F 10 Tf 20 260 Td (Die Pr\\374fung ist) Tj 0 -12 Td (am Montag.) Tj ET";
    const SECOND: &str = "BT /F 10 Tf 20 260 Td (Zweite Seite) Tj ET";
    // Courier at 10 pt: characters are 6 pt wide, the first line lies at y = 32..42.

    #[gpui::test]
    fn mouse_selects_and_copy_takes_the_text(cx: &mut TestAppContext) {
        let mut f = Fixture::new("select", &[FIRST, SECOND, FIRST], cx);
        f.until("second page", |v| v.geometry(1).is_some());

        let (from, to) = (f.at(0, 45., 36.), f.at(0, 20. + 2.2 * 6., 50.));
        f.drag(from, to);
        assert_eq!(f.copied(), "Prüfung ist\nam");
        // Backwards selects the same.
        f.drag(to, from);
        assert_eq!(f.copied(), "Prüfung ist\nam");

        // Double click: word, triple click: line, dragging on extends by whole words.
        let at = f.at(0, 60., 36.);
        f.click(at, 2);
        assert_eq!(f.copied(), "Prüfung");
        f.click(at, 3);
        assert_eq!(f.copied(), "Die Prüfung ist");

        // Across the page boundary.
        let (from, to) = (f.at(0, 20. + 3. * 6., 50.), f.at(1, 20. + 6. * 6., 36.));
        f.drag(from, to);
        assert_eq!(f.copied(), "Montag.\nZweite");

        // Everything, including pages that have never been shown.
        f.update(|v, cx| v.select_all(cx));
        let all = "Die Prüfung ist\nam Montag.\nZweite Seite\nDie Prüfung ist\nam Montag.";
        let lines: Vec<String> = f.copied().lines().map(|l| l.trim_end().into()).collect();
        assert_eq!(lines.join("\n"), all);

        // A plain click clears the selection.
        f.click(at, 1);
        assert!(f.viewer.read_with(f.cx, |v, _| v.selected().is_none()));
    }

    #[gpui::test]
    fn dragging_past_the_edge_scrolls(cx: &mut TestAppContext) {
        let mut f = Fixture::new("autoscroll", &[FIRST; 6], cx);
        // The scrollbar is not text. On Linux it only appears under the pointer.
        let bar = point(px(427.), px(300.));
        f.cx.simulate_mouse_move(bar, None, Modifiers::default());
        f.cx.run_until_parked();
        f.cx.simulate_click(bar, Modifiers::default());
        assert!(f.viewer.read_with(f.cx, |v, _| v.selection.is_none() && v.drag.is_none()));

        f.update(|v, cx| v.scroll_by(-1e6, cx));
        f.cx.run_until_parked();
        let start = f.at(0, 21., 36.);
        f.cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        let below = point(px(200.), px(700.));
        f.cx.simulate_mouse_move(below, MouseButton::Left, Modifiers::default());
        for _ in 0..30 {
            f.cx.executor().advance_clock(Duration::from_millis(30));
            f.cx.run_until_parked();
        }
        let scrolled = f.viewer.read_with(f.cx, |v, _| v.scroll_y());
        assert!(scrolled > 300., "{scrolled}");
        assert!(f.viewer.read_with(f.cx, |v, _| v.drag_scroll.is_some()));
        // Releasing the button ends it, wherever the pointer is.
        f.cx.simulate_mouse_up(below, MouseButton::Left, Modifiers::default());
        f.cx.executor().advance_clock(Duration::from_millis(60));
        f.cx.run_until_parked();
        let end = f.viewer.read_with(f.cx, |v, _| v.scroll_y());
        f.cx.executor().advance_clock(Duration::from_millis(300));
        f.cx.run_until_parked();
        assert_eq!(f.viewer.read_with(f.cx, |v, _| (v.scroll_y(), v.drag_scroll.is_none())), (end, true));
        assert!(f.viewer.read_with(f.cx, |v, _| v.selected().is_some()));
    }

    #[gpui::test]
    fn changed_file_reloads_at_the_same_place(cx: &mut TestAppContext) {
        let mut f = Fixture::new("reload", &[FIRST; 6], cx);
        f.update(|v, cx| v.step_page(3, cx));
        f.until("fourth page", |v| v.geometry(3).is_some());
        f.update(|v, cx| v.scroll_by(70., cx));
        f.cx.run_until_parked();
        let place = |v: &Viewer| (v.current_page(), v.scroll_y());
        let before = f.viewer.read_with(f.cx, |v, _| place(v));
        assert_eq!(before.0, Some(3));

        // A version that is not finished yet changes nothing.
        fs::write(&f.path, b"%PDF-1.4 half").unwrap();
        f.update(|v, cx| v.content_changed(1, cx));
        f.until("failed attempt", |v| v.doc.as_ref().unwrap().reload.is_none() && !v.busy);
        assert_eq!(f.viewer.read_with(f.cx, |v, _| place(v)), before);
        assert_eq!(f.viewer.read_with(f.cx, |v, _| v.pages().unwrap().sizes.len()), 6);

        fs::write(&f.path, pdf(&[SECOND; 5], "0 0 200 300")).unwrap();
        f.update(|v, cx| v.content_changed(2, cx));
        f.until("new version", |v| v.pages().unwrap().sizes.len() == 5 && v.geometry(3).is_some());
        assert_eq!(f.viewer.read_with(f.cx, |v, _| place(v)), before);
        let at = f.at(3, 25., 36.);
        f.click(at, 3);
        assert_eq!(f.copied(), "Zweite Seite");

        // Fewer pages than the one being read: the last page.
        fs::write(&f.path, pdf(&[SECOND; 2], "0 0 200 300")).unwrap();
        f.update(|v, cx| v.content_changed(3, cx));
        f.until("short version", |v| v.pages().unwrap().sizes.len() == 2);
        assert_eq!(f.viewer.read_with(f.cx, |v, _| v.current_page()), Some(1));
    }

    #[gpui::test]
    fn recognised_text_appears_without_reloading(cx: &mut TestAppContext) {
        // Many shapes and no text, as when text was converted to outlines.
        let shapes = "10 10 m 20 10 30 20 30 30 c 30 40 20 50 10 50 c 5 40 5 30 5 20 c \
                      6 18 7 16 8 14 c 9 12 9 11 10 10 c 1 1 2 2 3 3 c 4 4 5 5 6 6 c \
                      1 1 2 2 3 3 c f\n"
            .repeat(50);
        let mut f = Fixture::new("ocr", &[&shapes], cx);
        assert!(f.viewer.read_with(f.cx, |v, _| v.geometry(0).unwrap().wants_ocr));
        let hash = f.viewer.read_with(f.cx, |v, _| v.doc.as_ref().unwrap().hash);
        let rect = |i: usize| crate::pdf::Rect {
            x0: 50. + 10. * i as f32,
            y0: 100.,
            x1: 60. + 10. * i as f32,
            y1: 120.,
        };
        let line = "Größe".chars().enumerate().map(|(i, c)| (c, rect(i))).collect();
        crate::ocr::store(hash, 0, &[line]).unwrap();
        f.update(|v, cx| {
            v.set_query("größe".into(), cx);
            v.content_changed(hash, cx);
        });
        f.until("text", |v| !v.geometry(0).unwrap().wants_ocr);
        let marks = f.update(|v, _| v.marks(v.doc.as_ref().unwrap().key, 0));
        assert_eq!(marks.len(), 1);
        assert_eq!((marks[0].1[0].x0, marks[0].1[0].x1), (50., 100.));
        let at = f.at(0, 75., 110.);
        f.click(at, 2);
        assert_eq!(f.copied(), "Größe");
    }

    #[gpui::test]
    fn wheel_scrolls_and_ctrl_wheel_zooms_at_the_cursor(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (viewer, cx) = cx.add_window_view(|_, cx| {
            let mut viewer = Viewer::new(cx);
            viewer.busy = true; // Draw nothing, this is only about the layout.
            viewer.scale = 0.;
            viewer.doc = Some(Doc {
                id: 1,
                key: 1,
                hash: 0,
                reload: None,
                deleted: false,
                path: "x.pdf".into(),
                name: "x".into(),
                state: State::Ready(Pages::new(vec![(600., 800.); 20])),
            });
            viewer
        });
        cx.simulate_resize(size(px(800.), px(644.)));
        cx.run_until_parked();
        let at = point(px(300.), px(244.)); // 200 below the toolbar.
        let mut wheel = |lines: f32, modifiers: Modifiers| {
            cx.simulate_event(ScrollEvent {
                position: at,
                delta: ScrollDelta::Lines(point(0., lines)),
                modifiers,
                ..Default::default()
            });
            cx.run_until_parked();
            viewer.read_with(cx, |v, _| (v.scroll_y(), v.scale))
        };
        wheel(-3., Modifiers::default()); // Only then the layout is known.
        let (y0, fit) = wheel(-60., Modifiers::default());
        assert!(y0 > 1000., "{y0} {fit}");
        let (y1, zoomed) = wheel(6., Modifiers::control());
        assert!((zoomed / fit - 1.21).abs() < 0.01, "{fit} -> {zoomed}");

        // The same point of the page is under the pointer before and after.
        let pages = Pages::new(vec![(600., 800.); 20]);
        let under = |y: f32, scale: f32| {
            let page = pages.page_at(y + 200., scale);
            (page, (y + 200. - pages.top(page, scale)) / scale)
        };
        let ((p0, d0), (p1, d1)) = (under(y0, fit), under(y1, zoomed));
        assert_eq!(p0, p1);
        assert!((d0 - d1).abs() < 1., "{d0} / {d1}");
    }

    #[test]
    fn page_layout() {
        let pages = Pages::new(vec![(100., 200.), (100., 50.), (100., 200.)]);
        assert_eq!(pages.top(1, 2.), PAD + 400. + GAP);
        assert_eq!(pages.height(1.), PAD + 450. + 2. * GAP + PAD);
        assert_eq!(pages.page_at(0., 1.), 0);
        assert_eq!(pages.page_at(pages.top(1, 1.), 1.), 1);
        assert_eq!(pages.page_at(1e9, 1.), 2);
        assert_eq!(pages.visible(PAD + 190., 40., 1.), 0..2);
    }
}
