//! Compare at source resolution, in top-left coordinates. Previews are box
//! filtered; the heatmap uses maximum pooling so even one changed pixel survives.
use crate::agent::devices;
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use png::ColorType;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

const PREVIEW: usize = 560;
const TILE: usize = 16;
const REGIONS: usize = 12;

type Pixel = [u8; 4];

struct Frame {
    width: usize,
    height: usize,
    channels: usize,
    pixels: Vec<u8>,
    sha256: String,
}

impl Frame {
    fn decode(bytes: &[u8]) -> Result<Self> {
        let mut reader = devices::png_reader(bytes)?;
        let size = reader
            .output_buffer_size()
            .context("devices.invalidImage")?;
        ensure!(size <= 24_000_000 * 4, "devices.invalidImage");
        let mut pixels = vec![0; size];
        let info = reader.next_frame(&mut pixels)?;
        reader.finish()?;
        ensure!(
            info.bit_depth == png::BitDepth::Eight && info.color_type != ColorType::Indexed,
            "devices.invalidImage"
        );
        Ok(Self {
            width: info.width as usize,
            height: info.height as usize,
            channels: info.color_type.samples(),
            pixels,
            sha256: hex::encode(Sha256::digest(bytes)),
        })
    }

    // Hidden RGB in fully transparent pixels does not change the rendered UI.
    fn pixel(&self, x: usize, y: usize) -> Pixel {
        let i = (y * self.width + x) * self.channels;
        let p = &self.pixels[i..i + self.channels];
        match *p {
            [v] => [v, v, v, 255],
            [v, a] => {
                let v = premultiply(v, a);
                [v, v, v, a]
            }
            [r, g, b] => [r, g, b, 255],
            [r, g, b, a] => [premultiply(r, a), premultiply(g, a), premultiply(b, a), a],
            _ => unreachable!(),
        }
    }

    fn background(&self) -> Option<Pixel> {
        if self.width < 2 || self.height < 2 {
            return None;
        }
        let corners = [
            self.pixel(0, 0),
            self.pixel(self.width - 1, 0),
            self.pixel(0, self.height - 1),
            self.pixel(self.width - 1, self.height - 1),
        ];
        corners
            .into_iter()
            .find(|&p| corners.iter().filter(|&&c| delta(p, c) <= 16).count() >= 3)
    }
}

fn premultiply(value: u8, alpha: u8) -> u8 {
    ((u16::from(value) * u16::from(alpha) + 127) / 255) as u8
}

fn delta(a: Pixel, b: Pixel) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
        .max(a[3].abs_diff(b[3]))
}

#[derive(Clone, Copy, Default)]
struct Region {
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
    count: usize,
    peak: u8,
}

impl Region {
    fn add(&mut self, x: usize, y: usize, d: u8) {
        self.merge(Self {
            left: x,
            top: y,
            right: x,
            bottom: y,
            count: 1,
            peak: d,
        });
    }

    fn merge(&mut self, other: Self) {
        if self.count == 0 {
            *self = other;
            return;
        }
        self.left = self.left.min(other.left);
        self.top = self.top.min(other.top);
        self.right = self.right.max(other.right);
        self.bottom = self.bottom.max(other.bottom);
        self.peak = self.peak.max(other.peak);
        self.count += other.count;
    }

    fn edges(self, frame: &Frame) -> [bool; 4] {
        if self.count == 0 {
            return [false; 4];
        }
        [
            self.left == 0,
            self.top == 0,
            self.right + 1 == frame.width,
            self.bottom + 1 == frame.height,
        ]
    }

    fn view(self) -> Value {
        if self.count == 0 {
            return Value::Null;
        }
        json!({"x":self.left, "y":self.top, "width":self.right-self.left+1,
            "height":self.bottom-self.top+1, "count":self.count, "peak":self.peak})
    }
}

