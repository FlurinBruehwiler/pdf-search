//! Text recognition: finds lines of text in a page image and reads them.
//!
//! Both models (PP-OCR from PaddleOCR) are embedded as bytes and run on `rten`, a runtime in
//! pure Rust.

use std::{fs, io, ops::Range, path::PathBuf, sync::Arc, thread};

use rten::{Model, RunOptions, ThreadPool};
use rten_tensor::{NdTensor, prelude::*};

use crate::{
    pdf::{Bitmap, Rect},
    state,
};

/// Increase when results should change: stored pages are then read again.
const VERSION: u32 = 1;
/// Longer side of the image in which lines are located. Reading uses twice that resolution.
const FIND_SIZE: f32 = 1280.;
const THREADS: usize = 4;
const LINE_HEIGHT: usize = 48;
/// Thresholds as in PaddleOCR.
const INK: f32 = 0.3;
const MIN_REGION: f32 = 0.6;
const MIN_CONFIDENCE: f32 = 0.6;
const GROW: f32 = 1.6;

pub type Line = Vec<(char, Rect)>;

pub struct Engine {
    find: Model,
    read: Model,
    chars: Vec<char>,
    all_threads: RunOptions,
}

/// Rotated rectangle: centre, writing direction (length 1), width and height.
#[derive(Clone, Copy, Debug)]
struct Region {
    center: (f32, f32),
    along: (f32, f32),
    width: f32,
    height: f32,
}

/// Image scale at which a page should be drawn for recognition.
pub fn scale_for((width, height): (f32, f32)) -> f32 {
    2. * FIND_SIZE / width.max(height).max(1.)
}

fn options(threads: usize) -> RunOptions {
    let mut options = RunOptions::default();
    options.thread_pool = Some(Arc::new(ThreadPool::with_num_threads(threads)));
    options
}

impl Engine {
    pub fn new() -> Self {
        // Both models are built in; an error here would be a bug in the program.
        let find = Model::load_static_slice(aktujo_extract_det::MODEL).expect("detection model");
        let read = Model::load_static_slice(aktujo_extract_latin::MODEL).expect("recognition model");
        // Class 0 means "no character"; the space follows after the dictionary.
        let dictionary = aktujo_extract_latin::DICT.lines().map(|l| l.chars().next().unwrap_or(' '));
        let chars = ['\0'].into_iter().chain(dictionary).chain([' ']).collect();
        Self { find, read, chars, all_threads: options(THREADS) }
    }

    /// Lines in reading order, rectangles in image pixels.
    pub fn read(&self, image: &Bitmap) -> Vec<Line> {
        let regions = self.find_regions(image);
        let mut lines: Vec<(usize, Rect, Line)> = thread::scope(|s| {
            let regions = &regions;
            let workers: Vec<_> = (0..THREADS)
                .map(|first| {
                    s.spawn(move || {
                        let single = options(1);
                        let mine = regions.iter().enumerate().skip(first).step_by(THREADS);
                        mine.filter_map(|(i, region)| {
                            let line = self.read_region(image, region, &single)?;
                            let bounds = line.iter().map(|c| c.1).reduce(Rect::union)?;
                            Some((i, bounds, line))
                        })
                        .collect::<Vec<_>>()
                    })
                })
                .collect();
            workers.into_iter().flat_map(|w| w.join().unwrap_or_default()).collect()
        });
        lines.sort_by_key(|l| l.0);
        let bounds: Vec<Rect> = lines.iter().map(|l| l.1).collect();
        let mut lines: Vec<Option<Line>> = lines.into_iter().map(|l| Some(l.2)).collect();
        reading_order(&bounds).into_iter().filter_map(|i| lines[i].take()).collect()
    }

