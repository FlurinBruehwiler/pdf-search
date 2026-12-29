//! Keeps the text of a folder up to date.
//!
//! One thread owns the list of files. Whatever the file system reports only leads to a new look
//! at the folder a moment later; what has changed is decided by comparing file size and time.
//! Bursts, moved folders and lost notifications therefore need no special treatment. Text is
//! read by several helper processes, scanned pages by a single one with idle priority.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use async_channel::{Receiver, Sender};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher, event::ModifyKind};

use crate::{
    extract::Extractor,
    index::{DocText, SortKey, Status},
    platform::Priority,
};

/// Quiet time before looking at the folder again, and the longest delay if it never gets quiet.
const SETTLE: Duration = Duration::from_millis(250);
const SETTLE_LIMIT: Duration = Duration::from_millis(1500);
/// How often to check that the folder still exists.
const TICK: Duration = Duration::from_secs(2);
/// Without notifications (some network drives) the folder is searched this often instead.
const POLL: Duration = Duration::from_secs(20);
/// A file being written or locked is tried again after 0.5, 1, 2, … seconds.
const RETRIES: u32 = 7;
const MAX_HELPERS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Progress {
    /// Files read and files to read; equal when finished.
    pub files: (usize, usize),
    /// The same for scanned pages.
    pub ocr: (usize, usize),
}

pub enum Message {
    /// All files in order. An id stays the same when a file changes, is renamed or moved.
    Files(Vec<(u32, PathBuf)>),
    Doc(u32, Arc<DocText>),
    Progress(Progress),
    /// Whether the folder itself can be reached.
    Folder(bool),
}

enum Event {
    Changed(Vec<PathBuf>),
    Text { id: u32, version: u32, doc: DocText },
    Ocr { id: u32, page: u32, doc: Option<DocText> },
    Open(Option<u32>),
}

/// Stops everything when dropped.
pub struct Service {
    events: mpsc::Sender<Event>,
    stop: Arc<AtomicBool>,
}

impl Service {
    /// `exe` is the program for the helper processes, see [`crate::extract`].
    pub fn start(folder: PathBuf, exe: PathBuf) -> (Self, Receiver<Message>) {
        let (tx, rx) = async_channel::unbounded();
        let (events, event_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let service = Self { events: events.clone(), stop: stop.clone() };
        thread::spawn(move || Folder::new(folder, exe, events, tx, stop).run(event_rx));
        (service, rx)
    }

    /// Scanned pages of the document being read come first.
    pub fn prefer(&self, id: Option<u32>) {
        let _ = self.events.send(Event::Open(id));
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.prefer(None); // Wakes the thread up.
    }
}

type Stamp = (u64, SystemTime);

struct File {
    id: u32,
    stamp: Stamp,
    /// Counts reading jobs, so that late answers to earlier ones can be told apart.
    version: u32,
    /// Waiting for an answer to the current version.
    reading: bool,
    doc: Option<Arc<DocText>>,
    retries: u32,
    retry_at: Option<Instant>,
}

/// Document, version, path.
type Job = (u32, u32, PathBuf);
/// Document, content, page, path.
type OcrJob = (u32, u128, u32, PathBuf);

/// Jobs for the text helpers.
#[derive(Default)]
struct Queue {
    jobs: Mutex<VecDeque<Job>>,
    more: Condvar,
}

impl Queue {
    fn push(&self, job: Job) {
        self.jobs.lock().unwrap().push_back(job);
        self.more.notify_one();
    }

    fn pop(&self, patience: Duration) -> Option<Job> {
        let jobs = self.jobs.lock().unwrap();
        let (mut jobs, _) =
            self.more.wait_timeout_while(jobs, patience, |jobs| jobs.is_empty()).unwrap();
        jobs.pop_front()
    }
}

struct Folder {
    root: PathBuf,
    events: mpsc::Sender<Event>,
    out: Sender<Message>,
    stop: Arc<AtomicBool>,
    files: HashMap<PathBuf, File>,
    paths: HashMap<u32, PathBuf>,
    next_id: u32,
    queue: Arc<Queue>,
    ocr: mpsc::Sender<OcrJob>,
    ocr_busy: bool,
    ocr_done: usize,
    /// Files whose scanned pages have to wait until they have been read again.
    ocr_blocked: HashSet<u32>,
    read: usize,
    preferred: Option<u32>,
    progress: Progress,
    watcher: Option<(RecommendedWatcher, Option<SystemTime>)>,
    reachable: bool,
    /// Files named by notifications; read again even if size and time look the same.
    touched: HashSet<PathBuf>,
    first_event: Option<Instant>,
    scan_at: Option<Instant>,
}

fn created(path: &Path) -> Option<SystemTime> {
    path.metadata().ok()?.created().ok()
}

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = path.metadata().ok()?;
    Some((meta.len(), meta.modified().unwrap_or(SystemTime::UNIX_EPOCH)))
}

