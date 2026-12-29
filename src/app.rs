//! Main window: search box, hit list, status.

use std::{
    collections::HashMap,
    ops::Range,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Icon, IconName, Sizable, TitleBar,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    kbd::Kbd,
    popover::Popover,
    progress::Progress as ProgressBar,
    resizable::{h_resizable, resizable_panel},
    scroll::Scrollbar,
    tooltip::Tooltip,
    v_flex,
};

use crate::{
    index::{self, DocText, Hit, Results, Row, Status},
    platform::SHORTCUT,
    state, text,
    viewer::Viewer,
    watch::{Message, Progress, Service},
};

actions!(
    pdf_search,
    [
        FocusSearch, OpenFolder, NextHit, PreviousHit, NextPage, PreviousPage, ZoomIn, ZoomOut,
        ZoomFit, ScrollUp, ScrollDown, GoToStart, GoToEnd, Copy, SelectAll
    ]
);

const ROW_HEIGHT: f32 = 52.;
/// Hits are updated at most this often while indexing.
const REFRESH: Duration = Duration::from_millis(250);

/// A key together with [`SHORTCUT`].
macro_rules! shortcut {
    ($key:literal) => {
        if cfg!(target_os = "macos") { concat!("cmd-", $key) } else { concat!("ctrl-", $key) }
    };
}

pub fn bind_keys(cx: &mut App) {
    let window = Some("PdfSearch");
    // The single-line search box has no use for page up/down; there they turn PDF pages.
    let input = Some("Input");
    cx.bind_keys([
        KeyBinding::new(shortcut!("f"), FocusSearch, window),
        KeyBinding::new(shortcut!("o"), OpenFolder, window),
        KeyBinding::new("f3", NextHit, window),
        KeyBinding::new("shift-f3", PreviousHit, window),
        KeyBinding::new("enter", NextHit, window),
        KeyBinding::new("shift-enter", PreviousHit, window),
        KeyBinding::new("pagedown", NextPage, window),
        KeyBinding::new("pageup", PreviousPage, window),
        KeyBinding::new("pagedown", NextPage, input),
        KeyBinding::new("pageup", PreviousPage, input),
        KeyBinding::new(shortcut!("="), ZoomIn, window),
        KeyBinding::new(shortcut!("+"), ZoomIn, window),
        KeyBinding::new(shortcut!("-"), ZoomOut, window),
        KeyBinding::new(shortcut!("0"), ZoomFit, window),
        KeyBinding::new("up", ScrollUp, window),
        KeyBinding::new("down", ScrollDown, window),
        KeyBinding::new("home", GoToStart, window),
        KeyBinding::new("end", GoToEnd, window),
        // The search box has its own versions, which win while it has the focus.
        KeyBinding::new(shortcut!("c"), Copy, window),
        KeyBinding::new("ctrl-insert", Copy, window),
        KeyBinding::new(shortcut!("a"), SelectAll, window),
    ]);
}

struct FileEntry {
    id: u32,
    doc: Option<Arc<DocText>>,
    path: PathBuf,
    name: SharedString,
    /// Folder relative to the opened folder.
    folder: SharedString,
}

pub struct PdfSearch {
    focus: FocusHandle,
    input: Entity<InputState>,
    viewer: Entity<Viewer>,
    folder: Option<PathBuf>,
    /// Counts opened folders so that document keys stay unique.
    epoch: u64,
    /// In the order of the list.
    files: Vec<FileEntry>,
    /// Where a document is in `files`.
    places: HashMap<u32, usize>,
    /// The folder has been listed.
    listed: bool,
    progress: Progress,
    /// The folder itself can be reached.
    reachable: bool,
    index: Option<(Service, Task<()>)>,

    query: String,
    results: Results,
    current: Option<Hit>,
    /// Enter was pressed before the hits for the query had arrived.
    pending_step: Option<bool>,
    search_stop: Arc<AtomicBool>,
    search_task: Option<Task<()>>,
    /// Documents were added since the running search began.
    stale: bool,

    list: UniformListScrollHandle,
    only_problems: bool,
    _subscriptions: Vec<Subscription>,
}