    fn find_regions(&self, image: &Bitmap) -> Vec<Region> {
        let (w, h) = (image.width as usize, image.height as usize);
        let (sw, sh) = (w / 2, h / 2);
        if sw < 8 || sh < 8 {
            return Vec::new();
        }
        let (pw, ph) = (sw.next_multiple_of(32), sh.next_multiple_of(32));
        const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
        const DEVIATION: [f32; 3] = [0.229, 0.224, 0.225];
        let mut input = vec![0f32; 3 * pw * ph];
        for c in 0..3 {
            for y in 0..ph {
                let sy = y.min(sh - 1) * 2;
                for x in 0..pw {
                    let sx = x.min(sw - 1) * 2;
                    let sum: u32 = [(0, 0), (1, 0), (0, 1), (1, 1)]
                        .iter()
                        .map(|(dx, dy)| image.bgra[((sy + dy) * w + sx + dx) * 4 + c] as u32)
                        .sum();
                    input[(c * ph + y) * pw + x] = (sum as f32 / 1020. - MEAN[c]) / DEVIATION[c];
                }
            }
        }
        let input = NdTensor::from_data([1, 3, ph, pw], input);
        let output = self.find.run_one(input.into(), Some(self.all_threads.clone()));
        let Some(map) = output.ok().and_then(|o| NdTensor::<f32, 4>::try_from(o).ok()) else {
            return Vec::new();
        };
        regions(&map.to_vec(), pw, ph)
            .into_iter()
            .map(|r| Region {
                center: (r.center.0 * 2., r.center.1 * 2.),
                width: r.width * 2.,
                height: r.height * 2.,
                ..r
            })
            .collect()
    }

    fn read_region(&self, image: &Bitmap, region: &Region, options: &RunOptions) -> Option<Line> {
        let (width, height) = (region.width, region.height);
        // Taller than wide: text rotated by 90°. Only the result tells in which direction.
        let candidates = if height > width * 1.5 {
            let (x, y) = region.along;
            let turned = Region { along: (y, -x), width: height, height: width, ..*region };
            vec![turned, Region { along: (-y, x), ..turned }]
        } else {
            vec![*region]
        };
        candidates
            .into_iter()
            .filter_map(|r| self.read_line(image, &r, options))
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .filter(|(confidence, _)| *confidence >= MIN_CONFIDENCE)
            .map(|(_, line)| line)
    }

    fn read_line(&self, image: &Bitmap, r: &Region, options: &RunOptions) -> Option<(f32, Line)> {
        const H: usize = LINE_HEIGHT;
        let step = r.height / H as f32;
        let used = ((r.width / step).ceil() as usize).clamp(8, 4000);
        let padded = used.next_multiple_of(32).max(160);
        let down = (-r.along.1, r.along.0);
        let at = |x: f32, y: f32| {
            let (u, v) = (x * step - r.width / 2., y * step - r.height / 2.);
            (
                r.center.0 + r.along.0 * u + down.0 * v,
                r.center.1 + r.along.1 * u + down.1 * v,
            )
        };
        let mut input = vec![0f32; 3 * H * padded];
        for y in 0..H {
            for x in 0..used {
                let (px, py) = at(x as f32 + 0.5, y as f32 + 0.5);
                let color = sample(image, px, py, step);
                for c in 0..3 {
                    input[(c * H + y) * padded + x] = color[c] / 127.5 - 1.;
                }
            }
        }
        let input = NdTensor::from_data([1, 3, H, padded], input);
        let output = self.read.run_one(input.into(), Some(options.clone())).ok()?;
        let output = NdTensor::<f32, 3>::try_from(output).ok()?;
        let [_, steps, classes] = output.shape();
        let scores = output.to_vec();
        let per_step = padded as f32 / steps as f32;
        let (confidence, chars) = decode(scores.chunks_exact(classes), &self.chars)?;
        let centers: Vec<f32> = chars.iter().map(|(_, t)| (t + 0.5) * per_step).collect();
        let line = chars
            .iter()
            .enumerate()
            .map(|(i, (char, _))| {
                let half = H as f32 * 0.3;
                let x0 = match i {
                    0 => centers[0] - half,
                    _ => (centers[i - 1] + centers[i]) / 2.,
                };
                let x1 = centers.get(i + 1).map_or(centers[i] + half, |n| (n + centers[i]) / 2.);
                let (x0, x1) = (x0.max(0.), x1.min(used as f32).max(x0.max(0.) + 1.));
                // The margin the line was enlarged by does not belong to the text.
                let (y0, y1) = (H as f32 * 0.1, H as f32 * 0.9);
                let corners = [at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1)];
                let rect = corners
                    .map(|(x, y)| Rect { x0: x, y0: y, x1: x, y1: y })
                    .into_iter()
                    .reduce(Rect::union)
                    .unwrap();
                (*char, rect)
            })
            .collect();
        Some((confidence, line))
    }
}