fn is_pdf(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

impl Folder {
    fn new(
        root: PathBuf,
        exe: PathBuf,
        events: mpsc::Sender<Event>,
        out: Sender<Message>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        let queue = Arc::new(Queue::default());
        // Leave some room for the interface and for drawing pages.
        let cores = thread::available_parallelism().map_or(4, |n| n.get());
        for _ in 0..cores.saturating_sub(2).clamp(1, MAX_HELPERS) {
            let (queue, stop) = (queue.clone(), stop.clone());
            let (events, exe) = (events.clone(), exe.clone());
            thread::spawn(move || {
                let mut helper = Extractor::new(exe, Priority::BelowNormal);
                while !stop.load(Ordering::Relaxed) {
                    let Some((id, version, path)) = queue.pop(TICK) else {
                        helper.rest();
                        continue;
                    };
                    let doc = helper.text(&path);
                    if events.send(Event::Text { id, version, doc }).is_err() {
                        break;
                    }
                }
            });
        }
        let (ocr, ocr_jobs) = mpsc::channel::<OcrJob>();
        let (ocr_events, ocr_stop) = (events.clone(), stop.clone());
        thread::spawn(move || {
            let mut helper = Extractor::new(exe, Priority::Idle);
            while !ocr_stop.load(Ordering::Relaxed) {
                match ocr_jobs.recv_timeout(TICK * 3) {
                    Ok((id, hash, page, path)) => {
                        let doc = helper.ocr(&path, hash, page);
                        if ocr_events.send(Event::Ocr { id, page, doc }).is_err() {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => helper.rest(),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        Self {
            root,
            events,
            out,
            stop,
            files: HashMap::new(),
            paths: HashMap::new(),
            next_id: 0,
            queue,
            ocr,
            ocr_busy: false,
            ocr_done: 0,
            ocr_blocked: HashSet::new(),
            read: 0,
            preferred: None,
            progress: Progress::default(),
            watcher: None,
            reachable: true,
            touched: HashSet::new(),
            first_event: None,
            scan_at: None,
        }
    }

    fn send(&self, message: Message) {
        let _ = self.out.send_blocking(message);
    }

    fn run(mut self, events: mpsc::Receiver<Event>) {
        // First watch, then look: this way no change can slip through in between.
        self.watch();
        self.scan();
        let mut next_tick = Instant::now() + TICK;
        while !self.stop.load(Ordering::Relaxed) {
            let retry = self.files.values().filter_map(|f| f.retry_at).min();
            let wake = [Some(next_tick), self.scan_at, retry].into_iter().flatten().min().unwrap();
            match events.recv_timeout(wake.saturating_duration_since(Instant::now())) {
                Ok(event) => {
                    self.handle(event);
                    // Take everything that is waiting before reporting progress.
                    while let Ok(event) = events.try_recv() {
                        self.handle(event);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            let now = Instant::now();
            if now >= next_tick {
                next_tick = now + TICK;
                self.check_folder();
            }
            if self.scan_at.is_some_and(|at| now >= at) {
                self.scan();
            }
            self.retry(now);
            self.next_ocr();
            self.report();
        }
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Changed(paths) => {
                self.touched.extend(paths.into_iter().filter(|p| is_pdf(p)));
                let now = Instant::now();
                let first = *self.first_event.get_or_insert(now);
                self.scan_at = Some((now + SETTLE).min(first + SETTLE_LIMIT));
            }
            Event::Text { id, version, doc } => self.on_text(id, version, doc),
            Event::Ocr { id, page, doc } => self.on_ocr(id, page, doc),
            Event::Open(id) => self.preferred = id,
        }
    }

    fn watch(&mut self) {
        let events = self.events.clone();
        let handler = move |event: notify::Result<notify::Event>| {
            let paths = match event {
                Ok(event) if event.need_rescan() => Vec::new(),
                Ok(event) => {
                    // Other programs' files do not matter. Without an extension it may be a folder.
                    let other = |p: &PathBuf| p.extension().is_some_and(|_| !is_pdf(p));
                    let content = matches!(event.kind, EventKind::Modify(ref m)
                        if !matches!(m, ModifyKind::Name(_)));
                    if content && event.paths.iter().all(other) {
                        return;
                    }
                    event.paths
                }
                // For instance a full buffer: look at everything.
                Err(_) => Vec::new(),
            };
            let _ = events.send(Event::Changed(paths));
        };
        self.watcher = notify::recommended_watcher(handler).ok().and_then(|mut watcher| {
            watcher.watch(&self.root, RecursiveMode::Recursive).ok()?;
            Some((watcher, created(&self.root)))
        });
        if self.watcher.is_none() {
            self.scan_at = Some(Instant::now() + POLL);
        }
    }

    fn check_folder(&mut self) {
        let there = self.root.is_dir();
        // A different folder under the same name needs a new watcher.
        let replaced = self.watcher.as_ref().is_some_and(|(_, c)| *c != created(&self.root));
        if there != self.reachable || (there && replaced) {
            self.watcher = None;
            if there {
                self.watch();
                self.scan_at = Some(Instant::now());
            }
            if there != self.reachable {
                self.reachable = there;
                self.send(Message::Folder(there));
            }
        }
    }

    /// Compares the folder with the known files.
    fn scan(&mut self) {
        self.scan_at = self.watcher.is_none().then(|| Instant::now() + POLL);
        self.first_event = None;
        let touched = std::mem::take(&mut self.touched);
        if !self.root.is_dir() {
            // Keep everything: a drive that was unplugged usually comes back.
            if self.reachable {
                self.reachable = false;
                self.watcher = None;
                self.send(Message::Folder(false));
            }
            return;
        }
        let mut found: HashMap<PathBuf, Stamp> = HashMap::new();
        let mut unreadable: Vec<PathBuf> = Vec::new();
        for entry in walkdir::WalkDir::new(&self.root) {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            match entry {
                Ok(e) if e.file_type().is_file() && is_pdf(e.path()) => {
                    if let Some(stamp) = stamp(e.path()) {
                        found.insert(e.into_path(), stamp);
                    }
                }
                Ok(_) => {}
                Err(e) => unreadable.push(e.path().unwrap_or(&self.root).to_path_buf()),
            }
        }
        // Not being able to look into a folder does not mean that its files are gone, unless
        // the folder itself is.
        unreadable.retain(|p| p.exists());
        let mut gone: Vec<PathBuf> = self
            .files
            .keys()
            .filter(|p| !found.contains_key(*p) && !unreadable.iter().any(|u| p.starts_with(u)))
            .cloned()
            .collect();
        let mut added: Vec<PathBuf> =
            found.keys().filter(|p| !self.files.contains_key(*p)).cloned().collect();
        added.sort_by_cached_key(|p| SortKey(p.to_string_lossy().to_lowercase()));
        let listing_changed = !gone.is_empty() || !added.is_empty();
        for path in added {
            let stamp = found[&path];
            // Same size and time as a file that has just disappeared: renamed or moved.
            let moved = |name: Option<&OsStr>| {
                gone.iter().position(|old| {
                    self.files[old].stamp == stamp && (name.is_none() || old.file_name() == name)
                })
            };
            let old = moved(path.file_name()).or_else(|| moved(None)).map(|i| gone.swap_remove(i));
            if let Some(old) = old {
                let file = self.files.remove(&old).unwrap();
                self.paths.insert(file.id, path.clone());
                let again = file.reading || file.doc.is_none();
                self.files.insert(path.clone(), file);
                if again {
                    self.start_reading(&path);
                }
                continue;
            }
            let id = self.next_id;
            self.next_id += 1;
            self.paths.insert(id, path.clone());
            let file = File {
                id,
                stamp,
                version: 0,
                reading: false,
                doc: None,
                retries: 0,
                retry_at: None,
            };
            self.files.insert(path.clone(), file);
            self.start_reading(&path);
        }
        for path in gone {
            let file = self.files.remove(&path).unwrap();
            self.paths.remove(&file.id);
        }
        if listing_changed || self.progress == Progress::default() {
            let mut list: Vec<_> = self.files.iter().map(|(p, f)| (f.id, p.clone())).collect();
            list.sort_by_cached_key(|(_, p)| SortKey(p.to_string_lossy().to_lowercase()));
            self.send(Message::Files(list));
        }
        let changed: Vec<PathBuf> = found
            .iter()
            .filter(|(p, stamp)| {
                let known = &self.files[*p];
                known.version > 0 && (known.stamp != **stamp || touched.contains(*p))
                    && !(known.reading && known.doc.is_none() && known.stamp == **stamp)
            })
            .map(|(p, _)| p.clone())
            .collect();
        for path in changed {
            let file = self.files.get_mut(&path).unwrap();
            file.stamp = found[&path];
            file.retries = 0;
            self.start_reading(&path);
        }
    }

    fn start_reading(&mut self, path: &Path) {
        let file = self.files.get_mut(path).unwrap();
        file.version += 1;
        file.reading = true;
        file.retry_at = None;
        self.queue.push((file.id, file.version, path.to_path_buf()));
    }

    fn on_text(&mut self, id: u32, version: u32, doc: DocText) {
        let Some(path) = self.paths.get(&id) else { return };
        let Some(file) = self.files.get_mut(path).filter(|f| f.version == version) else { return };
        file.reading = false;
        self.read += 1;
        // The file changed while it was being read.
        let now = stamp(path);
        let moving = now.is_some_and(|now| now != file.stamp);
        if let Some(now) = now {
            file.stamp = now;
        }
        let retry = match doc.status {
            Status::Ok | Status::NoText => moving,
            Status::Unavailable | Status::Broken => true,
            Status::Locked => moving,
        };
        // A broken file that has been lying around for a while will not repair itself.
        let fresh = file.stamp.1.elapsed().is_ok_and(|age| age < Duration::from_secs(120));
        let retry = retry && (moving || fresh || doc.status == Status::Unavailable);
        if retry && file.retries < RETRIES {
            file.retry_at = Some(Instant::now() + SETTLE * 2 * (1 << file.retries));
            file.retries += 1;
            // Until then the previous version is better than nothing.
            if file.doc.as_ref().is_some_and(|d| d.is_readable()) && !doc.is_readable() {
                return;
            }
        }
        self.ocr_blocked.remove(&id);
        if file.doc.as_ref().is_some_and(|d| {
            (d.hash, d.status, d.failed_pages) == (doc.hash, doc.status, doc.failed_pages)
                && d.wants_ocr.len() <= doc.wants_ocr.len()
        }) {
            return;
        }
        let doc = Arc::new(doc);
        file.doc = Some(doc.clone());
        self.send(Message::Doc(id, doc));
    }

    fn retry(&mut self, now: Instant) {
        let due: Vec<PathBuf> = self
            .files
            .iter()
            .filter(|(_, f)| f.retry_at.is_some_and(|at| now >= at))
            .map(|(p, _)| p.clone())
            .collect();
        for path in due {
            self.start_reading(&path);
        }
    }

    fn next_ocr(&mut self) {
        // Normal text first.
        if self.ocr_busy || self.files.values().any(|f| f.reading) {
            return;
        }
        let next = self
            .files
            .iter()
            .filter(|(_, f)| !self.ocr_blocked.contains(&f.id) && f.retry_at.is_none())
            .filter_map(|(p, f)| {
                let doc = f.doc.as_ref()?;
                Some((p, (f.id, doc.hash, *doc.wants_ocr.first()?)))
            })
            .min_by_key(|(p, job)| (self.preferred != Some(job.0), *p));
        if let Some((path, (id, hash, page))) = next {
            self.ocr_busy = self.ocr.send((id, hash, page, path.clone())).is_ok();
        }
    }

    fn on_ocr(&mut self, id: u32, page: u32, result: Option<DocText>) {
        self.ocr_busy = false;
        let Some(path) = self.paths.get(&id) else { return };
        let Some(file) = self.files.get_mut(path) else { return };
        let Some(doc) = &file.doc else { return };
        if result.as_ref().is_some_and(|r| r.hash != doc.hash) {
            // The file is a different one by now or cannot be opened. Reading it again sorts
            // that out.
            self.ocr_blocked.insert(id);
            self.touched.insert(path.clone());
            self.scan_at = Some(Instant::now() + SETTLE_LIMIT);
            return;
        }
        let mut new = (**doc).clone();
        new.wants_ocr.retain(|p| *p != page);
        match result.filter(|r| r.failed_pages == 0) {
            Some(mut read) => new.pages[page as usize] = read.pages.remove(0),
            None => {
                // The helper died on this page; do not let that happen at every start.
                let _ = crate::ocr::store(new.hash, page as usize, &[]);
            }
        }
        new.update_status();
        let doc = Arc::new(new);
        file.doc = Some(doc.clone());
        self.ocr_done += 1;
        self.send(Message::Doc(id, doc));
    }

    fn report(&mut self) {
        let reading = self.files.values().filter(|f| f.reading).count();
        let scans: usize =
            self.files.values().filter_map(|f| Some(f.doc.as_ref()?.wants_ocr.len())).sum();
        let progress = Progress {
            files: (self.read, self.read + reading),
            ocr: (self.ocr_done, self.ocr_done + scans),
        };
        if progress != self.progress {
            self.progress = progress;
            self.send(Message::Progress(progress));
        }
        // The next batch counts from zero again.
        if reading == 0 {
            self.read = 0;
        }
        if scans == 0 {
            self.ocr_done = 0;
        }
    }
}
