//! Normalisation and matching. Index and viewer use exactly the same code, so a hit in the
//! list always corresponds to the same place on the page.

use std::ops::Range;

use memchr::memmem;
use unicode_normalization::{
    UnicodeNormalization,
    char::{compose, is_combining_mark},
};

/// Text of a page in two versions with the same number of characters:
/// `display` for showing, `norm` (lowercase, unified) for searching.
#[derive(Default, Debug, Clone)]
pub struct PageText {
    pub display: String,
    pub norm: String,
    /// From this byte position in `norm` on, the text was recognised from an image.
    pub ocr_from: Option<usize>,
}

impl PageText {
    pub fn is_ocr(&self, start: usize) -> bool {
        self.ocr_from.is_some_and(|from| start >= from)
    }

    /// Whether the normalised query really is at this byte position.
    pub fn contains(&self, start: usize, query: &str) -> bool {
        self.norm.get(start..start + query.len()) == Some(query)
    }
}

/// Characters under construction; `src` refers to (line, position in the line).
struct Builder {
    display: Vec<char>,
    norm: Vec<char>,
    src: Vec<Option<(u32, u32)>>,
}

fn lower(c: char) -> char {
    // Strictly 1:1, so that display and norm keep the same length.
    c.to_lowercase().next().unwrap_or(c)
}

/// Unifies typographic variants nobody types that way.
fn fold_punctuation(c: char) -> char {
    match c {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{2032}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{00AB}' | '\u{00BB}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        _ => c,
    }
}

fn is_ignorable(c: char) -> bool {
    matches!(c, '\u{00AD}' | '\u{200B}'..='\u{200F}' | '\u{2060}' | '\u{FEFF}' | '\0')
}

impl Builder {
    fn push(&mut self, c: char, src: Option<(u32, u32)>) {
        if is_ignorable(c) {
            return;
        }
        if c.is_whitespace() || c.is_control() {
            if self.norm.last().is_some_and(|l| *l != ' ') {
                self.push_raw(' ', ' ', src);
            }
            return;
        }
        if c.is_ascii() {
            self.push_letter(c, c.to_ascii_lowercase(), src);
            return;
        }
        if is_combining_mark(c) && self.combine(c) {
            return;
        }
        let mut folded = [c].into_iter().nfkc();
        let (first, second) = (folded.next().unwrap_or(c), folded.next());
        match second {
            // NFKC splits lone accents (´, ¨) into space + accent; keep them as they are.
            _ if first == ' ' => self.push_letter(c, c, src),
            None => {
                let shown = if c as u32 > 0xFFFF { first } else { c };
                self.push_letter(shown, lower(fold_punctuation(first)), src);
            }
            Some(second) => {
                for d in [first, second].into_iter().chain(folded) {
                    self.push_letter(d, lower(d), src);
                }
            }
        }
    }

    fn push_letter(&mut self, display: char, norm: char, src: Option<(u32, u32)>) {
        // LaTeX (OT1) draws "ä" as "¨" followed by "a".
        if self.display.last() == Some(&'\u{00A8}')
            && let Some(d) = compose(display, '\u{0308}')
        {
            self.display.pop();
            self.norm.pop();
            self.src.pop();
            self.push_raw(d, lower(d), src);
            return;
        }
        self.push_raw(display, norm, src);
    }

    fn push_raw(&mut self, display: char, norm: char, src: Option<(u32, u32)>) {
        self.display.push(display);
        self.norm.push(norm);
        self.src.push(src);
    }

    /// "u" + U+0308 becomes "ü".
    fn combine(&mut self, mark: char) -> bool {
        let (Some(d), Some(n)) = (self.display.last_mut(), self.norm.last_mut()) else {
            return false;
        };
        let (Some(cd), Some(cn)) = (compose(*d, mark), compose(*n, mark)) else {
            return false;
        };
        (*d, *n) = (cd, cn);
        true
    }
}