/// One file per page, named after the content of the PDF, so every page is read only once even
/// if its file is renamed, moved or copied.
fn cache_file(hash: u128, page: usize) -> Option<PathBuf> {
    Some(state::ocr_cache()?.join(format!("{hash:032x}")).join(format!("{page}.v{VERSION}")))
}

/// Stores rectangles in page points, in steps of a tenth.
pub fn store(hash: u128, page: usize, lines: &[Line]) -> io::Result<()> {
    let file = cache_file(hash, page).ok_or(io::ErrorKind::NotFound)?;
    let mut bytes = Vec::new();
    for line in lines {
        bytes.extend((line.len() as u32).to_le_bytes());
        for (char, r) in line {
            bytes.extend((*char as u32).to_le_bytes());
            for v in [r.x0, r.y0, r.x1, r.y1] {
                bytes.extend(((v * 10.).round() as u16).to_le_bytes());
            }
        }
    }
    fs::create_dir_all(file.parent().unwrap())?;
    // Nobody must ever see half a page.
    let draft = file.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&draft, bytes)?;
    fs::rename(draft, file)
}

/// `None` if the page has not been read yet; an empty list if there is no text on it.
pub fn load(hash: u128, page: usize) -> Option<Vec<Line>> {
    let bytes = fs::read(cache_file(hash, page)?).ok()?;
    let mut rest = &bytes[..];
    let mut lines = Vec::new();
    while !rest.is_empty() {
        let (count, tail) = rest.split_first_chunk::<4>()?;
        let (chars, tail) = tail.split_at_checked(u32::from_le_bytes(*count) as usize * 12)?;
        rest = tail;
        let line = chars.chunks_exact(12).map(|c| {
            let v = |i: usize| u16::from_le_bytes([c[i], c[i + 1]]) as f32 / 10.;
            let rect = Rect { x0: v(4), y0: v(6), x1: v(8), y1: v(10) };
            Some((char::from_u32(u32::from_le_bytes([c[0], c[1], c[2], c[3]]))?, rect))
        });
        lines.push(line.collect::<Option<Line>>()?);
    }
    Some(lines)
}

/// Drops recognised lines where the page already has text of its own, e.g. a page number.
pub fn without(recognised: Vec<Line>, own: &[Line]) -> Vec<Line> {
    let own: Vec<Rect> =
        own.iter().filter_map(|l| l.iter().map(|c| c.1).reduce(Rect::union)).collect();
    let covered = |line: &Line| {
        let Some(b) = line.iter().map(|c| c.1).reduce(Rect::union) else { return true };
        let (x, y) = ((b.x0 + b.x1) / 2., (b.y0 + b.y1) / 2.);
        own.iter().any(|o| x > o.x0 && x < o.x1 && y > o.y0 && y < o.y1)
    };
    recognised.into_iter().filter(|l| !covered(l)).collect()
}

/// Converts from image pixels to page points.
pub fn to_points(mut lines: Vec<Line>, scale: f32) -> Vec<Line> {
    for (_, r) in lines.iter_mut().flatten() {
        *r = Rect { x0: r.x0 / scale, y0: r.y0 / scale, x1: r.x1 / scale, y1: r.y1 / scale };
    }
    lines
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

/// The most likely character per time step; repeats and "no character" are dropped.
fn decode<'a>(
    steps: impl Iterator<Item = &'a [f32]>,
    chars: &[char],
) -> Option<(f32, Vec<(char, f32)>)> {
    let mut out: Vec<(char, f32)> = Vec::new();
    let (mut last, mut from) = (0, 0);
    let mut total = 0.;
    for (t, scores) in steps.enumerate() {
        let (best, score) =
            scores.iter().copied().enumerate().max_by(|a, b| a.1.total_cmp(&b.1))?;
        if best != last {
            from = t;
            if best != 0 {
                out.push((*chars.get(best)?, t as f32));
                total += score;
            }
        } else if best != 0 {
            out.last_mut()?.1 = (from + t) as f32 / 2.;
        }
        last = best;
    }
    let count = out.len();
    let blank = out.iter().all(|(c, _)| c.is_whitespace());
    (!blank).then(|| (total / count as f32, out))
}

