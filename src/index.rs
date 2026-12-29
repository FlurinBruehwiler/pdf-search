//! Text of all documents and searching it. [`crate::watch`] keeps it up to date.

use std::{
    cmp::Ordering as Cmp,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use memchr::memmem;

use crate::text::{self, PageText};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    /// Readable, but without text, e.g. only photos.
    NoText,
    Locked,
    Broken,
    /// Missing, or in use by another program.
    Unavailable,
}

#[derive(Clone)]
pub struct DocText {
    pub status: Status,
    /// Hash of the file content.
    pub hash: u128,
    pub pages: Vec<Arc<PageText>>,
    /// Number of pages that could not be read.
    pub failed_pages: usize,
    /// Pages whose text still has to be recognised.
    pub wants_ocr: Vec<u32>,
}

impl DocText {
    pub fn unreadable(status: Status) -> Self {
        Self { status, hash: 0, pages: Vec::new(), failed_pages: 0, wants_ocr: Vec::new() }
    }

    pub fn is_readable(&self) -> bool {
        matches!(self.status, Status::Ok | Status::NoText)
    }

    pub fn update_status(&mut self) {
        self.status = if self.failed_pages == self.pages.len() {
            Status::Broken
        } else if self.pages.iter().all(|p| p.norm.trim().is_empty()) {
            Status::NoText
        } else {
            Status::Ok
        };
    }
}

/// Sorts numbers by value: "SW2" before "SW10".
#[derive(PartialEq, Eq)]
pub struct SortKey(pub String);

impl PartialOrd for SortKey {
    fn partial_cmp(&self, other: &Self) -> Option<Cmp> {
        Some(self.cmp(other))
    }
}

impl Ord for SortKey {
    fn cmp(&self, other: &Self) -> Cmp {
        let (mut a, mut b) = (self.0.as_str(), other.0.as_str());
        loop {
            let (Some(x), Some(y)) = (a.chars().next(), b.chars().next()) else {
                return a.len().cmp(&b.len()).then_with(|| self.0.cmp(&other.0));
            };
            if x.is_ascii_digit() && y.is_ascii_digit() {
                let (na, ra) = split_number(a);
                let (nb, rb) = split_number(b);
                match na.len().cmp(&nb.len()).then_with(|| na.cmp(nb)) {
                    Cmp::Equal => (a, b) = (ra, rb),
                    other => return other,
                }
            } else if x == y {
                (a, b) = (&a[x.len_utf8()..], &b[y.len_utf8()..]);
            } else {
                // Folder boundaries first, so that a folder stays together.
                let rank = |c: char| if c == '\\' || c == '/' { '\0' } else { c };
                return rank(x).cmp(&rank(y));
            }
        }
    }
}

