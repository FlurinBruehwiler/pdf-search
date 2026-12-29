//! Selecting text on a page. Positions count characters of the page; position `n` lies in front
//! of character `n`.

use std::ops::Range;

use crate::pdf::{PageGeometry, Rect};

/// Being beside a line matters less than being above or below it.
const VERTICAL_WEIGHT: f32 = 10.;

fn distance(value: f32, from: f32, to: f32) -> f32 {
    (from - value).max(value - to).max(0.)
}

impl PageGeometry {
    pub fn len(&self) -> usize {
        self.chars.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    fn row(&self, index: usize) -> Option<u32> {
        self.boxes.get(index).copied().flatten().map(|(line, _)| self.rows[line as usize])
    }

    fn nearest(&self, x: f32, y: f32) -> Option<(usize, Rect)> {
        let boxes = self.boxes.iter().enumerate().filter_map(|(i, b)| Some((i, (*b)?.1)));
        boxes.min_by(|(_, a), (_, b)| {
            let d = |r: &Rect| {
                distance(x, r.x0, r.x1) + VERTICAL_WEIGHT * distance(y, r.y0, r.y1)
            };
            d(a).total_cmp(&d(b))
        })
    }

    /// The character under the pointer.
    pub fn char_at(&self, x: f32, y: f32) -> Option<usize> {
        self.nearest(x, y)
            .filter(|(_, r)| distance(x, r.x0, r.x1) < 2. && distance(y, r.y0, r.y1) < 2.)
            .map(|(i, _)| i)
    }

    /// The position between two characters closest to the pointer.
    pub fn caret_at(&self, x: f32, y: f32) -> Option<usize> {
        let (i, r) = self.nearest(x, y)?;
        // Text rotated by 90° runs along the y axis.
        let neighbour = [i + 1, i.wrapping_sub(1)].into_iter().find_map(|n| {
            let (line, other) = (*self.boxes.get(n)?)?;
            (self.boxes[i]?.0 == line).then_some((n > i, other))
        });
        let (mut along, mut ahead) = ((r.x0 + r.x1) / 2. - x, false);
        if let Some((next, other)) = neighbour {
            let (dx, dy) = (other.x0 + other.x1 - r.x0 - r.x1, other.y0 + other.y1 - r.y0 - r.y1);
            if dy.abs() > dx.abs() {
                along = (r.y0 + r.y1) / 2. - y;
                ahead = (dy < 0.) == next;
            }
        }
        Some(i + ((along < 0.) != ahead) as usize)
    }

    pub fn word_at(&self, index: usize) -> Range<usize> {
        let part = |i: usize| self.chars.get(i).is_some_and(|c| c.is_alphanumeric() || *c == '_');
        let (mut from, mut to) = (index, (index + 1).min(self.len()));
        if part(index) {
            while from > 0 && part(from - 1) {
                from -= 1;
            }
            while part(to) {
                to += 1;
            }
        }
        from..to
    }

    /// The visual row, even if the page draws it in several pieces.
    pub fn row_at(&self, index: usize) -> Range<usize> {
        let Some(row) = self.row(index) else { return index..index };
        let same = |i: &usize| self.row(*i).is_none_or(|r| r == row);
        let mut from = (0..=index).rev().take_while(same).last().unwrap_or(index);
        let mut to = (index..self.len()).take_while(same).last().unwrap_or(index) + 1;
        while from < to && self.chars[from].is_whitespace() {
            from += 1;
        }
        while to > from && self.chars[to - 1].is_whitespace() {
            to -= 1;
        }
        from..to
    }

    /// One rectangle per line.
    pub fn rects(&self, range: Range<usize>) -> Vec<Rect> {
        let range = range.start.min(self.len())..range.end.min(self.len());
        let mut rects: Vec<(u32, Rect)> = Vec::new();
        for (line, rect) in self.boxes[range].iter().flatten() {
            match rects.last_mut() {
                Some((l, r)) if l == line => *r = r.union(*rect),
                _ => rects.push((*line, *rect)),
            }
        }
        rects.into_iter().map(|(_, r)| r).collect()
    }

    /// The text of a range, with a line break wherever the page has one.
    pub fn text_in(&self, range: Range<usize>) -> String {
        let range = range.start.min(self.len())..range.end.min(self.len());
        let mut out = String::new();
        let mut row = None;
        for i in range.clone() {
            if !self.chars[i].is_whitespace() {
                row = self.row(i);
                out.push(self.chars[i]);
                continue;
            }
            let next = (i + 1..range.end).find(|n| !self.chars[*n].is_whitespace());
            let breaks = next.is_some_and(|n| row.is_some() && self.row(n) != row);
            out.push(if breaks { '\n' } else { ' ' });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lines at (x, y), every character 6 wide and 10 high.
    fn page(lines: &[(f32, f32, &str)]) -> PageGeometry {
        let lines: Vec<_> = lines
            .iter()
            .map(|(x, y, text)| {
                let rect = |i: usize| {
                    let x = x + 6. * i as f32;
                    Rect { x0: x, y0: *y, x1: x + 6., y1: y + 10. }
                };
                text.chars().enumerate().map(|(i, c)| (c, rect(i))).collect()
            })
            .collect();
        let own = lines.len();
        PageGeometry::new(lines, own)
    }

    #[test]
    fn dragging_selects_what_lies_between() {
        let p = page(&[(0., 0., "Die Größe"), (0., 12., "des Baums")]);
        let from = p.caret_at(25., 5.).unwrap();
        let to = p.caret_at(17., 17.).unwrap();
        assert_eq!(p.text_in(from..to), "Größe\ndes");
        assert_eq!(p.rects(from..to).len(), 2);
        // Right half of a character: the position behind it. Far right: the end of the line.
        assert_eq!(p.caret_at(28., 5.), Some(5));
        assert_eq!(p.caret_at(300., 5.), Some(9));
        assert_eq!(p.char_at(300., 5.), None);
        assert_eq!(p.char_at(28., 5.), Some(4));
    }

    #[test]
    fn copied_text_reads_normally() {
        // Table row in pieces, hyphenation, decomposed umlaut, ligature.
        let p = page(&[
            (0., 0., "Name"),
            (100., 1., "Ort"),
            (0., 20., "Pru\u{308}fungs-"),
            (0., 32., "stoff e\u{FB03}zient"),
        ]);
        assert_eq!(p.text_in(0..p.len()).trim_end(), "Name Ort\nPrüfungsstoff effizient");
    }

    #[test]
    fn words_and_rows() {
        let p = page(&[(0., 0., "x = übung_1;"), (100., 0., "// ok"), (0., 12., "Ende")]);
        let word = |x: f32, y: f32| p.text_in(p.word_at(p.char_at(x, y).unwrap()));
        assert_eq!(word(40., 5.), "übung_1");
        assert_eq!(word(14., 5.), "=");
        let row = |x: f32, y: f32| p.text_in(p.row_at(p.char_at(x, y).unwrap()));
        assert_eq!(row(3., 5.), "x = übung_1; // ok");
        assert_eq!(row(3., 17.), "Ende");
    }

    #[test]
    fn rotated_text_is_selected_along_its_direction() {
        // Reads from bottom to top, as in the margin of a table.
        let rect = |i: usize| {
            let y = 100. - 6. * i as f32;
            Rect { x0: 0., y0: y - 6., x1: 10., y1: y }
        };
        let p = PageGeometry::new(
            vec!["Punkte".chars().enumerate().map(|(i, c)| (c, rect(i))).collect()],
            1,
        );
        let (from, to) = (p.caret_at(5., 95.).unwrap(), p.caret_at(5., 77.).unwrap());
        assert_eq!(p.text_in(from..to), "unk");
    }
}