/// Averages over the area of a target pixel.
fn sample(image: &Bitmap, x: f32, y: f32, step: f32) -> [f32; 3] {
    let n = (step.ceil() as i32).clamp(1, 4);
    let mut sum = [0f32; 3];
    for i in 0..n * n {
        let offset = |k: i32| ((k as f32 + 0.5) / n as f32 - 0.5) * step;
        let color = bilinear(image, x + offset(i % n), y + offset(i / n));
        for c in 0..3 {
            sum[c] += color[c];
        }
    }
    sum.map(|v| v / (n * n) as f32)
}

fn bilinear(image: &Bitmap, x: f32, y: f32) -> [f32; 3] {
    let (x, y) = (x - 0.5, y - 0.5);
    let (fx, fy) = (x - x.floor(), y - y.floor());
    let pixel = |x: f32, y: f32| {
        let x = (x.max(0.) as usize).min(image.width as usize - 1);
        let y = (y.max(0.) as usize).min(image.height as usize - 1);
        let i = (y * image.width as usize + x) * 4;
        [image.bgra[i], image.bgra[i + 1], image.bgra[i + 2]].map(f32::from)
    };
    let (x, y) = (x.floor(), y.floor());
    let (a, b) = (pixel(x, y), pixel(x + 1., y));
    let (c, d) = (pixel(x, y + 1.), pixel(x + 1., y + 1.));
    std::array::from_fn(|i| {
        (a[i] * (1. - fx) + b[i] * fx) * (1. - fy) + (c[i] * (1. - fx) + d[i] * fx) * fy
    })
}

/// Connected text areas of the probability map as slightly enlarged rectangles.
fn regions(map: &[f32], width: usize, height: usize) -> Vec<Region> {
    let mut seen = vec![false; map.len()];
    let mut found = Vec::new();
    let mut stack = Vec::new();
    for start in 0..map.len() {
        if seen[start] || map[start] <= INK {
            continue;
        }
        seen[start] = true;
        stack.push(start);
        let (mut total, mut count) = (0., 0);
        // The outermost points per image row are enough for the convex hull.
        let mut rows: std::collections::BTreeMap<usize, (usize, usize)> = Default::default();
        while let Some(i) = stack.pop() {
            let (x, y) = (i % width, i / width);
            total += map[i];
            count += 1;
            let row = rows.entry(y).or_insert((x, x));
            *row = (row.0.min(x), row.1.max(x));
            for ny in y.saturating_sub(1)..(y + 2).min(height) {
                for nx in x.saturating_sub(1)..(x + 2).min(width) {
                    let n = ny * width + nx;
                    if !seen[n] && map[n] > INK {
                        seen[n] = true;
                        stack.push(n);
                    }
                }
            }
        }
        if count < 10 || total / (count as f32) < MIN_REGION {
            continue;
        }
        let points: Vec<(f32, f32)> = rows
            .into_iter()
            .flat_map(|(y, (a, b))| {
                let (y, a, b) = (y as f32, a as f32, b as f32 + 1.);
                [(a, y), (b, y), (a, y + 1.), (b, y + 1.)]
            })
            .collect();
        let mut r = smallest_rectangle(&hull(points));
        let grow = r.width * r.height * GROW / (r.width + r.height);
        r.width += grow;
        r.height += grow;
        if r.width.min(r.height) >= 5. {
            found.push(r);
        }
    }
    found
}

fn hull(mut points: Vec<(f32, f32)>) -> Vec<(f32, f32)> {
    points.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    points.dedup();
    let cross = |o: (f32, f32), a: (f32, f32), b: (f32, f32)| {
        (a.0 - o.0) * (b.1 - o.1) - (a.1 - o.1) * (b.0 - o.0)
    };
    let half = |points: &mut dyn Iterator<Item = (f32, f32)>| {
        let mut out: Vec<(f32, f32)> = Vec::new();
        for p in points {
            while out.len() > 1 && cross(out[out.len() - 2], out[out.len() - 1], p) <= 0. {
                out.pop();
            }
            out.push(p);
        }
        out.pop();
        out
    };
    let mut out = half(&mut points.iter().copied());
    out.extend(half(&mut points.iter().rev().copied()));
    out
}

