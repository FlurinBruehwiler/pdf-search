//! Indexes real folders with the helper processes of the finished app.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Once, atomic::AtomicBool},
    time::{Duration, Instant},
};

use async_channel::Receiver;
use pdf_search::{
    index::{self, DocText, Status},
    text,
    watch::{Message, Progress, Service},
};

fn pdf(content: &str) -> Vec<u8> {
    // Without an xref table; that gets repaired when opening.
    format!(
        "%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n\
         2 0 obj<</Type/Pages/Kids[3 0 R 3 0 R]/Count 2>>endobj\n\
         3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 300 200]/Contents 4 0 R\
         /Resources<</Font<</F 5 0 R>>>>>>endobj\n\
         4 0 obj<</Length {}>>stream\n{content}\nendstream endobj\n\
         5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/WinAnsiEncoding>>endobj\n\
         trailer<</Root 1 0 R>>\n",
        content.len()
    )
    .into_bytes()
}

fn words(words: &str) -> Vec<u8> {
    pdf(&format!("BT /F 12 Tf 20 100 Td ({words}) Tj ET"))
}

/// A folder of its own per test and everything the service has reported about it.
struct Fixture {
    root: PathBuf,
    service: Option<Service>,
    messages: Receiver<Message>,
    files: Vec<(u32, PathBuf)>,
    docs: HashMap<u32, Arc<DocText>>,
    updates: HashMap<u32, usize>,
    progress: Progress,
    reachable: bool,
}