/// Should "Prüfungs-⏎stoff" become "Prüfungsstoff"? Not for "Java-⏎Programm" (the hyphen
/// belongs to the word) and not for "Ein-⏎und Ausgabe".
fn joins_hyphenated(line: &[char], next: &[char]) -> Option<usize> {
    let end = line.iter().rposition(|c| !c.is_whitespace())?;
    if !matches!(line[end], '-' | '\u{00AD}' | '\u{2010}') {
        return None;
    }
    let before = end.checked_sub(1).map(|i| line[i])?;
    let word: String = next
        .iter()
        .skip_while(|c| c.is_whitespace())
        .take_while(|c| c.is_alphabetic())
        .collect();
    let joins = (before.is_alphabetic() || is_combining_mark(before))
        && word.chars().next().is_some_and(char::is_lowercase)
        && !matches!(word.as_str(), "und" | "oder" | "bzw" | "sowie" | "and" | "or");
    joins.then_some(end)
}

/// Builds the page text from lines. The second value names the source of every character.
pub fn build_page(lines: &[Vec<char>]) -> (PageText, Vec<Option<(u32, u32)>>) {
    let total = lines.iter().map(|l| l.len() + 1).sum();
    let mut b = Builder {
        display: Vec::with_capacity(total),
        norm: Vec::with_capacity(total),
        src: Vec::with_capacity(total),
    };
    let mut joined = false;
    for (l, line) in lines.iter().enumerate() {
        let cut = lines.get(l + 1).and_then(|next| joins_hyphenated(line, next));
        let mut chars = line[..cut.unwrap_or(line.len())].iter().enumerate().peekable();
        if joined {
            while chars.next_if(|(_, c)| c.is_whitespace()).is_some() {}
        }
        for (i, c) in chars {
            b.push(*c, Some((l as u32, i as u32)));
        }
        joined = cut.is_some();
        // If the hyphen belongs to the word ("Java-⏎Programm"), no space is added.
        let keeps_hyphen = line.len() > 1
            && line[line.len() - 1] == '-'
            && line[line.len() - 2].is_alphabetic()
            && lines
                .get(l + 1)
                .and_then(|n| n.first())
                .is_some_and(|c| c.is_uppercase());
        if !joined && !keeps_hyphen {
            b.push(' ', None);
        }
    }
    let text = PageText {
        display: b.display.into_iter().collect(),
        norm: b.norm.into_iter().collect(),
        ocr_from: None,
    };
    (text, b.src)
}

/// Brings a query into the same form as the index.
pub fn normalize_query(query: &str) -> String {
    let line: Vec<char> = query.trim().chars().collect();
    build_page(&[line]).0.norm.trim().to_string()
}

/// Non-overlapping matches as byte positions in `norm`.
pub fn find<'a>(norm: &'a str, finder: &'a memmem::Finder<'_>) -> impl Iterator<Item = usize> + 'a {
    finder.find_iter(norm.as_bytes())
}

/// Byte range in `norm` -> character range (valid for `display` too).
pub fn char_range(norm: &str, start: usize, len: usize) -> Range<usize> {
    let first = norm[..start].chars().count();
    first..first + norm[start..start + len].chars().count()
}

