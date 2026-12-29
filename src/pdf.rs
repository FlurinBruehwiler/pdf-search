//! Everything that reads PDF files: text with positions and drawn pages, both with `hayro`.

use std::{
    path::Path,
    sync::{Arc, LazyLock},
};

use hayro::{
    PixmapSettings, RenderCache, RenderSettings,
    hayro_interpret::{
        BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
        InterpreterCache, InterpreterSettings, SoftMask,
        font::{FontQuery, Glyph, GlyphRun},
        hayro_cmap::BfString,
        interpret_page,
        util::TransformExt,
    },
    hayro_syntax::{LoadPdfError, Pdf, page::Page},
    kurbo::{self, BezPath, Point, Shape, Vec2},
    vello_cpu::color::palette::css::WHITE,
};
use memchr::memmem;

use crate::{
    fonts, ocr,
    text::{self, PageText},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenError {
    /// Password-protected.
    Locked,
    /// Damaged.
    Broken,
    /// Missing, or in use by another program.
    Unavailable,
}

/// Axis-aligned rectangle in PDF points, relative to the top left corner of the page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Rect {
    pub fn union(self, o: Rect) -> Rect {
        Rect {
            x0: self.x0.min(o.x0),
            y0: self.y0.min(o.y0),
            x1: self.x1.max(o.x1),
            y1: self.y1.max(o.y1),
        }
    }
}

/// Page text with the position of every character.
pub struct PageGeometry {
    pub text: PageText,
    /// Per character: line number and rectangle.
    pub(crate) boxes: Vec<Option<(u32, Rect)>>,
    /// `text.display` for access by position.
    pub(crate) chars: Vec<char>,
    /// Per line: the visual row it belongs to. A table row, for example, has several lines.
    pub(crate) rows: Vec<u32>,
    /// The page shows something that looks like text but has not been recognised yet.
    pub wants_ocr: bool,
}

pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

pub struct Document {
    pdf: Pdf,
    /// Hash of the file content.
    pub hash: u128,
}

/// Reads pages of a document, keeping fonts and images in memory between pages.
pub struct Reader<'a> {
    doc: &'a Document,
    settings: InterpreterSettings,
    text: InterpreterCache<'a>,
    render: RenderCache<'a>,
}

impl Document {
    pub fn open(path: &Path) -> Result<Self, OpenError> {
        // Through memory instead of by path, so the file is not kept locked.
        Self::parse(std::fs::read(path).map_err(|_| OpenError::Unavailable)?)
    }

    pub fn parse(bytes: Vec<u8>) -> Result<Self, OpenError> {
        let hash = xxhash_rust::xxh3::xxh3_128(&bytes);
        match Pdf::new(bytes) {
            Ok(pdf) if !pdf.pages().is_empty() => Ok(Self { pdf, hash }),
            Ok(_) | Err(LoadPdfError::Invalid) => Err(OpenError::Broken),
            Err(LoadPdfError::Decryption(_)) => Err(OpenError::Locked),
        }
    }

    pub fn page_count(&self) -> usize {
        self.pdf.pages().len()
    }

    /// Page sizes in points.
    pub fn page_sizes(&self) -> Vec<(f32, f32)> {
        self.pdf.pages().iter().map(Page::render_dimensions).collect()
    }

    pub fn reader(&self) -> Reader<'_> {
        let settings = InterpreterSettings {
            font_resolver: Arc::new(|query| match query {
                FontQuery::Standard(font) => Some(font.get_font_data()),
                FontQuery::Fallback(font) => {
                    fonts::installed(font).or_else(|| Some(font.pick_standard_font().get_font_data()))
                }
            }),
            ..Default::default()
        };
        Reader {
            doc: self,
            settings,
            text: InterpreterCache::new(),
            render: RenderCache::new(),
        }
    }
}