impl PdfSearch {
    pub fn new(folder: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input =
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(format!("Search all PDFs ({SHORTCUT} F)"))
            });
        input.update(cx, |input, cx| input.focus(window, cx));
        let subscriptions = vec![
            // Enter arrives as `NextHit`; the single-line search box passes it on.
            cx.subscribe(&input, |this, input, event, cx| {
                let query = text::normalize_query(&input.read(cx).value());
                if matches!(event, InputEvent::Change) && query != this.query {
                    this.query = query;
                    this.pending_step = None;
                    this.search(cx);
                }
            }),
            cx.observe_window_appearance(window, |_, window, cx| {
                gpui_component::Theme::sync_system_appearance(Some(window), cx);
            }),
        ];
        let mut this = Self {
            focus: cx.focus_handle(),
            input,
            viewer: cx.new(Viewer::new),
            folder: None,
            epoch: 0,
            files: Vec::new(),
            places: HashMap::new(),
            listed: false,
            progress: Progress::default(),
            reachable: true,
            index: None,
            query: String::new(),
            results: Results::default(),
            current: None,
            pending_step: None,
            search_stop: Arc::default(),
            search_task: None,
            stale: false,
            list: UniformListScrollHandle::new(),
            only_problems: false,
            _subscriptions: subscriptions,
        };
        if let Some(folder) = folder {
            this.open_folder(folder, cx);
        }
        this
    }

    fn open_folder(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        state::remember_folder(&folder);
        self.epoch += 1;
        self.files.clear();
        self.places.clear();
        self.listed = false;
        self.progress = Progress::default();
        self.reachable = true;
        self.current = None;
        self.only_problems = false;
        self.viewer.update(cx, |viewer, cx| viewer.close(cx));

        let exe = std::env::current_exe().unwrap_or_default();
        let (service, messages) = Service::start(folder.clone(), exe);
        self.folder = Some(folder);
        let task = cx.spawn(async move |this, cx| {
            while let Ok(first) = messages.recv().await {
                // Process everything waiting at once: one redraw instead of many.
                let mut batch = vec![first];
                while let Ok(message) = messages.try_recv() {
                    batch.push(message);
                }
                if this.update(cx, |this, cx| this.on_index(batch, cx)).is_err() {
                    break;
                }
            }
        });
        self.index = Some((service, task));
        self.search(cx);
        cx.notify();
    }

    fn on_index(&mut self, batch: Vec<Message>, cx: &mut Context<Self>) {
        for message in batch {
            match message {
                Message::Files(files) => self.on_files(files, cx),
                Message::Doc(id, doc) => {
                    let Some(place) = self.places.get(&id) else { continue };
                    let hash = doc.hash;
                    self.files[*place].doc = Some(doc);
                    self.stale = true;
                    if self.viewer.read(cx).doc_id() == Some(self.doc_key(id)) {
                        self.viewer.update(cx, |viewer, cx| viewer.content_changed(hash, cx));
                    }
                }
                Message::Progress(progress) => self.progress = progress,
                Message::Folder(reachable) => self.reachable = reachable,
            }
        }
        if self.stale && self.search_task.is_none() {
            self.search(cx);
        }
        cx.notify();
    }

    fn on_files(&mut self, files: Vec<(u32, PathBuf)>, cx: &mut Context<Self>) {
        let root = self.folder.clone().unwrap_or_default();
        let mut docs: HashMap<u32, Option<Arc<DocText>>> =
            self.files.drain(..).map(|f| (f.id, f.doc)).collect();
        self.places = files.iter().enumerate().map(|(place, (id, _))| (*id, place)).collect();
        self.files = files
            .into_iter()
            .map(|(id, path)| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                let folder = path.parent().unwrap_or(&path);
                let folder = folder.strip_prefix(&root).unwrap_or(folder);
                FileEntry {
                    id,
                    doc: docs.remove(&id).flatten(),
                    name: name.into_owned().into(),
                    folder: folder.to_string_lossy().into_owned().into(),
                    path,
                }
            })
            .collect();
        self.listed = true;
        self.stale = true;
        // Results of deleted files disappear at once, their entries no longer exist.
        let anchor = self.anchor();
        self.results.retain(|id| self.places.contains_key(&id));
        self.restore(anchor);
        if let Some(shown) = self.viewer.read(cx).doc_id() {
            let path = self.places.get(&(shown as u32)).map(|p| self.files[*p].path.clone());
            self.viewer.update(cx, |viewer, cx| viewer.moved(path.as_deref(), cx));
        }
    }

    fn file(&self, id: u32) -> Option<&FileEntry> {
        self.files.get(*self.places.get(&id)?)
    }

    /// Files are still being read, so results may be missing.
    fn indexing(&self) -> bool {
        !self.listed || self.progress.files.0 < self.progress.files.1
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        self.search_stop.store(true, Ordering::Relaxed);
        self.stale = false;
        let stop = Arc::new(AtomicBool::new(false));
        self.search_stop = stop.clone();
        let docs: Vec<_> =
            self.files.iter().filter_map(|f| Some((f.id, f.doc.clone()?))).collect();
        let query = self.query.clone();
        self.search_task = Some(cx.spawn(async move |this, cx| {
            let search = cx.background_spawn(async move { index::search(&docs, query, &stop) });
            let Some(results) = search.await else { return };
            if this.update(cx, |this, cx| this.on_results(results, cx)).is_err() {
                return;
            }
            cx.background_executor().timer(REFRESH).await;
            let _ = this.update(cx, |this, cx| {
                this.search_task = None;
                if this.stale {
                    this.search(cx);
                }
            });
        }));
    }

    /// The topmost visible hit and its row, unless the list is at the very top.
    fn anchor(&self) -> Option<(Hit, usize)> {
        let offset = self.list.0.borrow().base_handle.offset();
        let top = (-f32::from(offset.y) / ROW_HEIGHT).max(0.) as usize;
        (top > 0 && top < self.results.row_count()).then(|| {
            let hit = match self.results.row(top) {
                Row::Group(g) => self.results.groups[g].1.start,
                Row::Hit(h) => h,
            };
            (self.results.hits[hit], self.results.row_of_hit(hit))
        })
    }

    /// Changes further up must not move the list under the mouse.
    fn restore(&self, anchor: Option<(Hit, usize)>) {
        let Some((hit, old_row)) = anchor else { return };
        if let Some(position) = self.results.nearest(hit) {
            let shift = self.results.row_of_hit(position) as f32 - old_row as f32;
            let scroll = self.list.0.borrow().base_handle.clone();
            scroll.set_offset(scroll.offset() - point(px(0.), px(shift * ROW_HEIGHT)));
        }
    }

    fn on_results(&mut self, results: Results, cx: &mut Context<Self>) {
        let same_query = results.query == self.results.query;
        let anchor = self.anchor();
        let earlier = std::mem::replace(&mut self.results, results);
        let previous = self.current;
        self.current = previous
            .and_then(|c| {
                // The same place again after its document has changed; a new query needs an
                // exact match.
                if same_query {
                    self.results.follow(&earlier, c)
                } else {
                    self.results.position(c)
                }
            })
            .map(|p| self.results.hits[p]);
        if !same_query {
            self.list.scroll_to_item_strict(0, ScrollStrategy::Top);
        } else {
            self.restore(anchor);
        }
        let query = SharedString::from(self.results.query.clone());
        let current = self.current.map(|c| (c.page as usize, c.start as usize));
        self.viewer.update(cx, |viewer, cx| {
            viewer.set_query(query, cx);
            if previous != self.current {
                viewer.set_current(current, cx);
            }
        });
        if let Some(forward) = self.pending_step.take() {
            self.step(forward, cx);
        }
        cx.notify();
    }

    /// Jumps to the next or previous hit, across documents too.
    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.query != self.results.query {
            self.pending_step = Some(forward);
            return;
        }
        let count = self.results.hits.len();
        if count == 0 {
            return;
        }
        let position = self.current.and_then(|c| self.results.position(c));
        self.select(
            match (position, forward) {
                (Some(p), true) => (p + 1) % count,
                (Some(p), false) => (p + count - 1) % count,
                (None, true) => 0,
                (None, false) => count - 1,
            },
            cx,
        );
    }

    fn select(&mut self, position: usize, cx: &mut Context<Self>) {
        let hit = self.results.hits[position];
        self.current = Some(hit);
        self.list.scroll_to_item(self.results.row_of_hit(position), ScrollStrategy::Center);
        self.show(hit.doc, Some((hit.page as usize, hit.start as usize)), cx);
    }

    fn doc_key(&self, id: u32) -> u64 {
        self.epoch << 32 | id as u64
    }

    fn show(&mut self, id: u32, hit: Option<(usize, usize)>, cx: &mut Context<Self>) {
        let Some(path) = self.file(id).map(|f| f.path.clone()) else { return };
        let key = self.doc_key(id);
        if let Some((service, _)) = &self.index {
            service.prefer(Some(id));
        }
        self.viewer.update(cx, |viewer, cx| viewer.show(key, &path, hit, cx));
        cx.notify();
    }

    fn pick_folder(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open folder".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await
                && let Some(folder) = paths.into_iter().next()
            {
                let _ = this.update(cx, |this, cx| this.open_folder(folder, cx));
            }
        })
        .detach();
    }

    fn docs(&self) -> impl Iterator<Item = &Arc<DocText>> {
        self.files.iter().filter_map(|f| f.doc.as_ref())
    }

    fn with_status(&self, wanted: Status) -> usize {
        self.docs().filter(|d| d.status == wanted && d.wants_ocr.is_empty()).count()
    }

    /// Documents that are not or only partly searchable.
    fn problems(&self) -> Vec<u32> {
        self.files.iter().filter(|f| self.problem(f).is_some()).map(|f| f.id).collect()
    }

    fn problem(&self, file: &FileEntry) -> Option<SharedString> {
        let doc = file.doc.as_ref()?;
        match doc.status {
            Status::Unavailable => Some("In use".into()),
            Status::Ok | Status::NoText if !doc.wants_ocr.is_empty() => None,
            Status::Broken => Some("Unreadable".into()),
            Status::Locked => Some("Password-protected".into()),
            Status::NoText => Some("No text".into()),
            Status::Ok if doc.failed_pages > 0 => {
                Some(format!("{} pages damaged", doc.failed_pages).into())
            }
            Status::Ok => None,
        }
    }

    fn row(&self, id: impl Into<ElementId>, active: bool, cx: &App) -> Stateful<Div> {
        let theme = cx.theme();
        let hover = theme.list_hover;
        div()
            .id(id)
            .h(px(ROW_HEIGHT))
            .w_full()
            .px_3()
            .overflow_hidden()
            .cursor_pointer()
            .role(Role::Button)
            .border_l_2()
            .border_color(transparent_black())
            .when(active, |d| d.bg(theme.accent).border_color(rgb(0xff8a33)))
            .when(!active, |d| d.hover(move |s| s.bg(hover)))
    }

    fn file_row(
        &self,
        file: &FileEntry,
        row: Stateful<Div>,
        right: SharedString,
        warn: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let path = SharedString::from(file.path.to_string_lossy().into_owned());
        let theme = cx.theme();
        let color = if warn { theme.warning_foreground } else { theme.muted_foreground };
        row.flex()
            .items_center()
            .gap_2()
            .aria_label(file.name.clone())
            .tooltip(move |window, cx| Tooltip::new(path.clone()).build(window, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(file.name.clone()),
                    )
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis_start()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(file.folder.clone()),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .px_2()
                    .rounded(px(8.))
                    .bg(if warn { theme.warning } else { theme.muted })
                    .text_xs()
                    .text_color(color)
                    .child(right),
            )
    }

    fn result_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<Stateful<Div>> {
        let query_len = self.results.query.len();
        range
            .filter(|ix| *ix < self.results.row_count())
            .map(|ix| match self.results.row(ix) {
                Row::Group(group) => {
                    let (id, hits) = self.results.groups[group].clone();
                    let count = SharedString::from(hits.len().to_string());
                    let file = self.file(id).expect("results only name listed files");
                    let row = self
                        .row(("row", ix), false, cx)
                        .border_l_0()
                        .pl(px(14.))
                        .border_t_1()
                        .border_color(cx.theme().border);
                    self.file_row(file, row, count, false, cx)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if hits.start < this.results.hits.len() {
                                this.select(hits.start, cx);
                            }
                        }))
                }
                Row::Hit(position) => {
                    let hit = self.results.hits[position];
                    // Between a change and the next search the text may already be a different one.
                    let page = self
                        .file(hit.doc)
                        .and_then(|f| f.doc.as_ref()?.pages.get(hit.page as usize))
                        .filter(|p| p.contains(hit.start as usize, &self.results.query));
                    let (snippet, range) = page
                        .map(|page| text::snippet(page, hit.start as usize, query_len))
                        .unwrap_or_default();
                    let recognised = page.is_some_and(|p| p.is_ocr(hit.start as usize));
                    let theme = cx.theme();
                    let emphasis = HighlightStyle {
                        color: Some(if theme.is_dark() { rgb(0xffb861) } else { rgb(0xb84300) }.into()),
                        font_weight: Some(FontWeight::BOLD),
                        ..Default::default()
                    };
                    let muted = theme.muted_foreground;
                    self.row(("row", ix), self.current == Some(hit), cx)
                        .aria_label(format!("Page {}: {snippet}", hit.page + 1))
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .w(px(44.))
                                .flex_none()
                                .text_xs()
                                .text_color(muted)
                                .child(format!("p. {}", hit.page + 1))
                                .when(recognised, |d| {
                                    d.child(div().text_size(px(9.)).opacity(0.75).child("OCR"))
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_sm()
                                .line_height(px(20.))
                                .line_clamp(2)
                                .text_ellipsis()
                                .child(
                                    StyledText::new(snippet).with_highlights([(range, emphasis)]),
                                ),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(position) = this.results.position(hit) {
                                this.select(position, cx);
                            }
                        }))
                }
            })
            .collect()
    }

    fn file_rows(
        &mut self,
        ids: &[u32],
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<Stateful<Div>> {
        let shown = self.viewer.read(cx).doc_id();
        ids.get(range)
            .unwrap_or_default()
            .iter()
            .filter_map(|id| self.file(*id))
            .map(|file| {
                let id = file.id;
                let problem = self.problem(file);
                let warn = problem.is_some();
                let right = problem.unwrap_or_else(|| match &file.doc {
                    Some(doc) if doc.pages.len() == 1 => "1 page".into(),
                    Some(doc) => format!("{} pages", doc.pages.len()).into(),
                    None => "…".into(),
                });
                let row = self.row(("file", id as usize), shown == Some(self.doc_key(id)), cx);
                self.file_row(file, row, right, warn, cx)
                    .on_click(cx.listener(move |this, _, _, cx| this.show(id, None, cx)))
            })
            .collect()
    }

    fn summary(&self) -> String {
        if self.only_problems {
            return "Files that are not (fully) searchable".into();
        }
        if self.query.is_empty() {
            return "All documents".into();
        }
        let count = self.results.hits.len();
        if count == 0 {
            return if self.indexing() || self.results.query != self.query {
                "Searching…".into()
            } else {
                "No results".into()
            };
        }
        let docs = self.results.groups.len();
        let docs = if docs == 1 { "1 document".into() } else { format!("{docs} documents") };
        match self.current.and_then(|c| self.results.position(c)) {
            _ if count == 1 => format!("1 result in {docs}"),
            Some(p) => format!("Result {} of {count} in {docs}", p + 1),
            None => format!("{count} results in {docs}"),
        }
    }

    fn render_sidebar(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let problems = self.problems();
        self.only_problems &= !problems.is_empty();
        let show_files = self.only_problems || self.query.is_empty();
        let list = if show_files {
            let ids =
                if self.only_problems {
                    problems.clone()
                } else {
                    self.files.iter().map(|f| f.id).collect()
                };
            uniform_list(
                "files",
                ids.len(),
                cx.processor(move |this, range, _, cx| this.file_rows(&ids, range, cx)),
            )
        } else {
            uniform_list(
                "results",
                self.results.row_count(),
                cx.processor(|this, range, _, cx| this.result_rows(range, cx)),
            )
        };
        let theme = cx.theme();
        let has_hits = !show_files && !self.results.hits.is_empty();
        v_flex()
            .size_full()
            .bg(theme.sidebar)
            .child(
                div().p_3().pb_2().child(
                    Input::new(&self.input).prefix(IconName::Search).cleanable(true),
                ),
            )
            .child(
                h_flex()
                    .h(px(30.))
                    .flex_none()
                    .px_3()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(self.summary()),
                    )
                    .when(has_hits, |d| {
                        d.child(
                            Button::new("previous-hit")
                                .ghost()
                                .xsmall()
                                .icon(IconName::ArrowUp)
                                .tooltip("Previous result (Shift F3)")
                                .on_click(cx.listener(|this, _, _, cx| this.step(false, cx))),
                        )
                        .child(
                            Button::new("next-hit")
                                .ghost()
                                .xsmall()
                                .icon(IconName::ArrowDown)
                                .tooltip("Next result (F3)")
                                .on_click(cx.listener(|this, _, _, cx| this.step(true, cx))),
                        )
                    }),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(list.size_full().track_scroll(&self.list))
                    .child(Scrollbar::vertical(&self.list)),
            )
            .child(self.render_status(problems.len(), cx))
    }

    fn render_status(&self, problems: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let total = self.files.len();
        let (indexing, (done, all)) = (self.indexing(), self.progress.files);
        let (read, scans) = self.progress.ocr;
        let status = if !self.reachable {
            "Folder not available".to_string()
        } else if !self.listed {
            "Scanning folder…".to_string()
        } else if indexing {
            format!("{done} of {all} PDFs read")
        } else if read < scans {
            format!("Recognizing text: {read} of {scans} pages")
        } else {
            let pages: usize = self.docs().map(|d| d.pages.len()).sum();
            format!("{total} PDFs, {pages} pages")
        };
        let bar = if indexing { Some((done, all)) } else { Some((read, scans)) };
        let bar = bar.filter(|(done, all)| done < all);
        let unreadable = self.with_status(Status::Broken)
            + self.with_status(Status::Locked)
            + self.with_status(Status::Unavailable);
        let no_text = self.with_status(Status::NoText);
        let mut parts = Vec::new();
        if unreadable > 0 {
            parts.push(format!("{unreadable} unreadable"));
        }
        if no_text > 0 {
            parts.push(format!("{no_text} without text"));
        }
        if problems > unreadable + no_text {
            parts.push(format!("{} partly damaged", problems - unreadable - no_text));
        }
        let theme = cx.theme();
        v_flex()
            .flex_none()
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .text_color(theme.muted_foreground)
            .when_some(bar, |d, (done, all)| {
                // Text recognition may take a while; a thinner line is less of a distraction.
                d.child(
                    ProgressBar::new("index")
                        .h(px(if indexing { 3. } else { 1. }))
                        .value(done as f32 / all as f32 * 100.),
                )
            })
            .child(
                h_flex()
                    .h(px(34.))
                    .px_3()
                    .gap_2()
                    .child(div().flex_1().min_w_0().truncate().child(status))
                    .when(!parts.is_empty(), |d| {
                        let label = parts.join(", ");
                        d.child(
                            Button::new("problems")
                                .ghost()
                                .xsmall()
                                .icon(if self.only_problems {
                                    IconName::Close
                                } else {
                                    IconName::TriangleAlert
                                })
                                .label(label)
                                .tooltip(if self.only_problems {
                                    "Back to the normal view"
                                } else {
                                    "Show affected files"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.only_problems = !this.only_problems;
                                    this.list.scroll_to_item_strict(0, ScrollStrategy::Top);
                                    cx.notify();
                                })),
                        )
                    }),
            )
    }
}

