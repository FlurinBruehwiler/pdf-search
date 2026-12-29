//! Reading text in helper processes.
//!
//! A PDF from anywhere can make a parser hang, use up all memory or overflow the stack. In a
//! separate process that costs one file instead of the whole app. It also allows a lower
//! priority, and the memory needed for indexing is really gone afterwards.

use std::{
    io::{self, BufReader, BufWriter, Read, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use crate::{
    index::{DocText, Status},
    ocr,
    pdf::{Document, OpenError},
    platform::{self, Priority},
    text::PageText,
};

const ARGUMENT: &str = "--extract-worker";
/// A helper that takes longer than this for one job is stuck.
const PATIENCE: Duration = Duration::from_secs(90);

const TEXT: usize = 0;
const OCR: usize = 1;

/// Must be the first thing in `main`: if this process is a helper, it works through its jobs
/// here and exits.
pub fn run_if_worker() {
    if std::env::args_os().nth(1).is_some_and(|a| a == ARGUMENT) {
        // Ends with an error as soon as the app closes the pipe.
        let _ = serve(io::stdin().lock(), BufWriter::new(io::stdout().lock()));
        std::process::exit(0);
    }
}

fn serve(mut input: impl Read, mut output: impl Write) -> io::Result<()> {
    let mut recogniser = Recogniser::default();
    loop {
        let job = read_u32(&mut input)?;
        let page = read_u32(&mut input)?;
        let hash = read_hash(&mut input)?;
        let path = read_path(&mut input)?;
        let doc = match job {
            TEXT => read_text(&path),
            _ => recogniser.read_page(&path, hash, page),
        };
        write_doc(&mut output, &doc)?;
        output.flush()?;
    }
}

fn unreadable(error: OpenError) -> DocText {
    DocText::unreadable(match error {
        OpenError::Locked => Status::Locked,
        OpenError::Broken => Status::Broken,
        OpenError::Unavailable => Status::Unavailable,
    })
}

pub fn read_text(path: &Path) -> DocText {
    let doc = match Document::open(path) {
        Ok(doc) => doc,
        Err(error) => return unreadable(error),
    };
    let mut reader = doc.reader();
    let mut result = DocText { hash: doc.hash, ..DocText::unreadable(Status::Ok) };
    for i in 0..doc.page_count() {
        let text = match catch_unwind(AssertUnwindSafe(|| reader.geometry(i))) {
            Ok(geometry) => {
                if geometry.wants_ocr {
                    result.wants_ocr.push(i as u32);
                }
                geometry.text
            }
            Err(_) => {
                result.failed_pages += 1;
                reader = doc.reader();
                PageText::default()
            }
        };
        result.pages.push(Arc::new(text));
    }
    result.update_status();
    result
}

/// Recognises text and stores it in the cache, from where `Reader::geometry` picks it up.
#[derive(Default)]
struct Recogniser {
    engine: Option<ocr::Engine>,
    /// Pages usually come one after the other from the same file.
    doc: Option<Document>,
}

impl Recogniser {
    /// Returns a document that contains only this page. If its hash is not the requested one,
    /// the file has changed.
    fn read_page(&mut self, path: &Path, hash: u128, page: usize) -> DocText {
        if self.doc.as_ref().is_none_or(|doc| doc.hash != hash) {
            self.doc = match Document::open(path) {
                Ok(doc) => Some(doc),
                Err(error) => return unreadable(error),
            };
        }
        let doc = self.doc.as_ref().unwrap();
        if doc.hash != hash {
            return DocText { hash: doc.hash, ..DocText::unreadable(Status::Ok) };
        }
        let engine = self.engine.get_or_insert_with(ocr::Engine::new);
        let read = || {
            let reader = doc.reader();
            if ocr::load(doc.hash, page).is_none() {
                let scale = ocr::scale_for(doc.page_sizes()[page]);
                let lines = engine.read(&reader.render(page, scale));
                ocr::store(doc.hash, page, &ocr::to_points(lines, scale))?;
            }
            io::Result::Ok(reader.geometry(page).text)
        };
        let text = catch_unwind(AssertUnwindSafe(read)).ok().and_then(Result::ok);
        let mut result = DocText::unreadable(Status::Ok);
        result.hash = doc.hash;
        result.failed_pages = text.is_none() as usize;
        result.pages.push(Arc::new(text.unwrap_or_default()));
        result
    }
}

/// Connection to a helper process; starts a new one after a crash.
pub struct Extractor {
    exe: PathBuf,
    priority: Priority,
    process: Option<Helper>,
}

struct Helper {
    child: Child,
    stdin: ChildStdin,
    replies: mpsc::Receiver<io::Result<DocText>>,
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Extractor {
    pub fn new(exe: PathBuf, priority: Priority) -> Self {
        Self { exe, priority, process: None }
    }

    pub fn text(&mut self, path: &Path) -> DocText {
        self.request(TEXT, path, 0, 0).unwrap_or_else(|_| DocText::unreadable(Status::Broken))
    }

    /// `None` if the helper died or got stuck on this page.
    pub fn ocr(&mut self, path: &Path, hash: u128, page: u32) -> Option<DocText> {
        self.request(OCR, path, hash, page).ok()
    }

    /// Ends the helper process until the next job.
    pub fn rest(&mut self) {
        self.process = None;
    }

    fn request(
        &mut self,
        job: usize,
        path: &Path,
        hash: u128,
        page: u32,
    ) -> io::Result<DocText> {
        let result = self.try_request(job, path, hash, page);
        if result.is_err() {
            self.process = None;
        }
        result
    }

    fn try_request(
        &mut self,
        job: usize,
        path: &Path,
        hash: u128,
        page: u32,
    ) -> io::Result<DocText> {
        let helper = match &mut self.process {
            Some(helper) => helper,
            none => none.insert(spawn(&self.exe, self.priority)?),
        };
        write_u32(&mut helper.stdin, job)?;
        write_u32(&mut helper.stdin, page as usize)?;
        helper.stdin.write_all(&hash.to_le_bytes())?;
        write_path(&mut helper.stdin, path)?;
        helper.replies.recv_timeout(PATIENCE).map_err(|_| io::ErrorKind::TimedOut)?
    }
}

fn spawn(exe: &Path, priority: Priority) -> io::Result<Helper> {
    let mut child = platform::background_command(exe, priority)
        .arg(ARGUMENT)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let (tx, replies) = mpsc::channel();
    // Reading on its own thread allows waiting with a time limit.
    thread::spawn(move || {
        loop {
            let reply = read_doc(&mut stdout);
            let last = reply.is_err();
            if tx.send(reply).is_err() || last {
                break;
            }
        }
    });
    Ok(Helper { child, stdin, replies })
}

fn write_u32(out: &mut impl Write, value: usize) -> io::Result<()> {
    out.write_all(&(value as u32).to_le_bytes())
}

fn read_u32(input: &mut impl Read) -> io::Result<usize> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes) as usize)
}