impl Reader<'_> {
    /// Text of a page, including text recognised earlier if the page has hardly any of its own.
    pub fn geometry(&self, page: usize) -> PageGeometry {
        let mut lines = self.collect(page);
        let own = lines.lines.len();
        let mut wants_ocr = false;
        if lines.needs_ocr() {
            match ocr::load(self.doc.hash, page) {
                Some(recognised) => lines.lines.extend(ocr::without(recognised, &lines.lines)),
                None => wants_ocr = true,
            }
        }
        PageGeometry { wants_ocr, ..PageGeometry::new(lines.lines, own) }
    }

    fn collect(&self, page: usize) -> Collector {
        let page = &self.doc.pdf.pages()[page];
        let (width, height) = page.render_dimensions();
        let area = kurbo::Rect::new(0., 0., width as f64, height as f64);
        let mut context = Context::new(
            page.initial_transform(true).to_kurbo(),
            area,
            &self.text,
            page.xref(),
            self.settings.clone(),
        );
        let mut collector = Collector { clips: vec![area], ..Default::default() };
        interpret_page(page, &mut context, &mut collector);
        collector
    }

    pub fn render(&self, page: usize, scale: f32) -> Bitmap {
        let pixmap = hayro::render(
            &self.doc.pdf.pages()[page],
            &self.render,
            &self.settings,
            &RenderSettings::default(),
            &PixmapSettings { x_scale: scale, y_scale: scale, bg_color: WHITE },
        );
        let (width, height) = (pixmap.width() as u32, pixmap.height() as u32);
        let mut bgra = pixmap.data_as_u8_slice().to_vec();
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        Bitmap { width, height, bgra }
    }
}

/// Collects characters in the order the page draws them and joins them into lines.
#[derive(Default)]
struct Collector {
    lines: Vec<Vec<(char, Rect)>>,
    pen: Option<Pen>,
    clips: Vec<kurbo::Rect>,
    /// Characters and positions of the previous run, to recognise text drawn twice.
    previous: Vec<(char, Point)>,
    /// Share of the page covered by images.
    images: f64,
    /// Number of drawn shapes that could be letters.
    shapes: usize,
}

/// Where the next character is expected.
struct Pen {
    at: Point,
    direction: Vec2,
    size: f64,
}

struct Char {
    char: char,
    origin: Point,
    /// Writing direction, length 1.
    direction: Vec2,
    /// Perpendicular to it, upwards, length 1.
    up: Vec2,
    advance: f64,
    size: f64,
}

impl Char {
    fn bounds(&self) -> Rect {
        rect(self.origin, self.direction * self.advance, self.up, self.size)
    }
}

/// Spans ascenders and descenders over the full width.
fn rect(origin: Point, along: Vec2, up: Vec2, size: f64) -> Rect {
    let corners = [Vec2::ZERO, along]
        .into_iter()
        .flat_map(|a| [0.8, -0.2].map(|h| origin + a + up * (h * size)));
    corners.fold(Rect { x0: f32::MAX, y0: f32::MAX, x1: f32::MIN, y1: f32::MIN }, |r, p| {
        let (x, y) = (p.x as f32, p.y as f32);
        r.union(Rect { x0: x, y0: y, x1: x, y1: y })
    })
}

/// Meaning of a character code when the font does not say. In practice these are the bitmap
/// fonts of older LaTeX documents, whose encodings (T1, OT1) mostly extend ASCII and Latin-1.
fn tex_text(code: u32) -> &'static str {
    // One entry per code from 0 to 255, so that every result is a static string.
    static TABLE: LazyLock<Vec<String>> = LazyLock::new(|| {
        let text = |code: u8| match code {
            0x0B | 0x1B => "ff".into(),
            0x0C | 0x1C => "fi".into(),
            0x0D | 0x1D => "fl".into(),
            0x0E | 0x1E => "ffi".into(),
            0x0F | 0x1F => "ffl".into(),
            0x10 => "\u{201C}".into(),
            0x11 => "\u{201D}".into(),
            0x12 => "\u{201E}".into(),
            0x15 => "\u{2013}".into(),
            0x16 => "\u{2014}".into(),
            0x19 | 0xFF => "ß".into(),
            0x7F => "\u{A8}".into(),
            0x20..0x7F | 0xA1.. => (code as char).to_string(),
            _ => "\u{FFFD}".into(),
        };
        (0..=255).map(text).collect()
    });
    TABLE.get(code as usize).map_or("\u{FFFD}", String::as_str)
}