/// All shortcuts and what they do, for the overview in the title bar. Belongs to [`bind_keys`].
fn shortcuts() -> Vec<(Vec<String>, &'static str)> {
    let with = |key: &str| format!("{SHORTCUT} {key}");
    let keys = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<Vec<_>>();
    vec![
        (vec![with("F")], "Go to the search box"),
        (keys(&["Enter", "F3"]), "Next result"),
        (keys(&["Shift Enter", "Shift F3"]), "Previous result"),
        (keys(&["Page Up", "Page Down"]), "Previous / next page"),
        (keys(&["↑", "↓"]), "Scroll"),
        (keys(&["Home", "End"]), "Start / end of the document"),
        (vec![with("+"), with("-")], "Zoom in / out"),
        (vec![with("Mouse wheel")], "Zoom at the pointer"),
        (vec![with("0")], "Fit to window width"),
        (vec![with("C")], "Copy the selected text"),
        (vec![with("A")], "Select the whole document"),
        (vec![with("O")], "Open another folder"),
    ]
}

fn shortcut_overview() -> impl IntoElement {
    Popover::new("shortcuts")
        .anchor(Anchor::TopRight)
        .trigger(
            Button::new("shortcuts-button")
                .ghost()
                .small()
                .icon(Icon::empty().data(include_bytes!("../assets/keyboard.svg")))
                .tooltip("Keyboard shortcuts"),
        )
        .content(|_, _, _| {
            v_flex()
                .w(px(420.))
                .gap_2()
                .text_sm()
                .child(div().font_weight(FontWeight::SEMIBOLD).child("Keyboard shortcuts"))
                .children(shortcuts().into_iter().map(|(keys, effect)| {
                    h_flex()
                        .justify_between()
                        .gap_4()
                        .child(effect)
                        .child(h_flex().gap_1().children(keys.into_iter().map(Kbd::label)))
                }))
        })
}