// Nearby changed tiles form a region. Keep actual changed-pixel bounds and
// counts, rather than reporting the tile area or the rectangle as changed.
fn regions(mut tiles: Vec<Region>, cols: usize) -> (Region, usize, Vec<Value>) {
    let rows = tiles.len() / cols;
    let mut pending = Vec::new();
    let mut groups = Vec::new();
    let mut total = Region::default();
    for start in 0..tiles.len() {
        if tiles[start].count == 0 {
            continue;
        }
        let mut group = std::mem::take(&mut tiles[start]);
        pending.push(start);
        while let Some(i) = pending.pop() {
            let (x, y) = (i % cols, i / cols);
            for row in y.saturating_sub(1)..=(y + 1).min(rows - 1) {
                for col in x.saturating_sub(1)..=(x + 1).min(cols - 1) {
                    let index = row * cols + col;
                    if tiles[index].count != 0 {
                        group.merge(std::mem::take(&mut tiles[index]));
                        pending.push(index);
                    }
                }
            }
        }
        total.merge(group);
        groups.push(group);
    }
    groups.sort_unstable_by_key(|r| (std::cmp::Reverse(r.count), r.top, r.left));
    (
        total,
        groups.len(),
        groups.into_iter().take(REGIONS).map(Region::view).collect(),
    )
}

// A possible overlap is a former gap (at least three pixels) filled by one
// continuous foreground run in the new picture, anchored on both sides.
#[derive(Default, Clone, Copy)]
struct Scan {
    run: usize,
    gap: usize,
    joined: bool,
}
impl Scan {
    fn advance(&mut self, before: bool, after: bool) -> bool {
        if self.joined {
            return false;
        }
        if !after {
            *self = Self::default();
        } else if before {
            self.run += 1;
            if self.run == 3 && self.gap >= 3 {
                self.joined = true;
                return true;
            }
        } else if self.run > 0 {
            self.gap = usize::from(self.run >= 3);
            self.run = 0;
        } else if self.gap > 0 {
            self.gap += 1;
        }
        false
    }
}

struct Preview {
    width: usize,
    height: usize,
    sums: Vec<[u32; 5]>,
    background: Option<Pixel>,
    content: Region,
}

impl Preview {
    fn new(frame: &Frame, stride: usize) -> Self {
        let width = frame.width.div_ceil(stride);
        let height = frame.height.div_ceil(stride);
        Self {
            width,
            height,
            sums: vec![[0; 5]; width * height],
            background: frame.background(),
            content: Region::default(),
        }
    }

    fn sample(&mut self, x: usize, y: usize, stride: usize, pixel: Pixel) -> bool {
        let sum = &mut self.sums[(y / stride) * self.width + x / stride];
        for k in 0..4 {
            sum[k] += u32::from(pixel[k]);
        }
        sum[4] += 1;
        let foreground = self.background.is_some_and(|bg| delta(bg, pixel) >= 40);
        if foreground {
            self.content.add(x, y, 0);
        }
        foreground
    }

    fn result(self, frame: &Frame) -> Value {
        let mut bytes = Vec::with_capacity(self.sums.len() * 4);
        for [r, g, b, a, n] in self.sums {
            let channel = |v: u32| ((v * 255 + a / 2) / a.max(1)).min(255) as u8;
            bytes.extend_from_slice(&[channel(r), channel(g), channel(b), ((a + n / 2) / n) as u8]);
        }
        let mut result = json!({"width":frame.width, "height":frame.height, "sha256":frame.sha256,
            "background":self.background.is_some(),"content":self.content.view()});
        result["preview"] = preview(self.width, self.height, &bytes);
        result
    }
}

fn preview(width: usize, height: usize, bytes: &[u8]) -> Value {
    let mut value = json!({"width":width,"height":height});
    value["rgba"] = Value::String(STANDARD.encode(bytes));
    value
}