/// Excerpt around a hit; the range marks the hit (bytes in the excerpt).
pub fn snippet(page: &PageText, start: usize, len: usize) -> (String, Range<usize>) {
    const BEFORE: usize = 32;
    const AFTER: usize = 110;
    let hit = char_range(&page.norm, start, len);
    let mut from = hit.start.saturating_sub(BEFORE);
    let chars: Vec<char> = page.display.chars().skip(from).take(BEFORE + hit.len() + AFTER).collect();
    let mut chars = &chars[..];
    if from > 0
        && let Some(space) = chars[..hit.start - from].iter().position(|c| *c == ' ')
    {
        chars = &chars[space + 1..];
        from += space + 1;
    }
    let mut out = String::new();
    if from > 0 {
        out.push('…');
    }
    let mut range = 0..0;
    for (i, c) in chars.iter().enumerate() {
        if from + i == hit.start {
            range.start = out.len();
        }
        out.push(*c);
        if from + i + 1 == hit.end {
            range.end = out.len();
        }
    }
    (out, range)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(text: &str) -> PageText {
        let lines: Vec<Vec<char>> = text.split('\n').map(|l| l.chars().collect()).collect();
        let (page, src) = build_page(&lines);
        assert_eq!(page.display.chars().count(), page.norm.chars().count());
        assert_eq!(page.norm.chars().count(), src.len());
        page
    }

    fn hits(text: &str, query: &str) -> Vec<String> {
        let page = page(text);
        let q = normalize_query(query);
        let finder = memmem::Finder::new(&q);
        find(&page.norm, &finder)
            .map(|s| {
                let (snip, r) = snippet(&page, s, q.len());
                snip[r].to_string()
            })
            .collect()
    }

    #[test]
    fn case_insensitive_including_umlauts() {
        assert_eq!(hits("Hashing HASHING hashing", "hAsHiNg").len(), 3);
        assert_eq!(hits("PRÜFUNG und Prüfung", "prüfung"), ["PRÜFUNG", "Prüfung"]);
        assert_eq!(hits("Straße", "STRAßE"), ["Straße"]);
    }

    #[test]
    fn composed_and_decomposed_umlauts_match_each_other() {
        let (nfc, nfd) = ("Prüfungsstoff", "Pru\u{0308}fungsstoff");
        for text in [nfc, nfd, "Pr\u{00A8}ufungsstoff"] {
            for query in [nfc, nfd] {
                assert_eq!(hits(text, query), [nfc], "{text:?} / {query:?}");
            }
        }
        assert!(hits("Prufung", "Prüfung").is_empty());
    }

    #[test]
    fn whitespace_and_line_breaks_collapse() {
        assert_eq!(hits("offene\nAdressierung", "offene adressierung").len(), 1);
        assert_eq!(hits("offene \n\n  Adressierung", "offene   Adressierung").len(), 1);
        assert_eq!(hits("offene\u{00A0}Adressierung", "offene\tAdressierung").len(), 1);
    }

    #[test]
    fn hyphenation_at_line_end() {
        assert_eq!(hits("Prüfungs-\nstoff", "Prüfungsstoff").len(), 1);
        assert_eq!(hits("Prüfungs\u{00AD}\nstoff", "Prüfungsstoff").len(), 1);
        assert_eq!(hits("Java-\nProgramm", "java-programm").len(), 1);
        assert_eq!(hits("Ein-\nund Ausgabe", "ein- und ausgabe").len(), 1);
        assert_eq!(hits("- a\n- b", "- a - b").len(), 1);
    }

    #[test]
    fn several_hits_per_page_do_not_overlap() {
        assert_eq!(hits("Baum Baum\nBaum", "baum").len(), 3);
        assert_eq!(hits("aaaa", "aa").len(), 2);
    }

    #[test]
    fn typography_is_folded() {
        assert_eq!(hits("e\u{FB03}zient", "effizient").len(), 1);
        assert_eq!(hits("Laufzeit \u{1D442}(\u{1D45B})", "O(n)"), ["O(n)"]);
        assert_eq!(hits("Divide–and–Conquer „Zitat“", "divide-and-conquer \"zitat\"").len(), 1);
        assert_eq!(hits("O(n²)", "o(n2)"), ["O(n²)"]);
    }

    #[test]
    fn empty_query_and_long_context() {
        assert_eq!(normalize_query("  \t "), "");
        let text = format!("{} Ziel {}", "wörter ".repeat(50), "danach ".repeat(50));
        let p = page(&text);
        let start = p.norm.find("ziel").unwrap();
        let (snip, r) = snippet(&p, start, 4);
        assert_eq!(&snip[r.clone()], "Ziel");
        assert!(snip.starts_with("…wörter") && r.start < 60);
    }
}