impl Collector {
    /// Hardly any text, but an image or many shapes that may show some.
    fn needs_ocr(&self) -> bool {
        let letters = self.lines.iter().flatten().filter(|(c, _)| c.is_alphanumeric()).count();
        letters < 30 && (self.images > 0.1 || self.shapes > 40)
    }

    fn push(&mut self, c: Char) {
        let bounds = c.bounds();
        let space = c.char.is_whitespace();
        let mut same_line = false;
        if let (Some(pen), Some(line)) = (&self.pen, self.lines.last_mut()) {
            let size = pen.size.max(c.size);
            let gap = c.origin - pen.at;
            let (along, across) = (gap.dot(pen.direction), gap.dot(c.up).abs());
            let limit = if across < size * 0.1 { 0.8 } else { 0.5 };
            same_line = pen.direction.dot(c.direction) > 0.98
                && across < size * 0.8
                && along.abs() < size * limit;
            let after_space = line.last().is_some_and(|(c, _)| c.is_whitespace());
            if same_line && !space && !after_space && along > size * 0.15 {
                line.push((' ', rect(pen.at, pen.direction * along, c.up, c.size)));
            }
        }
        if !same_line {
            if space {
                return;
            }
            self.lines.push(Vec::new());
        }
        self.pen = Some(Pen {
            at: c.origin + c.direction * c.advance,
            direction: c.direction,
            size: c.size,
        });
        self.lines.last_mut().unwrap().push((c.char, bounds));
    }
}

impl<'a> Device<'a> for Collector {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        let glyphs: Vec<_> = run
            .glyphs()
            .iter()
            .map(|glyph| {
                let advance = match &**glyph {
                    Glyph::Outline(g) => g.advance_width(),
                    Glyph::Type3(g) => g.advance_width(),
                };
                let [a, b, c, d, x, y] = (props.transform * glyph.transform()).as_coeffs();
                let (right, up) = (Vec2::new(a, b), Vec2::new(c, d));
                (glyph, Point::new(x, y), right, up, advance.unwrap_or(0.) as f64)
            })
            .collect();
        // hayro squeezes substitute fonts to the required width; that is part of `right` but
        // not of the advance. The distances within the run reveal which scale is right.
        let (mut plain, mut stretched) = (0., 0.);
        for pair in glyphs.windows(2) {
            let distance = (pair[1].1 - pair[0].1).hypot();
            let (_, _, right, up, advance) = pair[0];
            plain += (distance - advance * right.hypot()).abs();
            stretched += (distance - advance * up.hypot()).abs();
        }
        let mut chars = Vec::new();
        for (glyph, origin, right, up, advance) in &glyphs {
            let size = up.hypot() * 1000.;
            if size < 0.01 || !size.is_finite() || right.hypot() == 0. {
                continue;
            }
            let unit = if stretched < plain { up.hypot() } else { right.hypot() };
            let text = match glyph.as_unicode() {
                Some(BfString::Char(c)) => vec![c],
                Some(BfString::String(s)) => s.chars().collect(),
                None => tex_text(glyph.char_code()).chars().collect(),
            };
            let direction = *right / right.hypot();
            // Ligatures: the letters share the width of the glyph.
            let advance = advance * unit / text.len().max(1) as f64;
            for (i, char) in text.into_iter().enumerate() {
                chars.push(Char {
                    char,
                    origin: *origin + direction * (advance * i as f64),
                    direction,
                    up: *up / up.hypot(),
                    advance,
                    size,
                });
            }
        }
        // Outline after fill, or fake bold: the same text once more.
        let same = chars.len() == self.previous.len()
            && chars.iter().zip(&self.previous).all(|(c, (char, at))| {
                c.char == *char && (c.origin - *at).hypot() < c.size * 0.1
            });
        if same {
            return;
        }
        self.previous = chars.iter().map(|c| (c.char, c.origin)).collect();
        let clip = *self.clips.last().unwrap();
        for c in chars {
            let r = c.bounds();
            let middle = Point::new((r.x0 + r.x1) as f64 / 2., (r.y0 + r.y1) as f64 / 2.);
            if clip.contains(middle) {
                self.push(c);
            }
        }
    }

    fn push_clip_path(&mut self, clip: &ClipPath) {
        let area = self.clips.last().unwrap().intersect(clip.path.bounding_box());
        self.clips.push(area);
    }

    fn pop_clip(&mut self) {
        if self.clips.len() > 1 {
            self.clips.pop();
        }
    }

    fn draw_path(&mut self, path: &BezPath, _: DrawProps<'a>, _: &DrawMode) {
        self.shapes += (path.elements().len() > 8) as usize;
    }
    fn draw_rect(&mut self, _: &kurbo::Rect, _: DrawProps<'a>, _: &DrawMode) {}
    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        let size = kurbo::Rect::new(0., 0., image.width() as f64, image.height() as f64);
        let shown = props.transform.transform_rect_bbox(size).intersect(*self.clips.last().unwrap());
        self.images += shown.area() / self.clips[0].area().max(1.);
    }
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn pop_transparency_group(&mut self) {}
}