fn read_hash(input: &mut impl Read) -> io::Result<u128> {
    let mut bytes = [0; 16];
    input.read_exact(&mut bytes)?;
    Ok(u128::from_le_bytes(bytes))
}

fn write_bytes(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    write_u32(out, bytes.len())?;
    out.write_all(bytes)
}

fn read_bytes(input: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; read_u32(input)?];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn write_path(out: &mut impl Write, path: &Path) -> io::Result<()> {
    write_bytes(out, &platform::path_to_bytes(path))?;
    out.flush()
}

fn read_path(input: &mut impl Read) -> io::Result<PathBuf> {
    Ok(platform::path_from_bytes(read_bytes(input)?))
}

fn write_doc(out: &mut impl Write, doc: &DocText) -> io::Result<()> {
    write_u32(out, doc.status as usize)?;
    out.write_all(&doc.hash.to_le_bytes())?;
    write_u32(out, doc.failed_pages)?;
    write_u32(out, doc.wants_ocr.len())?;
    for page in &doc.wants_ocr {
        write_u32(out, *page as usize)?;
    }
    write_u32(out, doc.pages.len())?;
    for page in &doc.pages {
        write_bytes(out, page.display.as_bytes())?;
        write_bytes(out, page.norm.as_bytes())?;
        write_u32(out, page.ocr_from.unwrap_or(u32::MAX as usize))?;
    }
    Ok(())
}

fn read_doc(input: &mut impl Read) -> io::Result<DocText> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let status = read_u32(input)?;
    let status = [
        Status::Ok,
        Status::NoText,
        Status::Locked,
        Status::Broken,
        Status::Unavailable,
    ]
    .into_iter()
    .find(|s| *s as usize == status)
    .ok_or_else(invalid)?;
    let hash = read_hash(input)?;
    let failed_pages = read_u32(input)?;
    let count = read_u32(input)?;
    let wants_ocr =
        (0..count).map(|_| Ok(read_u32(input)? as u32)).collect::<io::Result<_>>()?;
    let count = read_u32(input)?;
    let pages = (0..count)
        .map(|_| {
            let mut text = || String::from_utf8(read_bytes(input)?).map_err(|_| invalid());
            let (display, norm) = (text()?, text()?);
            let ocr_from = Some(read_u32(input)?).filter(|v| *v != u32::MAX as usize);
            Ok(Arc::new(PageText { display, norm, ocr_from }))
        })
        .collect::<io::Result<_>>()?;
    Ok(DocText { status, hash, pages, failed_pages, wants_ocr })
}