impl Render for PdfSearch {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let folder = self.folder.as_ref().map(|f| f.to_string_lossy().into_owned());
        let title = h_flex()
            .gap_3()
            .min_w_0()
            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child("PDF Search"))
            .child(
                Button::new("open-folder")
                    .ghost()
                    .small()
                    .icon(IconName::FolderOpen)
                    .label(folder.unwrap_or_else(|| "Open folder…".into()))
                    .tooltip(format!("Open another folder ({SHORTCUT} O)"))
                    .on_click(cx.listener(|this, _, _, cx| this.pick_folder(cx))),
            );
        let body = if self.folder.is_some() {
            h_resizable("split")
                .child(
                    resizable_panel()
                        .size(px(400.))
                        .size_range(px(280.)..px(900.))
                        .child(self.render_sidebar(cx)),
                )
                .child(resizable_panel().child(self.viewer.clone()))
                .into_any_element()
        } else {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_4()
                .child("Choose a folder with PDFs. Subfolders are searched too.")
                .child(
                    Button::new("open-folder-large")
                        .primary()
                        .icon(IconName::FolderOpen)
                        .label("Open folder")
                        .on_click(cx.listener(|this, _, _, cx| this.pick_folder(cx))),
                )
                .into_any_element()
        };
        v_flex()
            .key_context("PdfSearch")
            .track_focus(&self.focus)
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.input.update(cx, |input, cx| {
                    input.focus(window, cx);
                    input.select_all(window, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &OpenFolder, _, cx| this.pick_folder(cx)))
            .on_action(cx.listener(|this, _: &NextHit, _, cx| this.step(true, cx)))
            .on_action(cx.listener(|this, _: &PreviousHit, _, cx| this.step(false, cx)))
            .on_action(cx.listener(|this, _: &NextPage, _, cx| {
                this.viewer.update(cx, |v, cx| v.step_page(1, cx));
            }))
            .on_action(cx.listener(|this, _: &PreviousPage, _, cx| {
                this.viewer.update(cx, |v, cx| v.step_page(-1, cx));
            }))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| {
                this.viewer.update(cx, |v, cx| v.zoom_by(1.2, cx));
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| {
                this.viewer.update(cx, |v, cx| v.zoom_by(1. / 1.2, cx));
            }))
            .on_action(cx.listener(|this, _: &ZoomFit, _, cx| {
                this.viewer.update(cx, |v, cx| v.zoom_fit(cx));
            }))
            .on_action(cx.listener(|this, _: &ScrollUp, _, cx| {
                this.viewer.update(cx, |v, cx| v.scroll_by(-80., cx));
            }))
            .on_action(cx.listener(|this, _: &ScrollDown, _, cx| {
                this.viewer.update(cx, |v, cx| v.scroll_by(80., cx));
            }))
            .on_action(cx.listener(|this, _: &GoToStart, _, cx| {
                this.viewer.update(cx, |v, cx| v.scroll_to_edge(false, cx));
            }))
            .on_action(cx.listener(|this, _: &GoToEnd, _, cx| {
                this.viewer.update(cx, |v, cx| v.scroll_to_edge(true, cx));
            }))
            .on_action(cx.listener(|this, _: &Copy, _, cx| {
                this.viewer.update(cx, |v, cx| v.copy(cx));
            }))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| {
                this.viewer.update(cx, |v, cx| v.select_all(cx));
            }))
            .child(TitleBar::new().child(title).child(shortcut_overview()))
            .child(div().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{FocusSearch, NextHit, PdfSearch, bind_keys};
    use crate::{
        index::{DocText, Status},
        pdf::tests::pdf,
        text,
        watch::Message,
    };
    use gpui::{
        AppContext, ClipboardItem, Entity, Focusable, TestAppContext, VisualTestContext, px, size,
    };

    fn doc(hash: u128, pages: &[&str]) -> Arc<DocText> {
        let page = |p: &&str| Arc::new(text::build_page(&[p.chars().collect()]).0);
        let mut doc = DocText::unreadable(Status::Ok);
        doc.hash = hash;
        doc.pages = pages.iter().map(page).collect();
        Arc::new(doc)
    }

    /// The main window with a folder whose files are reported by the test.
    fn open(cx: &mut TestAppContext) -> (Entity<PdfSearch>, &mut VisualTestContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            bind_keys(cx);
        });
        cx.executor().allow_parking();
        let mut view = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let app = cx.new(|cx| PdfSearch::new(None, window, cx));
            view = Some(app.clone());
            gpui_component::Root::new(app, window, cx)
        });
        let view = view.unwrap();
        cx.simulate_resize(size(px(1200.), px(800.)));
        view.update(cx, |this, cx| {
            this.folder = Some(std::env::temp_dir());
            cx.notify();
        });
        (view, cx)
    }

    fn report(view: &Entity<PdfSearch>, cx: &mut VisualTestContext, messages: Vec<Message>) {
        view.update(cx, |this, cx| this.on_index(messages, cx));
        settle(cx);
    }

    /// Lets the search and the pause after it pass.
    fn settle(cx: &mut VisualTestContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            cx.executor().advance_clock(super::REFRESH);
        }
        cx.run_until_parked();
    }

    fn files(names: &[(u32, &str)]) -> Message {
        let path = |name: &str| std::env::temp_dir().join(name);
        Message::Files(names.iter().map(|(id, name)| (*id, path(name))).collect())
    }

    #[gpui::test]
    fn query_and_selected_hit_survive_changes(cx: &mut TestAppContext) {
        let (view, cx) = open(cx);
        report(&view, cx, vec![
            files(&[(0, "a.pdf"), (1, "b.pdf"), (2, "c.pdf")]),
            Message::Doc(0, doc(10, &["Baum"])),
            Message::Doc(1, doc(11, &["x", "Baum und Baum"])),
            Message::Doc(2, doc(12, &["Baum"])),
        ]);
        cx.simulate_input("baum");
        settle(cx);
        for _ in 0..3 {
            cx.dispatch_action(NextHit);
        }
        let state = |cx: &mut VisualTestContext| {
            view.read_with(cx, |this, cx| {
                let hit = this.current.map(|h| (h.doc, h.page, h.start));
                (this.summary(), hit, this.viewer.read(cx).doc_id().map(|id| id as u32))
            })
        };
        assert_eq!(state(cx), ("Result 3 of 4 in 3 documents".into(), Some((1, 1, 9)), Some(1)));

        // A new file further up, and the selected document has changed a little.
        report(&view, cx, vec![
            files(&[(3, "0.pdf"), (0, "a.pdf"), (1, "b.pdf"), (2, "c.pdf")]),
            Message::Doc(3, doc(13, &["Baum Baum"])),
            Message::Doc(1, doc(21, &["x", "Ein Baum und ein Baum"])),
        ]);
        assert_eq!(state(cx), ("Result 5 of 6 in 4 documents".into(), Some((1, 1, 17)), Some(1)));

        // Renamed, then others deleted: still the same place.
        report(&view, cx, vec![files(&[(1, "neu.pdf"), (2, "c.pdf")])]);
        assert_eq!(state(cx), ("Result 2 of 3 in 2 documents".into(), Some((1, 1, 17)), Some(1)));

        // Deleting the document itself removes its hits; it stays open.
        report(&view, cx, vec![files(&[(2, "c.pdf")])]);
        assert_eq!(state(cx), ("1 result in 1 document".into(), None, Some(1)));
        assert_eq!(view.read_with(cx, |this, _| this.query.clone()), "baum");
    }

    #[gpui::test]
    fn copying_depends_on_the_focus(cx: &mut TestAppContext) {
        let (view, cx) = open(cx);
        let path = std::env::temp_dir().join(format!("pdf-search-app-{}.pdf", std::process::id()));
        std::fs::write(&path, pdf(&["BT /F 10 Tf 20 60 Td (Seitentext) Tj ET"], "0 0 200 100"))
            .unwrap();
        report(&view, cx, vec![Message::Files(vec![(0, path.clone())])]);
        view.update(cx, |this, cx| this.show(0, None, cx));
        let viewer = view.read_with(cx, |this, _| this.viewer.clone());
        let clipboard = |cx: &mut VisualTestContext| {
            cx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default()
        };
        // Until the page has been read.
        for _ in 0..1000 {
            cx.run_until_parked();
            if viewer.read_with(cx, |v, _| v.is_ready(0)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::fs::remove_file(&path).unwrap();

        cx.simulate_input("Suchwort");
        cx.dispatch_action(FocusSearch);
        cx.simulate_keystrokes("secondary-a secondary-c");
        assert_eq!(clipboard(cx), "Suchwort");
        cx.update(|window, cx| viewer.focus_handle(cx).focus(window, cx));
        cx.simulate_keystrokes("secondary-a secondary-c");
        assert_eq!(clipboard(cx).trim_end(), "Seitentext");

        // Clicking a page takes the focus from the search box; the context menu copies too.
        cx.dispatch_action(FocusSearch);
        let middle = gpui::point(px(800.), px(400.));
        cx.simulate_click(middle, Default::default());
        assert!(cx.update(|window, cx| viewer.focus_handle(cx).is_focused(window)));
        viewer.update(cx, |v, cx| v.select_all(cx));
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("-".into())));
        cx.run_until_parked();
        cx.simulate_mouse_down(middle, gpui::MouseButton::Right, Default::default());
        cx.simulate_mouse_up(middle, gpui::MouseButton::Right, Default::default());
        cx.run_until_parked();
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        assert_eq!(clipboard(cx).trim_end(), "Seitentext");

        // Without a selection nothing is overwritten.
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("alt".into())));
        viewer.update(cx, |v, cx| v.close(cx));
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(clipboard(cx), "alt");
    }
}