impl PageGeometry {
    /// Lines from position `own` on come from text recognition.
    pub fn new(lines: Vec<Vec<(char, Rect)>>, own: usize) -> Self {
        let chars: Vec<Vec<char>> =
            lines.iter().map(|l| l.iter().map(|(c, _)| *c).collect()).collect();
        let (mut text, src) = text::build_page(&chars);
        text.ocr_from = src
            .iter()
            .zip(text.norm.char_indices())
            .find(|(s, _)| s.is_some_and(|(l, _)| l as usize >= own))
            .map(|(_, (byte, _))| byte);
        let boxes = src
            .into_iter()
            .map(|s| s.map(|(l, i)| (l, lines[l as usize][i as usize].1)))
            .collect();
        let bounds: Vec<Option<Rect>> = lines
            .iter()
            .map(|l| l.iter().map(|(_, r)| *r).reduce(Rect::union))
            .collect();
        let mut rows = Vec::with_capacity(lines.len());
        for (i, b) in bounds.iter().enumerate() {
            let previous = i.checked_sub(1).and_then(|p| bounds[p]);
            let continues = previous.zip(*b).is_some_and(|(p, b)| {
                let middle = (b.y0 + b.y1) / 2.;
                middle > p.y0 && middle < p.y1 && b.x0 >= p.x1 - (b.y1 - b.y0)
            });
            let row = rows.last().map_or(0, |r| r + !continues as u32);
            rows.push(row);
        }
        let chars = text.display.chars().collect();
        Self { text, boxes, chars, rows, wants_ocr: false }
    }

    /// All hits of the page: byte position in the normalised text and one rectangle per line.
    pub fn highlights(&self, query: &str) -> Vec<(usize, Vec<Rect>)> {
        if query.is_empty() {
            return Vec::new();
        }
        let finder = memmem::Finder::new(query);
        text::find(&self.text.norm, &finder)
            .map(|start| {
                let range = text::char_range(&self.text.norm, start, query.len());
                (start, self.rects(range))
            })
            .collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Smallest PDF with the given page contents in Courier.
    pub(crate) fn pdf(pages: &[&str], media_box: &str) -> Vec<u8> {
        let kids: String = (0..pages.len()).map(|i| format!("{} 0 R ", 4 + 2 * i)).collect();
        let mut objects = vec![
            "<</Type/Catalog/Pages 2 0 R>>".to_string(),
            format!("<</Type/Pages/Kids[{kids}]/Count {}>>", pages.len()),
            "<</Type/Font/Subtype/Type1/BaseFont/Courier/Encoding/WinAnsiEncoding>>".to_string(),
        ];
        for (i, content) in pages.iter().enumerate() {
            objects.push(format!(
                "<</Type/Page/Parent 2 0 R/MediaBox[{media_box}]/Contents {} 0 R\
                 /Resources<</Font<</F 3 0 R>>>>>>",
                5 + 2 * i
            ));
            objects.push(format!("<</Length {}>>stream\n{content}\nendstream", content.len()));
        }
        let count = objects.len() + 1;
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut xref = format!("xref\n0 {count}\n0000000000 65535 f \n");
        for (i, o) in objects.iter().enumerate() {
            xref += &format!("{:010} 00000 n \n", out.len());
            out.extend(format!("{} 0 obj\n{o}\nendobj\n", i + 1).bytes());
        }
        let start = out.len();
        out.extend(
            format!("{xref}trailer<</Size {count}/Root 1 0 R>>\nstartxref\n{start}\n%%EOF")
                .bytes(),
        );
        out
    }

    fn load(content: &str, media_box: &str) -> Document {
        Document::parse(pdf(&[content], media_box)).unwrap()
    }

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.5
    }

