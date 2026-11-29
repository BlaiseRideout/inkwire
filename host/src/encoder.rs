//! Frame encoder: damage → changed tiles → lossless LZ4 rectangles, or a
//! PyroWave rectangle when the change doesn't fit the per-frame byte budget,
//! followed by lossless refinement of lossy areas once they stop changing.

use crate::capture::{Frame, PixelFormat, Rect};
use crate::proto::{ENC_LZ4, FMT_RGB888, TileHeader};
use crate::pyrowave::{self, EncoderCache, Planes};
use rayon::prelude::*;

pub enum Update {
    Tile { hdr: TileHeader, data: Vec<u8> },
    Pyro { rect: Rect, chroma: u8, packets: Vec<Vec<u8>> },
}

impl Update {
    pub fn wire_len(&self) -> usize {
        match self {
            Update::Tile { data, .. } => 8 + TileHeader::LEN + data.len(),
            Update::Pyro { packets, .. } => 8 + 16 + packets.iter().map(|p| 4 + p.len()).sum::<usize>(),
        }
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub struct EncodeStats {
    pub changed_tiles: usize,
    pub lossless_bytes: usize,
    pub pyro_bytes: usize,
    pub refine_bytes: usize,
    pub encode_us: u64,
}

pub struct Encoder {
    pub width: u32,
    pub height: u32,
    tile: u32,
    cols: u32,
    rows: u32,
    /// Latest captured content, RGB888 packed. Source of truth for refinement.
    shadow: Vec<u8>,
    /// Per tile: device currently holds a lossy version.
    lossy: Vec<bool>,
    /// Per tile: frames since it last changed.
    age: Vec<u32>,
    pyro: Option<EncoderCache>,
    pyro_chroma: i32,
    /// Max tile run width merged into one TILE message, in tiles.
    max_run: u32,
    pub force_full: bool,
}

/// Wider than this fraction of the budget → PyroWave (if available).
const PYRO_MIN_AREA_FRACTION: f64 = 0.02;
/// Lossy tiles must be unchanged for this many frames before refinement.
const REFINE_AFTER_FRAMES: u32 = 2;

impl Encoder {
    pub fn new(width: u32, height: u32, tile: u32, pyro: Option<EncoderCache>, chroma444: bool) -> Self {
        let cols = width.div_ceil(tile);
        let rows = height.div_ceil(tile);
        let n = (cols * rows) as usize;
        Encoder {
            width,
            height,
            tile,
            cols,
            rows,
            shadow: vec![0; (width * height * 3) as usize],
            lossy: vec![false; n],
            age: vec![0; n],
            pyro,
            pyro_chroma: if chroma444 { pyrowave::CHROMA_444 } else { pyrowave::CHROMA_420 },
            max_run: 8,
            force_full: true,
        }
    }

    pub fn disable_pyro(&mut self) {
        self.pyro = None;
    }

    pub fn has_pyro(&self) -> bool {
        self.pyro.is_some()
    }

    pub fn shadow(&self) -> &[u8] {
        &self.shadow
    }

    /// Encode one captured frame. `budget` is the byte budget for this frame
    /// (link throughput / refresh). Returns updates plus whether this frame
    /// covers the whole screen.
    pub fn encode(&mut self, frame: &Frame, budget: usize) -> (Vec<Update>, bool, EncodeStats) {
        let t0 = crate::proto::now_us();
        let mut stats = EncodeStats::default();
        assert_eq!((frame.width, frame.height), (self.width, self.height), "capture size changed");

        // 1. Candidate tiles from damage.
        let full = std::mem::take(&mut self.force_full);
        let mut candidate = vec![full; (self.cols * self.rows) as usize];
        if !full {
            for d in &frame.damage {
                let c0 = d.x / self.tile;
                let r0 = d.y / self.tile;
                let c1 = (d.x + d.w).div_ceil(self.tile).min(self.cols);
                let r1 = (d.y + d.h).div_ceil(self.tile).min(self.rows);
                for r in r0..r1 {
                    for c in c0..c1 {
                        candidate[(r * self.cols + c) as usize] = true;
                    }
                }
            }
        }

        // 2. Convert candidate tiles into the shadow, noting which really changed.
        let tile = self.tile as usize;
        let (w, h) = (self.width as usize, self.height as usize);
        let cols = self.cols as usize;
        let row_bytes = w * 3 * tile;
        let changed: Vec<bool> = self
            .shadow
            .par_chunks_mut(row_bytes)
            .enumerate()
            .flat_map_iter(|(tr, shadow_rows)| {
                let y0 = tr * tile;
                let th = tile.min(h - y0);
                let mut out = vec![false; cols];
                for tc in 0..cols {
                    if !candidate[tr * cols + tc] {
                        continue;
                    }
                    let x0 = tc * tile;
                    let tw = tile.min(w - x0);
                    let mut diff = full;
                    let mut px = [0u8; 3 * 64];
                    let mut px_vec;
                    let line: &mut [u8] = if tw <= 64 {
                        &mut px[..tw * 3]
                    } else {
                        px_vec = vec![0u8; tw * 3];
                        &mut px_vec
                    };
                    for y in 0..th {
                        let src = &frame.data[(y0 + y) * frame.stride as usize + x0 * 4..][..tw * 4];
                        to_rgb(src, line, frame.format);
                        let dst = &mut shadow_rows[y * w * 3 + x0 * 3..][..tw * 3];
                        if dst != &*line {
                            dst.copy_from_slice(line);
                            diff = true;
                        }
                    }
                    out[tc] = diff;
                }
                out
            })
            .collect();

        for (i, ch) in changed.iter().enumerate() {
            if *ch {
                self.age[i] = 0;
            } else {
                self.age[i] = self.age[i].saturating_add(1);
            }
        }
        stats.changed_tiles = changed.iter().filter(|c| **c).count();

        // 3. Lossless runs for changed tiles.
        let runs = self.runs(|i| changed[i]);
        let mut updates = self.compress_runs(&runs);
        let lossless: usize = updates.iter().map(|u| u.wire_len()).sum();

        // 4. Over budget → PyroWave for the changed area's bounding box.
        let area_frac = stats.changed_tiles as f64 / (self.cols * self.rows) as f64;
        if lossless > budget && self.pyro.is_some() && area_frac >= PYRO_MIN_AREA_FRACTION
            && let Some(bbox) = self.bbox(&changed) {
                match self.encode_pyro(bbox, budget.saturating_sub(4096).max(16 * 1024)) {
                    Ok(u) => {
                        stats.pyro_bytes = u.wire_len();
                        updates = vec![u];
                        self.mark(bbox, |enc, i| enc.lossy[i] = true);
                    }
                    Err(e) => {
                        log::warn!("PyroWave encode failed; lossless only from now on: {e:#}");
                        self.pyro = None;
                    }
                }
            }
        if stats.pyro_bytes == 0 {
            stats.lossless_bytes = lossless;
            for (i, ch) in changed.iter().enumerate() {
                if *ch {
                    self.lossy[i] = false;
                }
            }
        }

        // 5. Refinement of settled lossy tiles with what's left of the budget.
        let used: usize = updates.iter().map(|u| u.wire_len()).sum();
        if used < budget {
            let refine = self.refinement(budget - used);
            stats.refine_bytes = refine.iter().map(|u| u.wire_len()).sum();
            updates.extend(refine);
        }

        stats.encode_us = crate::proto::now_us() - t0;
        (updates, full, stats)
    }

    /// Lossless updates for lossy tiles that have settled, up to `budget` bytes.
    /// Marks the refined tiles lossless.
    pub fn refinement(&mut self, budget: usize) -> Vec<Update> {
        if !self.lossy.iter().any(|l| *l) {
            return vec![];
        }
        let ready: Vec<bool> = (0..self.lossy.len()).map(|i| self.lossy[i] && self.age[i] >= REFINE_AFTER_FRAMES).collect();
        let runs = self.runs(|i| ready[i]);
        let updates = self.compress_runs(&runs);
        let mut out = vec![];
        let mut used = 0;
        for (u, run) in updates.into_iter().zip(&runs) {
            let n = u.wire_len();
            if used + n > budget && !out.is_empty() {
                break;
            }
            used += n;
            out.push(u);
            for c in run.1..run.1 + run.2 {
                self.lossy[(run.0 * self.cols + c) as usize] = false;
            }
            if used >= budget {
                break;
            }
        }
        out
    }

    pub fn lossy_tiles(&self) -> usize {
        self.lossy.iter().filter(|l| **l).count()
    }

    /// Horizontal runs (row, first col, len) of tiles matching `pred`.
    fn runs(&self, pred: impl Fn(usize) -> bool) -> Vec<(u32, u32, u32)> {
        let mut runs = vec![];
        for r in 0..self.rows {
            let mut c = 0;
            while c < self.cols {
                if pred((r * self.cols + c) as usize) {
                    let start = c;
                    while c < self.cols && c - start < self.max_run && pred((r * self.cols + c) as usize) {
                        c += 1;
                    }
                    runs.push((r, start, c - start));
                } else {
                    c += 1;
                }
            }
        }
        runs
    }

    fn compress_runs(&self, runs: &[(u32, u32, u32)]) -> Vec<Update> {
        let (w, h, t) = (self.width, self.height, self.tile);
        let shadow = &self.shadow;
        runs.par_iter()
            .map(|&(r, c, n)| {
                let x = c * t;
                let y = r * t;
                let rw = (n * t).min(w - x);
                let rh = t.min(h - y);
                let mut raw = Vec::with_capacity((rw * rh * 3) as usize);
                for yy in y..y + rh {
                    let o = ((yy * w + x) * 3) as usize;
                    raw.extend_from_slice(&shadow[o..o + (rw * 3) as usize]);
                }
                let data = lz4_flex::block::compress(&raw);
                Update::Tile {
                    hdr: TileHeader {
                        x: x as u16,
                        y: y as u16,
                        w: rw as u16,
                        h: rh as u16,
                        encoding: ENC_LZ4,
                        format: FMT_RGB888,
                        raw_len: raw.len() as u32,
                    },
                    data,
                }
            })
            .collect()
    }

    /// Bounding box of `tiles`, grown to multiples of 128 px (or the full
    /// dimension) so few distinct encoder sizes are used.
    fn bbox(&self, tiles: &[bool]) -> Option<Rect> {
        let (mut c0, mut r0, mut c1, mut r1) = (u32::MAX, u32::MAX, 0, 0);
        for r in 0..self.rows {
            for c in 0..self.cols {
                if tiles[(r * self.cols + c) as usize] {
                    c0 = c0.min(c);
                    r0 = r0.min(r);
                    c1 = c1.max(c + 1);
                    r1 = r1.max(r + 1);
                }
            }
        }
        if c0 == u32::MAX {
            return None;
        }
        let t = self.tile;
        let (x, w) = snap(c0 * t, (c1 * t).min(self.width), self.width);
        let (y, h) = snap(r0 * t, (r1 * t).min(self.height), self.height);
        Some(Rect { x, y, w, h })
    }

    fn mark(&mut self, r: Rect, f: impl Fn(&mut Self, usize)) {
        let t = self.tile;
        for row in r.y / t..(r.y + r.h).div_ceil(t).min(self.rows) {
            for col in r.x / t..(r.x + r.w).div_ceil(t).min(self.cols) {
                f(self, (row * self.cols + col) as usize);
            }
        }
    }

    fn encode_pyro(&mut self, r: Rect, max_bytes: usize) -> anyhow::Result<Update> {
        let mut planes = Planes::new(r.w as usize, r.h as usize, self.pyro_chroma);
        let stride = self.width as usize * 3;
        let src = &self.shadow[(r.y as usize * stride + r.x as usize * 3)..];
        pyrowave::rgb_to_planes(src, stride, &mut planes);
        let packets = self.pyro.as_mut().unwrap().encode(&mut planes, max_bytes)?;
        Ok(Update::Pyro { rect: r, chroma: (self.pyro_chroma == pyrowave::CHROMA_444) as u8, packets })
    }
}

/// Grow [a, b) to a length that is a multiple of 128 (or `max`), staying inside [0, max).
fn snap(a: u32, b: u32, max: u32) -> (u32, u32) {
    const Q: u32 = 128;
    let len = (b - a).div_ceil(Q) * Q;
    if len >= max {
        return (0, max & !1);
    }
    let start = a.min(max - len);
    (start, len)
}

#[inline]
fn to_rgb(src: &[u8], dst: &mut [u8], fmt: PixelFormat) {
    match fmt {
        PixelFormat::Bgrx => {
            for (s, d) in src.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<3>().0) {
                *d = [s[2], s[1], s[0]];
            }
        }
        PixelFormat::Rgbx => {
            for (s, d) in src.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<3>().0) {
                *d = [s[0], s[1], s[2]];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(data: &[u8], w: u32, h: u32, damage: Vec<Rect>) -> Frame<'_> {
        Frame { width: w, height: h, stride: w * 4, format: PixelFormat::Bgrx, data, damage, time_us: 0 }
    }

    #[test]
    fn snap_rules() {
        assert_eq!(snap(64, 128, 2200), (64, 128));
        assert_eq!(snap(2100, 2200, 2200), (2072, 128));
        assert_eq!(snap(0, 2150, 2200), (0, 2176));
        assert_eq!(snap(0, 2190, 2200), (0, 2200));
    }

    #[test]
    fn only_changed_tiles_are_sent() {
        let (w, h) = (200u32, 130u32);
        let mut img = vec![0u8; (w * h * 4) as usize];
        let mut enc = Encoder::new(w, h, 64, None, true);
        let (u, full, _) = enc.encode(&frame(&img, w, h, vec![]), usize::MAX);
        assert!(full);
        assert_eq!(u.len(), 3); // 3 tile rows, each one run (4 cols < max_run)

        // Change one pixel at (70, 70) → tile (1,1).
        img[((70 * w + 70) * 4) as usize] = 255;
        let all = vec![Rect { x: 0, y: 0, w, h }];
        let (u, full, st) = enc.encode(&frame(&img, w, h, all), usize::MAX);
        assert!(!full);
        assert_eq!(st.changed_tiles, 1);
        match &u[0] {
            Update::Tile { hdr, data } => {
                assert_eq!((hdr.x, hdr.y, hdr.w, hdr.h), (64, 64, 64, 64));
                let raw = lz4_flex::block::decompress(data, hdr.raw_len as usize).unwrap();
                // pixel (70,70) is (6,6) in tile; BGRX blue=255 → RGB b=255
                assert_eq!(raw[(6 * 64 + 6) * 3 + 2], 255);
            }
            _ => panic!(),
        }

        // Damage reported but nothing changed → nothing sent.
        let (u, _, _) = enc.encode(&frame(&img, w, h, vec![Rect { x: 0, y: 0, w, h }]), usize::MAX);
        assert!(u.is_empty());
    }
}