fn split_number(s: &str) -> (&str, &str) {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    (s[..end].trim_start_matches('0'), &s[end..])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Hit {
    pub doc: u32,
    pub page: u32,
    /// Byte position in the normalised page text.
    pub start: u32,
}

/// Hits in the order of the documents, grouped by document.
#[derive(Default)]
pub struct Results {
    /// Normalised query these hits belong to.
    pub query: String,
    pub hits: Vec<Hit>,
    /// (document, range in `hits`)
    pub groups: Vec<(u32, Range<usize>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Group(usize),
    Hit(usize),
}

impl Results {
    /// The list shows a header per group, followed by its hits.
    pub fn row_count(&self) -> usize {
        self.groups.len() + self.hits.len()
    }

    pub fn row(&self, ix: usize) -> Row {
        // The header of group k is in row k + (hits before k).
        let k = partition(self.groups.len(), |k| k + self.groups[k].1.start <= ix) - 1;
        let head = k + self.groups[k].1.start;
        if ix == head { Row::Group(k) } else { Row::Hit(ix - k - 1) }
    }

    pub fn row_of_hit(&self, hit: usize) -> usize {
        self.groups.partition_point(|(_, r)| r.start <= hit) + hit
    }

    /// Finds a hit of earlier results for the same query again, after documents have changed:
    /// the same place or the hit with the same number on its page.
    pub fn follow(&self, earlier: &Results, hit: Hit) -> Option<usize> {
        let number = |r: &Results| {
            let first = r.hits.iter().position(|h| (h.doc, h.page) == (hit.doc, hit.page))?;
            let count =
                r.hits[first..].iter().take_while(|h| (h.doc, h.page) == (hit.doc, hit.page));
            Some((first, count.count()))
        };
        let by_number = || {
            let old = earlier.position(hit)? - number(earlier)?.0;
            let (first, count) = number(self)?;
            (old < count).then_some(first + old)
        };
        self.position(hit).or_else(by_number).or_else(|| self.nearest(hit))
    }

    /// Drops the hits of documents that no longer exist.
    pub fn retain(&mut self, keep: impl Fn(u32) -> bool) {
        if self.groups.iter().all(|(id, _)| keep(*id)) {
            return;
        }
        let old = std::mem::take(&mut self.hits);
        self.groups.retain_mut(|(id, range)| {
            let first = self.hits.len();
            if keep(*id) {
                self.hits.extend_from_slice(&old[range.clone()]);
                *range = first..self.hits.len();
            }
            keep(*id)
        });
    }

    pub fn position(&self, hit: Hit) -> Option<usize> {
        self.nearest(hit).filter(|p| self.hits[*p] == hit)
    }

    /// The hit itself or, if its document has changed, the closest one in it.
    pub fn nearest(&self, hit: Hit) -> Option<usize> {
        let (_, range) = self.groups.iter().find(|(doc, _)| *doc == hit.doc)?;
        let hits = &self.hits[range.clone()];
        let after = hits.partition_point(|h| *h < hit);
        let distance = |i: usize| {
            (hits[i].page.abs_diff(hit.page), hits[i].start.abs_diff(hit.start))
        };
        (after.saturating_sub(1)..(after + 1).min(hits.len()))
            .min_by_key(|i| distance(*i))
            .map(|i| range.start + i)
    }
}

fn partition(len: usize, pred: impl Fn(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (0, len);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if pred(mid) { lo = mid + 1 } else { hi = mid }
    }
    lo
}

/// `query` must be normalised already. `None` if the search is outdated.
pub fn search(
    docs: &[(u32, Arc<DocText>)],
    query: String,
    stop: &AtomicBool,
) -> Option<Results> {
    let mut results = Results { query, ..Default::default() };
    if results.query.is_empty() {
        return Some(results);
    }
    let finder = memmem::Finder::new(&results.query);
    for (id, doc) in docs {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let first = results.hits.len();
        for (page, text) in doc.pages.iter().enumerate() {
            results.hits.extend(text::find(&text.norm, &finder).map(|start| Hit {
                doc: *id,
                page: page as u32,
                start: start as u32,
            }));
        }
        if results.hits.len() > first {
            results.groups.push((*id, first..results.hits.len()));
        }
    }
    Some(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(id: u32, pages: &[&str]) -> (u32, Arc<DocText>) {
        let page = |p: &&str| Arc::new(text::build_page(&[p.chars().collect()]).0);
        let mut doc = DocText::unreadable(Status::Ok);
        doc.pages = pages.iter().map(page).collect();
        (id, Arc::new(doc))
    }

    fn found(docs: &[(u32, Arc<DocText>)], query: &str) -> Results {
        search(docs, query.into(), &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn groups_rows_and_positions() {
        // Ids say nothing about the order.
        let docs = [doc(7, &["Baum", "x Baum baum"]), doc(1, &["nichts"]), doc(3, &["BAUM"])];
        let r = found(&docs, "baum");
        assert_eq!(r.groups, [(7, 0..3), (3, 3..4)]);
        let pages: Vec<_> = r.hits.iter().map(|h| (h.doc, h.page, h.start)).collect();
        assert_eq!(pages, [(7, 0, 0), (7, 1, 2), (7, 1, 7), (3, 0, 0)]);
        let rows: Vec<_> = (0..r.row_count()).map(|i| r.row(i)).collect();
        use Row::*;
        assert_eq!(rows, [Group(0), Hit(0), Hit(1), Hit(2), Group(1), Hit(3)]);
        for hit in 0..r.hits.len() {
            assert_eq!(r.row(r.row_of_hit(hit)), Hit(hit));
            assert_eq!(r.position(r.hits[hit]), Some(hit));
        }
    }

    #[test]
    fn selected_hit_survives_changes_to_its_document() {
        let hit = found(&[doc(7, &["Baum", "x Baum baum"])], "baum").hits[2];
        let after = found(&[doc(2, &["Baum"]), doc(7, &["Baum", "ne x Baum baum"])], "baum");
        assert_eq!(after.position(hit), None);
        assert_eq!(after.hits[after.nearest(hit).unwrap()], Hit { doc: 7, page: 1, start: 5 });
        // The second hit on the page stays the second one, even if the first is closer.
        let before = found(&[doc(7, &["Baum", "x Baum baum"])], "baum");
        let moved = found(&[doc(7, &["Baum", "vor Baum und noch ein Baum"])], "baum");
        assert_eq!(moved.hits[moved.follow(&before, hit).unwrap()].start, 22);
        assert_eq!(found(&[doc(2, &["Baum"])], "baum").nearest(hit), None);
        assert_eq!(found(&[doc(7, &["Baum"])], "baum").nearest(hit), Some(0));
    }

    #[test]
    fn hits_of_deleted_documents_disappear() {
        let mut r = found(&[doc(7, &["a a"]), doc(1, &["a"]), doc(3, &["a a"])], "a");
        r.retain(|id| id != 1);
        assert_eq!(r.groups, [(7, 0..2), (3, 2..4)]);
        assert_eq!(r.hits.iter().map(|h| h.doc).collect::<Vec<_>>(), [7, 7, 3, 3]);
    }

    #[test]
    fn cancelled_search_yields_nothing() {
        assert!(search(&[doc(0, &["a"])], "a".into(), &AtomicBool::new(true)).is_none());
    }

    #[test]
    fn numbers_sort_by_value() {
        let mut v = ["sw10", "sw2", "sw02b", "a b\\x", "a\\y", "a"].map(|s| SortKey(s.into()));
        v.sort();
        assert_eq!(v.map(|k| k.0), ["a", "a\\y", "a b\\x", "sw2", "sw02b", "sw10"]);
    }
}