impl Fixture {
    fn new(name: &str, prepare: impl FnOnce(&Path)) -> Self {
        static STATE: Once = Once::new();
        // SAFETY: before the first service starts; the tests themselves never read variables.
        STATE.call_once(|| unsafe {
            let state = std::env::temp_dir().join(format!("pdf-search-it-{}", std::process::id()));
            std::env::set_var("PDF_SEARCH_STATE", state);
        });
        let root =
            std::env::temp_dir().join(format!("pdf-search-it-{}-{name}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        prepare(&root);
        let exe = PathBuf::from(env!("CARGO_BIN_EXE_pdf-search"));
        let (service, messages) = Service::start(root.clone(), exe);
        Self {
            root,
            service: Some(service),
            messages,
            files: Vec::new(),
            docs: HashMap::new(),
            updates: HashMap::new(),
            progress: Progress::default(),
            reachable: true,
        }
    }

    /// Processes messages until the condition holds.
    #[track_caller]
    fn until(&mut self, what: &str, condition: impl Fn(&Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(60);
        while !condition(self) {
            match self.messages.try_recv() {
                Ok(Message::Files(files)) => {
                    self.docs.retain(|id, _| files.iter().any(|f| f.0 == *id));
                    self.files = files;
                }
                Ok(Message::Doc(id, doc)) => {
                    *self.updates.entry(id).or_default() += 1;
                    self.docs.insert(id, doc);
                }
                Ok(Message::Progress(progress)) => self.progress = progress,
                Ok(Message::Folder(reachable)) => self.reachable = reachable,
                Err(_) if Instant::now() > end => {
                    let state: Vec<_> = self.docs.iter().map(|(i, d)| (i, d.status)).collect();
                    panic!("waited in vain for: {what}; {:?} {state:?}", self.files)
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    fn id(&self, name: &str) -> Option<u32> {
        self.files.iter().find(|(_, p)| p.ends_with(name)).map(|f| f.0)
    }

    fn doc(&self, name: &str) -> Option<&DocText> {
        self.docs.get(&self.id(name)?).map(|d| &**d)
    }

    /// Files containing the text, in the order of the list.
    fn found(&self, query: &str) -> Vec<String> {
        let docs: Vec<_> =
            self.files.iter().filter_map(|(id, _)| Some((*id, self.docs.get(id)?.clone()))).collect();
        let query = text::normalize_query(query);
        let results = index::search(&docs, query, &AtomicBool::new(false)).unwrap();
        let name = |id: u32| &self.files.iter().find(|f| f.0 == id).unwrap().1;
        results
            .groups
            .iter()
            .map(|(id, _)| {
                name(*id).strip_prefix(&self.root).unwrap().to_string_lossy().replace('\\', "/")
            })
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.service = None;
        std::thread::sleep(Duration::from_millis(100));
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn indexes_a_folder_with_good_and_bad_files() {
    // Umlauts in the path (decomposed ones too) and more than 260 characters in total.
    let deep = Path::new("Übungen u\u{308}ben").join("x".repeat(120)).join("y".repeat(120));
    let mut f = Fixture::new("mixed", |root| {
        let deep = root.join(&deep);
        fs::create_dir_all(&deep).unwrap();
        let text = "BT /F 12 Tf 20 100 Td (Pr\\374fungs-) Tj 0 -14 Td (stoff Hashing) Tj ET";
        fs::write(deep.join("Lösung.PDF"), pdf(text)).unwrap();
        fs::write(root.join("a empty.pdf"), pdf("0 0 50 50 re f")).unwrap();
        fs::write(root.join("b broken.pdf"), b"%PDF-1.7\nrubbish").unwrap();
        fs::write(root.join("note.txt"), "Hashing").unwrap();
    });
    f.until("all files", |f| f.docs.len() == 3);
    assert_eq!(f.files.len(), 3);
    assert_eq!(f.doc("Lösung.PDF").unwrap().status, Status::Ok);
    assert_eq!(f.doc("a empty.pdf").unwrap().status, Status::NoText);
    assert_eq!(f.doc("b broken.pdf").unwrap().status, Status::Broken);
    for query in ["PRÜFUNGSSTOFF", "pru\u{308}fungsstoff hashing"] {
        assert_eq!(f.found(query).len(), 1);
    }
}

#[test]
fn follows_added_changed_renamed_and_deleted_files() {
    let mut f = Fixture::new("changes", |root| {
        fs::create_dir(root.join("SW1")).unwrap();
        fs::write(root.join("SW1/a.pdf"), words("Stapel")).unwrap();
        fs::write(root.join("SW1/b.pdf"), words("Baum")).unwrap();
        fs::write(root.join("c.pdf"), words("Graph")).unwrap();
    });
    f.until("start", |f| f.docs.len() == 3);
    let (a, b, c) = (f.id("a.pdf").unwrap(), f.id("b.pdf").unwrap(), f.id("c.pdf").unwrap());

    fs::write(f.root.join("d.pdf"), words("Hashing")).unwrap();
    f.until("added file", |f| f.found("hashing") == ["d.pdf"]);

    fs::write(f.root.join("c.pdf"), words("Heap statt vorher")).unwrap();
    f.until("changed file", |f| f.found("heap") == ["c.pdf"]);
    assert_eq!(f.id("c.pdf"), Some(c));
    assert!(f.found("graph").is_empty());

    // A whole folder is renamed, a file is moved: the ids stay.
    fs::rename(f.root.join("SW1"), f.root.join("SW2 neu")).unwrap();
    f.until("renamed folder", |f| f.found("baum") == ["SW2 neu/b.pdf"]);
    fs::rename(f.root.join("SW2 neu/a.pdf"), f.root.join("z.pdf")).unwrap();
    f.until("moved file", |f| f.found("stapel") == ["z.pdf"]);
    assert_eq!((f.id("z.pdf"), f.id("b.pdf")), (Some(a), Some(b)));

    fs::remove_file(f.root.join("d.pdf")).unwrap();
    f.until("deleted file", |f| f.id("d.pdf").is_none());
    assert_eq!(f.files.len(), 3);
    // Only what changed has been read again.
    assert_eq!((f.updates[&a], f.updates[&b], f.updates[&c]), (1, 1, 2));
}

/// Only Windows lets a program keep everyone else out of a file.
#[cfg(windows)]
#[test]
fn copes_with_locked_files() {
    use std::{io::Write, os::windows::fs::OpenOptionsExt};
    let mut f = Fixture::new("locked", |root| {
        fs::write(root.join("old.pdf"), words("vorher")).unwrap();
    });
    f.until("start", |f| f.docs.len() == 1);

    // Written in two steps by a program that lets nobody else in meanwhile.
    let content = words("endlich fertig");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .share_mode(0)
        .open(f.root.join("new.pdf"))
        .unwrap();
    file.write_all(&content[..200]).unwrap();
    f.until("locked file", |f| f.doc("new.pdf").is_some_and(|d| d.status == Status::Unavailable));
    file.write_all(&content[200..]).unwrap();
    drop(file);
    f.until("unlocked file", |f| f.found("endlich fertig") == ["new.pdf"]);

    // Files are not kept open: they can be overwritten and deleted at any time.
    let old = f.root.join("old.pdf");
    let exclusive = fs::OpenOptions::new().write(true).share_mode(0).open(&old);
    assert!(exclusive.is_ok());
}

#[test]
fn copes_with_half_written_files() {
    let mut f = Fixture::new("half", |root| {
        fs::write(root.join("old.pdf"), words("vorher")).unwrap();
    });
    f.until("start", |f| f.docs.len() == 1);

    // While a known file is being replaced, its previous text stays.
    let old = f.root.join("old.pdf");
    fs::write(&old, &words("nachher")[..60]).unwrap();
    let pause = Instant::now() + Duration::from_millis(900);
    f.until("a moment", |_| Instant::now() > pause);
    assert_eq!(f.found("vorher"), ["old.pdf"]);
    fs::write(&old, words("nachher")).unwrap();
    f.until("replaced file", |f| f.found("nachher") == ["old.pdf"]);
}

#[test]
fn burst_of_files_and_vanishing_folder() {
    let mut f = Fixture::new("burst", |root| {
        fs::write(root.join("first.pdf"), words("Anfang")).unwrap();
    });
    f.until("start", |f| f.docs.len() == 1);
    for i in 0..400 {
        let folder = f.root.join(format!("Woche {}", i % 10));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(format!("Blatt {i}.pdf")), words(&format!("Nummer{i}x"))).unwrap();
    }
    f.until("all of the burst", |f| f.docs.len() == 401 && f.found("nummer").len() == 400);
    assert_eq!(f.found("nummer399x"), ["Woche 9/Blatt 399.pdf"]);

    // The folder disappears and comes back, meanwhile with a different content.
    let away = f.root.with_extension("away");
    fs::rename(&f.root, &away).unwrap();
    f.until("missing folder", |f| !f.reachable);
    assert_eq!(f.docs.len(), 401, "the text stays searchable");
    fs::write(away.join("first.pdf"), words("Rückkehr".replace('ü', "\\374").as_str())).unwrap();
    fs::rename(&away, &f.root).unwrap();
    f.until("folder back", |f| f.reachable && f.found("rückkehr") == ["first.pdf"]);
    fs::write(f.root.join("last.pdf"), words("danach")).unwrap();
    f.until("watching again", |f| f.found("danach") == ["last.pdf"]);
}