/// Smallest enclosing rectangle; `along` is at most 45° away from horizontal.
fn smallest_rectangle(hull: &[(f32, f32)]) -> Region {
    let edges = (0..hull.len()).map(|i| {
        let (a, b) = (hull[i], hull[(i + 1) % hull.len()]);
        (b.0 - a.0, b.1 - a.1)
    });
    // Axis-aligned first: on a tie a straight line should stay straight.
    [(1., 0.)]
        .into_iter()
        .chain(edges)
        .map(|(dx, dy)| {
            let length = dx.hypot(dy).max(1e-6);
            let (x, y) = (dx / length, dy / length);
            let along = if x.abs() >= y.abs() { (x, y) } else { (y, -x) };
            let along = if along.0 < 0. { (-along.0, -along.1) } else { along };
            let project = |axis: (f32, f32)| {
                hull.iter().map(|p| p.0 * axis.0 + p.1 * axis.1).fold(
                    (f32::MAX, f32::MIN),
                    |(lo, hi), v| (lo.min(v), hi.max(v)),
                )
            };
            let down = (-along.1, along.0);
            let ((u0, u1), (v0, v1)) = (project(along), project(down));
            let (u, v) = ((u0 + u1) / 2., (v0 + v1) / 2.);
            Region {
                center: (along.0 * u + down.0 * v, along.1 * u + down.1 * v),
                along,
                width: u1 - u0,
                height: v1 - v0,
            }
        })
        .reduce(|a, b| if b.width * b.height < a.width * a.height * 0.97 { b } else { a })
        .unwrap()
}

/// Columns one after the other, each from top to bottom.
pub fn reading_order(lines: &[Rect]) -> Vec<usize> {
    let mut heights: Vec<f32> =
        lines.iter().map(|r| (r.y1 - r.y0).min(r.x1 - r.x0)).collect();
    heights.sort_by(f32::total_cmp);
    let height = heights.get(heights.len() / 2).copied().unwrap_or_default();
    let mut out = Vec::with_capacity(lines.len());
    order_block((0..lines.len()).collect(), lines, height, &mut out);
    out
}

fn order_block(mut block: Vec<usize>, lines: &[Rect], height: f32, out: &mut Vec<usize>) {
    if block.len() > 1 {
        // A column has several lines and a clear distance to the next one.
        if let Some((_, cut)) = widest_gap(&mut block, |i| lines[i].x0..lines[i].x1)
            .filter(|(gap, cut)| *gap > height * 0.8 && *cut > 2 && block.len() - cut > 2)
        {
            let right = block.split_off(cut);
            order_block(block, lines, height, out);
            return order_block(right, lines, height, out);
        }
        if let Some((_, cut)) =
            widest_gap(&mut block, |i| lines[i].y0..lines[i].y1).filter(|(gap, _)| *gap > 0.)
        {
            let below = block.split_off(cut);
            order_block(block, lines, height, out);
            return order_block(below, lines, height, out);
        }
    }
    // The rest overlaps vertically: form rows and read them from left to right.
    block.sort_by(|a, b| (lines[*a].y0 + lines[*a].y1).total_cmp(&(lines[*b].y0 + lines[*b].y1)));
    while !block.is_empty() {
        let first = lines[block[0]];
        let (mut row, rest): (Vec<usize>, Vec<usize>) =
            block.into_iter().partition(|i| (lines[*i].y0 + lines[*i].y1) / 2. < first.y1);
        row.sort_by(|a, b| lines[*a].x0.total_cmp(&lines[*b].x0));
        out.extend(row);
        block = rest;
    }
}

