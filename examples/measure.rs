//! Measures indexing, search and drawing without the interface:
//! `cargo run --release --example measure -- <folder> [queries…]`

use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
    time::Instant,
};

use pdf_search::{
    extract,
    index::{self, DocText, Status},
    pdf::Document,
    text,
    watch::{Message, Service},
};

fn main() {
    extract::run_if_worker();
    let mut args = std::env::args().skip(1);
    let folder = args.next().expect("name a folder");
    let queries: Vec<String> = args.collect();
    let start = Instant::now();
    let (_service, rx) = Service::start(folder.into(), std::env::current_exe().unwrap());
    let mut files: Vec<(u32, PathBuf)> = Vec::new();
    let mut texts: HashMap<u32, Arc<DocText>> = HashMap::new();
    let mut read = false;
    let mut last_ocr = 0;
    while let Ok(message) = rx.recv_blocking() {
        match message {
            Message::Files(f) => {
                println!("{} PDFs found after {:?}", f.len(), start.elapsed());
                files = f;
            }
            Message::Doc(id, doc) => {
                texts.insert(id, doc);
            }
            Message::Progress(p) => {
                if !read && texts.len() == files.len() {
                    read = true;
                    println!("text read after {:?}, {} pages to recognise", start.elapsed(), p.ocr.1);
                }
                if p.ocr.0 >= last_ocr + 25 {
                    last_ocr = p.ocr.0;
                    eprintln!("OCR {} of {} after {:?}", p.ocr.0, p.ocr.1, start.elapsed());
                }
                if read && p.ocr.0 == p.ocr.1 {
                    break;
                }
            }
            Message::Folder(_) => {}
        }
    }
    println!("finished after {:?}", start.elapsed());
    let docs: Vec<_> = files.iter().map(|(id, _)| (*id, texts[id].clone())).collect();
    let path = |id: u32| &files.iter().find(|f| f.0 == id).unwrap().1;
    let pages = || docs.iter().flat_map(|(_, d)| &d.pages);
    let bytes: usize = pages().map(|p| p.norm.capacity() + p.display.capacity()).sum();
    let ocr = pages().filter(|p| p.ocr_from.is_some()).count();
    println!("{} pages ({ocr} with recognised text), {} MB of text", pages().count(), bytes >> 20);
    for (id, doc) in &docs {
        if doc.status != Status::Ok || doc.failed_pages > 0 {
            println!("  {:?}, damaged pages: {}: {}", doc.status, doc.failed_pages, path(*id).display());
        }
    }
    for q in queries {
        let start = Instant::now();
        let r = index::search(&docs, text::normalize_query(&q), &AtomicBool::new(false)).unwrap();
        println!("{q:?}: {} hits in {} documents, {:?}", r.hits.len(), r.groups.len(), start.elapsed());
        // The viewer must find every place the index knows.
        for (id, range) in r.groups.iter().take(20) {
            let doc = Document::open(path(*id)).unwrap();
            let reader = doc.reader();
            for page in r.hits[range.clone()].chunk_by(|a, b| a.page == b.page) {
                let shown: Vec<_> = reader
                    .geometry(page[0].page as usize)
                    .highlights(&r.query)
                    .into_iter()
                    .map(|h| h.0 as u32)
                    .collect();
                assert_eq!(shown, page.iter().map(|h| h.start).collect::<Vec<_>>());
            }
        }
    }
    let mut times: Vec<_> = files
        .iter()
        .filter_map(|(_, f)| {
            let start = Instant::now();
            let doc = Document::open(f).ok()?;
            doc.page_sizes();
            let opened = start.elapsed();
            catch_unwind(AssertUnwindSafe(|| doc.reader().render(0, 2.0))).ok()?;
            Some((start.elapsed(), opened, f))
        })
        .collect();
    times.sort();
    println!("open + first page (2x): median {:?}, slowest:", times[times.len() / 2].0);
    for (total, opened, f) in times.iter().rev().take(5) {
        println!("  {total:?} (open {opened:?}) {}", f.display());
    }
}