    // Courier is 0.6 em wide: 6 pt per character at 10 pt.
    #[test]
    fn hit_rectangles_are_where_the_text_is() {
        let doc = load("BT /F 10 Tf 20 60 Td (abc Baum xyz Baum) Tj ET", "0 0 200 100");
        let hits = doc.reader().geometry(0).highlights("baum");
        assert_eq!(hits.len(), 2);
        for ((_, rects), x) in hits.iter().zip([20.0 + 4.0 * 6.0, 20.0 + 13.0 * 6.0]) {
            assert_eq!(rects.len(), 1);
            let r = rects[0];
            assert!(near(r.x0, x) && near(r.x1, x + 24.0), "{r:?}");
            // Baseline at y=60 from the bottom, so 40 from the top.
            assert!(r.y0 < 34.0 && r.y0 > 25.0 && r.y1 > 39.0 && r.y1 < 45.0, "{r:?}");
        }
    }

    #[test]
    fn phrase_over_two_lines_gets_two_rectangles() {
        let doc = load(
            "BT /F 10 Tf 20 60 Td (offene) Tj 0 -12 Td (Adressierung) Tj ET",
            "0 0 200 100",
        );
        let hits = doc.reader().geometry(0).highlights("offene adressierung");
        assert_eq!(hits.len(), 1);
        let rects = &hits[0].1;
        assert_eq!(rects.len(), 2);
        assert!(near(rects[0].x1, 56.0) && near(rects[1].x1, 92.0) && rects[1].y0 > rects[0].y0);
    }

    #[test]
    fn umlaut_and_shifted_media_box() {
        let doc = load("BT /F 10 Tf 120 160 Td (Pr\\374fung) Tj ET", "100 100 300 200");
        let hits = doc.reader().geometry(0).highlights("prüfung");
        assert_eq!(hits.len(), 1);
        assert!(near(hits[0].1[0].x0, 20.0) && near(hits[0].1[0].x1, 62.0), "{:?}", hits[0].1);
    }

    #[test]
    fn highlight_covers_the_rendered_ink() {
        let doc = load("BT /F 20 Tf 40 50 Td (MMM) Tj ET", "0 0 200 100");
        let r = doc.reader().geometry(0).highlights("mmm")[0].1[0];
        let bmp = doc.reader().render(0, 2.0);
        assert_eq!((bmp.width, bmp.height), (400, 200));
        let mut dark = 0;
        for (i, px) in bmp.bgra.chunks_exact(4).enumerate() {
            if px[0] < 128 {
                let x = (i as u32 % bmp.width) as f32 / 2.0;
                let y = (i as u32 / bmp.width) as f32 / 2.0;
                assert!(x >= r.x0 - 1.0 && x <= r.x1 + 1.0 && y >= r.y0 - 1.0 && y <= r.y1 + 1.0);
                dark += 1;
            }
        }
        assert!(dark > 50);
    }

    #[test]
    fn broken_files_are_errors_not_crashes() {
        let dir = std::env::temp_dir().join(format!("pdf-search-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = pdf(&["BT /F 10 Tf 20 60 Td (x) Tj ET"], "0 0 200 100");
        let files: [(&str, &[u8]); 3] =
            [("empty.pdf", b""), ("garbage.pdf", b"not a pdf"), ("half.pdf", &good[..40])];
        for (name, bytes) in files {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(Document::open(&path).err(), Some(OpenError::Broken), "{name}");
        }
        let missing = Document::open(&dir.join("missing.pdf"));
        assert_eq!(missing.err(), Some(OpenError::Unavailable));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