pub(super) fn compare(
    [before, after]: [Vec<u8>; 2],
    tolerance: u8,
    cancel: &CancellationToken,
) -> Result<Value> {
    ensure!(!cancel.is_cancelled(), "visual.cancelled");
    let a = Frame::decode(&before).context("devices.invalidImage")?;
    drop(before);
    ensure!(!cancel.is_cancelled(), "visual.cancelled");
    let b = Frame::decode(&after).context("devices.invalidImage")?;
    drop(after);
    let width = a.width.max(b.width);
    let height = a.height.max(b.height);
    let stride = width.max(height).div_ceil(PREVIEW);
    let (pw, ph) = (width.div_ceil(stride), height.div_ceil(stride));
    let mut heat = vec![[0u8; 4]; pw * ph];
    let mut first = Preview::new(&a, stride);
    let mut last = Preview::new(&b, stride);
    let cols = width.div_ceil(TILE);
    let mut tiles = vec![Region::default(); cols * height.div_ceil(TILE)];
    let mut columns = vec![Scan::default(); a.width.min(b.width)];
    let mut joined = Region::default();
    let mut peak = 0;
    let mut row_hits = 0;
    let mut col_hits = 0;
    for y in 0..height {
        ensure!(!cancel.is_cancelled(), "visual.cancelled");
        let mut row = Scan::default();
        let wa = if y < a.height { a.width } else { 0 };
        let wb = if y < b.height { b.width } else { 0 };
        for x in 0..wa.max(wb) {
            let bin = &mut heat[(y / stride) * pw + x / stride];
            let d = if x < wa.min(wb) {
                let p = a.pixel(x, y);
                let q = b.pixel(x, y);
                let was = first.sample(x, y, stride, p);
                let now = last.sample(x, y, stride, q);
                let d = delta(p, q);
                peak = peak.max(d);
                if first.background.is_some() && last.background.is_some() {
                    if row.advance(was, now) {
                        row_hits += 1;
                        joined.add(x - 2, y, 0);
                    }
                    if columns[x].advance(was, now) {
                        col_hits += 1;
                        joined.add(x, y - 2, 0);
                    }
                }
                if d <= tolerance {
                    if bin[3] == 0 {
                        *bin = [32, 37, 46, 255];
                    }
                    continue;
                }
                // Hotter samples have a larger green component. A non-overlap
                // takes precedence over an ordinary difference in the same bin.
                if bin[2] < 128 && (bin[0] != 255 || d > bin[1]) {
                    *bin = [255, d, 32, 255];
                }
                d
            } else {
                if x < wa {
                    first.sample(x, y, stride, a.pixel(x, y));
                    *bin = [44, 160, 255, 255];
                } else {
                    last.sample(x, y, stride, b.pixel(x, y));
                    *bin = [193, 79, 255, 255];
                }
                255
            };
            tiles[(y / TILE) * cols + x / TILE].add(x, y, d);
        }
    }
    let intersection = a.width.min(b.width) * a.height.min(b.height);
    let removed = a.width * a.height - intersection;
    let added = b.width * b.height - intersection;
    let (total, groups, details) = regions(tiles, cols);
    let mut clipping = Vec::new();
    if first.background.is_some() && last.background.is_some() {
        let old = first.content.edges(&a);
        let new = last.content.edges(&b);
        for (index, side) in ["left", "top", "right", "bottom"].iter().enumerate() {
            if new[index] && !old[index] {
                clipping.push(*side);
            }
        }
    }
    let mut result = json!({"tolerance":tolerance,"peak":peak,"changed":total.count,
        "area":intersection+removed+added,"removed":removed,"added":added,"bounds":total.view(),
        "groups":groups,"regions":details,"joinedRows":row_hits,"joinedColumns":col_hits,
        "joins":joined.view(),"clipping":clipping});
    result["before"] = first.result(&a);
    result["after"] = last.result(&b);
    result["heat"] = preview(pw, ph, heat.as_flattened());
    Ok(result)
}

#[cfg(test)]
mod tests;