/// Sorts the block along the axis; returns the largest gap and where it is.
fn widest_gap(block: &mut [usize], span: impl Fn(usize) -> Range<f32>) -> Option<(f32, usize)> {
    block.sort_by(|a, b| span(*a).start.total_cmp(&span(*b).start));
    let mut end = f32::MIN;
    let mut best: Option<(f32, usize)> = None;
    for (n, i) in block.iter().enumerate() {
        let s = span(*i);
        if n > 0 && best.is_none_or(|b| s.start - end > b.0) {
            best = Some((s.start - end, n));
        }
        end = end.max(s.end);
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
        Rect { x0, y0, x1, y1 }
    }

    #[test]
    fn columns_are_read_one_after_the_other() {
        let mut lines = vec![rect(0., 0., 400., 20.)];
        for column in [220., 0.] {
            lines.extend((0..4).map(|i| {
                let y = 40. + 25. * i as f32;
                rect(column, y, column + 180., y + 20.)
            }));
        }
        assert_eq!(reading_order(&lines), [0, 5, 6, 7, 8, 1, 2, 3, 4]);
        // Two halves of the same row, the right one slightly higher.
        let row = [rect(100., 0., 180., 20.), rect(0., 3., 90., 23.), rect(0., 40., 90., 60.)];
        assert_eq!(reading_order(&row), [1, 0, 2]);
    }

    #[test]
    fn cache_depends_on_content_and_page() {
        let r = rect(12.34, 5., 700.2, 18.);
        let lines = vec![vec![('ß', r), (' ', r)], vec![('→', r)]];
        store(7, 3, &lines).unwrap();
        let back = load(7, 3).unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!((back[0][0].0, back[0][1].0, back[1][0].0), ('ß', ' ', '→'));
        assert!((back[0][0].1.x0 - 12.3).abs() < 0.01 && (back[0][0].1.x1 - 700.2).abs() < 0.01);
        assert!(load(7, 4).is_none() && load(8, 3).is_none());
        // A page without text is known to have none and is not read again.
        store(7, 4, &[]).unwrap();
        assert!(load(7, 4).unwrap().is_empty());
        // The hash follows the content, not the name.
        let hash = |b: &[u8]| xxhash_rust::xxh3::xxh3_128(b);
        assert_ne!(hash(b"a"), hash(b"b"));
        assert_ne!(cache_file(1, 1), cache_file(1, 2));
        fs::write(cache_file(7, 3).unwrap(), [9, 0, 0, 0, 1]).unwrap();
        assert!(load(7, 3).is_none(), "damaged files are ignored");
    }

    #[test]
    fn recognised_text_lands_on_the_page_and_keeps_out_of_real_text() {
        let line = |c, r| vec![(c, r)];
        let pixels = vec![line('a', rect(100., 50., 200., 80.)), line('7', rect(0., 0., 20., 20.))];
        let points = to_points(pixels, 2.);
        assert_eq!(points[0][0].1, rect(50., 25., 100., 40.));
        let kept = without(points, &[line('7', rect(0., 0., 12., 12.))]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0][0].0, 'a');
    }

    #[test]
    fn decoding_drops_repeats_and_blanks() {
        let chars = ['\0', 'a', 'ä', ' '];
        let step = |best: usize| {
            let mut s = [0.; 4];
            s[best] = 0.9;
            s
        };
        let steps = [0, 1, 1, 1, 0, 1, 3, 2, 0].map(step);
        let (confidence, out) = decode(steps.iter().map(|s| &s[..]), &chars).unwrap();
        assert_eq!(out, [('a', 2.), ('a', 5.), (' ', 6.), ('ä', 7.)]);
        assert!((confidence - 0.9).abs() < 1e-6);
        assert!(decode([0, 3, 0].map(step).iter().map(|s| &s[..]), &chars).is_none());
    }

    #[test]
    fn slanted_line_becomes_a_slanted_rectangle() {
        let (w, h) = (200, 100);
        let slope = 0.1f32;
        let map: Vec<f32> = (0..w * h)
            .map(|i| {
                let (x, y) = ((i % w) as f32, (i / w) as f32);
                let on = (20. ..180.).contains(&x) && (y - 30. - x * slope).abs() < 5.;
                on as u8 as f32
            })
            .collect();
        let found = regions(&map, w, h);
        assert_eq!(found.len(), 1);
        let r = found[0];
        assert!((r.along.1 / r.along.0 - slope).abs() < 0.02, "{r:?}");
        assert!((r.center.0 - 100.).abs() < 2. && (r.center.1 - 40.).abs() < 2., "{r:?}");
        assert!(r.height > 12. && r.height < 32. && r.width > 160. && r.width < 185., "{r:?}");
    }
}
