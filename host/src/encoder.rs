//! Frame encoder: damage → changed tiles → clusters of nearby changed tiles.
//! Each cluster goes as lossless LZ4 rectangles if the frame fits the
//! per-frame byte budget. If not, the costliest clusters step down a tier
//! until it fits:
//!
//! 1. full-resolution LZ4 (the default);
//! 2. full-resolution dense lossless ([`crate::pack`]: zstd, and the GDIFF
//!    format for gray UI text), if the device decodes it;
//! 3. half-resolution LZ4 (`HALF_TILE`, see [`crate::half`]) for clusters that
//!    just changed (a dialog opening): sharp text after a 2x upscale, refined
//!    to full resolution within a few frames. Blocks of a half-res cluster
//!    that pack well losslessly (text, flat UI) go back to full resolution
//!    with whatever budget the step down left over, so text in a dialog
//!    stays sharp while a picture inside it goes half-res;
//! 4. PyroWave for clusters that keep changing across consecutive frames
//!    (a brush stroke, video, an animation), one rectangle each (whole
//!    regions suit the wavelet better than separate tiles). A half-res
//!    cluster still far over budget falls to PyroWave too.
//!
//! A PyroWave rectangle carries a tile mask so the device only overwrites the
//! tiles that changed: unchanged pixels inside the rectangle stay lossless on
//! the device. Lossy tiles (PyroWave or half-res) are refined to lossless
//! once they stop changing. The host's shadow copy is always lossless.

use crate::capture::{Frame, GpuFrame, PixelFormat, Rect};
use crate::half::{self, HalfHeader};
use crate::pack::Packer;
use crate::proto::{ENC_LZ4, FMT_RGB888, TileHeader};
use crate::pyrowave::{self, EncoderCache, Planes};
use rayon::prelude::*;
use std::cell::RefCell;

thread_local! {
    /// Gathered tile rows, compressor output and LZ4 hash table.
    static LZ4_SCRATCH: RefCell<(Vec<u8>, Vec<u8>, lz4_flex::block::CompressTable)> =
        RefCell::new((vec![], vec![], lz4_flex::block::CompressTable::large()));
}

pub enum Update {
    /// Move `src` on the device by (dx, dy) (lossless; e.g. canvas panning).
    Copy {
        src: Rect,
        dx: i32,
        dy: i32,
    },
    Tile {
        hdr: TileHeader,
        data: Vec<u8>,
    },
    /// Half-resolution block the device upscales into `hdr.rect()` (lossy
    /// until refined).
    Half {
        hdr: HalfHeader,
        data: Vec<u8>,
    },
    /// `mask`: one bit per stream tile the rect overlaps, row-major, LSB
    /// first; the device writes only the tiles whose bit is set.
    Pyro {
        rect: Rect,
        chroma: u8,
        packets: Vec<Vec<u8>>,
        mask: Vec<u8>,
    },
}

impl Update {
    pub fn wire_len(&self) -> usize {
        match self {
            Update::Tile { data, .. } => 8 + TileHeader::LEN + data.len(),
            Update::Half { data, .. } => 8 + HalfHeader::LEN + data.len(),
            Update::Copy { .. } => 8 + 12,
            Update::Pyro { packets, mask, .. } => {
                8 + 16 + packets.iter().map(|p| 4 + p.len()).sum::<usize>() + mask.len()
            }
        }
    }
}

/// How big one update may be while frames are striped across two links
/// (PROTOCOL.md §8.3): an update goes whole over one link, so a PyroWave
/// region sized for both links together would arrive late.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pieces {
    /// Most bytes one link can deliver in a frame interval: no PyroWave
    /// rectangle gets a bigger share than this.
    pub max_bytes: usize,
    /// Split a region bigger than `max_bytes` into two bands, the first
    /// taking this fraction of it (the primary link's share of the frame).
    /// `None`: don't split, only cap.
    pub split: Option<f64>,
}

/// Fractions a split region's first band may take: a few fixed ones, so the
/// set of rectangle sizes (one PyroWave encoder and decoder each) stays small.
const SPLIT_FRACTIONS: [f64; 5] = [0.25, 0.375, 0.5, 0.625, 0.75];

/// Splits `r` into two bands along its longer side, the first about `frac`
/// of it, at a multiple of 128 px from its start. `None` if `r` is too small.
pub fn split_rect(r: Rect, frac: f64) -> Option<(Rect, Rect)> {
    const Q: u32 = 128;
    let f = SPLIT_FRACTIONS
        .iter()
        .copied()
        .min_by(|a, b| (a - frac).abs().total_cmp(&(b - frac).abs()))
        .unwrap();
    let len = r.w.max(r.h);
    if len < 2 * Q {
        return None;
    }
    let first = (((len as f64 * f) / Q as f64).round() as u32 * Q).clamp(Q, (len - Q) & !(Q - 1));
    Some(if r.w >= r.h {
        (
            Rect { w: first, ..r },
            Rect {
                x: r.x + first,
                w: r.w - first,
                ..r
            },
        )
    } else {
        (
            Rect { h: first, ..r },
            Rect {
                y: r.y + first,
                h: r.h - first,
                ..r
            },
        )
    })
}

/// PyroWave jobs `(cluster, rect, byte share)` for this frame: while striping
/// (`pieces`), a region too big for one link is split into a band per link,
/// and no rectangle gets more than one link can carry.
fn plan_pyro(
    regions: impl Iterator<Item = (usize, Rect, usize)>,
    pieces: Option<Pieces>,
) -> Vec<(usize, Rect, usize)> {
    let mut jobs = vec![];
    for (k, r, share) in regions {
        match pieces {
            Some(p) if share > p.max_bytes => match p.split.and_then(|f| split_rect(r, f)) {
                Some((a, b)) => {
                    for part in [a, b] {
                        let s = (share as u64 * (part.w as u64 * part.h as u64)
                            / (r.w as u64 * r.h as u64).max(1))
                            as usize;
                        jobs.push((k, part, s.min(p.max_bytes)));
                    }
                }
                None => jobs.push((k, r, p.max_bytes)),
            },
            _ => jobs.push((k, r, share)),
        }
    }
    jobs
}

/// A cluster, as the tier choice sees it.
#[derive(Debug, Clone, Copy)]
struct TierIn {
    /// Full-res LZ4 bytes.
    cost: usize,
    /// Big enough to be worth a lossy tier (`PYRO_MIN_AREA_FRACTION`).
    big: bool,
    /// Kept changing over the frames before (`MOVING_STREAK`).
    moving: bool,
}

/// Step 4 of [`Encoder::send_changed`]: which clusters leave full-res LZ4,
/// costliest first and only while the frame is over `budget`:
///
/// 1. moving clusters go PyroWave (they would never stay sharp anyway);
/// 2. any cluster goes dense lossless if that's smaller
///    (`alt(k, Alt::Dense)` makes cluster k's dense updates and returns
///    their size, or `None` if the device has no dense packing);
/// 3. fresh clusters (and moving ones, without PyroWave) go half-res if
///    that's smaller (`alt(k, Alt::Half)`, likewise);
/// 4. clusters still full-res go PyroWave;
/// 5. half-res clusters go PyroWave too while the frame is more than
///    `HALF_SLACK` over.
///
/// Returns the tiers and the bytes of everything not PyroWave.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Alt {
    Dense,
    Half,
}

#[derive(Debug, Default, PartialEq)]
struct Tiers {
    dense: Vec<usize>,
    half: Vec<usize>,
    pyro: Vec<usize>,
    rest: usize,
}

fn choose_tiers(
    c: &[TierIn],
    budget: usize,
    has_pyro: bool,
    mut alt: impl FnMut(usize, Alt) -> Option<usize>,
) -> Tiers {
    let mut order: Vec<usize> = (0..c.len()).collect();
    order.sort_by_key(|k| std::cmp::Reverse(c[*k].cost));
    let mut cost: Vec<usize> = c.iter().map(|t| t.cost).collect();
    let mut rest: usize = cost.iter().sum();
    let (mut dense_k, mut half_k, mut pyro_k): (Vec<usize>, Vec<usize>, Vec<usize>) =
        (vec![], vec![], vec![]);
    // Each PyroWave rectangle gets at least 16 KiB.
    let total = |rest: usize, pyro: &Vec<usize>| rest + pyro.len() * 16 * 1024;
    if has_pyro {
        for &k in &order {
            if total(rest, &pyro_k) <= budget {
                break;
            }
            if c[k].big && c[k].moving {
                rest -= cost[k];
                pyro_k.push(k);
            }
        }
    }
    for &k in &order {
        if total(rest, &pyro_k) <= budget {
            break;
        }
        if pyro_k.contains(&k) {
            continue;
        }
        if let Some(d) = alt(k, Alt::Dense)
            && d < cost[k]
        {
            rest = rest - cost[k] + d;
            cost[k] = d;
            dense_k.push(k);
        }
    }
    for &k in &order {
        if total(rest, &pyro_k) <= budget {
            break;
        }
        if !c[k].big || pyro_k.contains(&k) {
            continue;
        }
        if let Some(h) = alt(k, Alt::Half)
            && h < cost[k]
        {
            rest = rest - cost[k] + h;
            cost[k] = h;
            half_k.push(k);
            dense_k.retain(|d| *d != k);
        }
    }
    if has_pyro {
        for &k in &order {
            if total(rest, &pyro_k) <= budget {
                break;
            }
            if c[k].big && !half_k.contains(&k) && !pyro_k.contains(&k) {
                rest -= cost[k];
                pyro_k.push(k);
                dense_k.retain(|d| *d != k);
            }
        }
        for &k in &order {
            if total(rest, &pyro_k) as f64 <= budget as f64 * HALF_SLACK {
                break;
            }
            if half_k.contains(&k) {
                rest -= cost[k];
                pyro_k.push(k);
                half_k.retain(|h| *h != k);
            }
        }
    }
    Tiers {
        dense: dense_k,
        half: half_k,
        pyro: pyro_k,
        rest,
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub struct EncodeStats {
    pub changed_tiles: usize,
    pub lossless_bytes: usize,
    /// Sent as half-resolution `HALF_TILE`s.
    pub half_bytes: usize,
    /// Text and UI tiles sent lossless ahead of the rest (part of
    /// `lossless_bytes`; see `Encoder::send_changed`).
    pub text_bytes: usize,
    pub pyro_bytes: usize,
    pub refine_bytes: usize,
    /// Pixels moved with COPY (pan/scroll detection).
    pub copied_px: usize,
    pub encode_us: u64,
    /// Parts of `encode_us`: pan/scroll search, lossless compression, PyroWave.
    pub pan_us: u64,
    pub lossless_us: u64,
    pub pyro_us: u64,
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
    /// Per tile: consecutive encoded frames it changed in (reset after a
    /// pause). Regions that keep changing go PyroWave when they don't fit;
    /// fresh ones go half-res.
    streak: Vec<u8>,
    /// The device decodes `HALF_TILE` (§5.10).
    half: bool,
    /// Dense lossless packing the device decodes (zstd, GDIFF).
    pack: Packer,
    /// Per tile: how many near-match COPYs (see `APPROX_MEAN`) its device
    /// pixels went through since they were last sent; each can be off by
    /// up to half a pixel, so this caps how far they drift.
    drift: Vec<u8>,
    /// Per tile: the device still shows an older picture (a striped part of
    /// a frame never arrived; see [`Encoder::mark_lost`]). Sent again with the next frame,
    /// or by [`Encoder::resend_lost`], as one atomic update like fresh
    /// content (PyroWave if it doesn't fit), never trickled out as
    /// refinement: a lost half of a full-screen change came back block by
    /// block over a second or two.
    lost: Vec<bool>,
    /// Shift of the last COPY: where the next pan search looks first.
    last_shift: Option<(i32, i32)>,
    pyro: Option<EncoderCache>,
    pyro_chroma: i32,
    /// The GPU (capture-device) PyroWave path failed once: CPU from now on.
    gpu_pyro_failed: bool,
    /// Max tile run width merged into one TILE message, in tiles.
    max_run: u32,
    pub force_full: bool,
    /// Set per frame while striping (see [`Pieces`]).
    pub pieces: Option<Pieces>,
    /// Pan searches in a row that found nothing (see [`Encoder::pan_gate`]).
    pan_misses: u32,
    /// Big frames left to encode without a pan search after a miss.
    pan_skip: u32,
    /// Changed tiles of the last missed search.
    pan_miss_tiles: usize,
    /// `time_us` of the last encoded frame.
    last_frame_us: u64,
}

/// Wider than this fraction of the budget → PyroWave (if available).
const PYRO_MIN_AREA_FRACTION: f64 = 0.02;
/// A tile that changed in at least this many encoded frames in a row before
/// this one is moving: if its cluster doesn't fit losslessly it goes
/// PyroWave rather than half-res. Two, so content drawn over two frames (a
/// dialog's frame, then its contents) still counts as fresh.
const MOVING_STREAK: u8 = 2;
/// A cluster is moving when at least this fraction of its tiles is.
const MOVING_FRACTION: f64 = 0.25;
/// A frame with half-res clusters may run this far over the budget before
/// they fall to PyroWave: a dialog opening is a one-off, so one late frame
/// beats a blurry dialog.
const HALF_SLACK: f64 = 1.5;
/// Tile rows one `HALF_TILE` spans (when the runs line up): taller blocks
/// carry relatively less apron.
const HALF_ROWS: u32 = 2;
/// Tiles packing to at most this many LZ4 bytes per pixel count as text or
/// flat UI, and go lossless before the rest of an over-budget change.
const TEXT_LZ4_BPP: f64 = 0.8;
/// …if they take at most this share of the budget; else the tiers decide
/// for everything (a screenful of text).
const TEXT_MAX_SHARE: f64 = 0.8;
/// Rows per dense lossless block.
const DENSE_ROWS: u32 = 4;
/// …and at most this many tiles wide: small enough that text blocks can go
/// back to full res apart from a picture next to them (4b).
const HALF_COLS: u32 = 4;
/// Half-res blocks whose lossless version costs at most this many times as
/// much may go back to full res (4b): text and UI are about 1-2x, pictures
/// 3-4x (where half-res loses little anyway).
const PROMOTE_MAX_RATIO: f64 = 2.5;

/// At most this many PyroWave rectangles per frame.
const MAX_CLUSTERS: usize = 4;
/// Merge two clusters when their joint bounding box wastes at most this
/// fraction more area than the two boxes alone.
const MERGE_WASTE: f64 = 0.5;
/// Look for a pan/scroll only when at least this many tiles are damaged.
const COPY_MIN_TILES: usize = 24;
/// Largest shift searched, pixels, each axis.
const COPY_RANGE: i32 = 256;
/// Length of a probe row segment, pixels.
const PROBE: usize = 64;
/// A tile counts as moved when it matches the shifted picture to within
/// this mean difference per colour channel. Touch pans in apps that
/// resample the canvas (Krita rotated or zoomed) move it by fractions of a
/// pixel, so nothing matches exactly. Such tiles are copied, marked lossy
/// and refined once the pan settles.
const APPROX_MEAN: u32 = 6;
/// Near-match COPYs a tile may go through before it must be re-sent.
const MAX_DRIFT: u8 = 3;
/// Largest shift the near-match search tries, pixels, each axis (it can't
/// use the exact search's quick first-bytes test, so it's kept smaller).
const APPROX_RANGE: i32 = 96;
/// Lossy tiles must be unchanged for this many frames before refinement.
const REFINE_AFTER_FRAMES: u32 = 2;
/// Most frames skipped between pan searches while they keep missing.
const PAN_SKIP_MAX: u32 = 16;
/// Below this many tiles (≈ 50 µs of work on one core) a step runs on the
/// calling thread: waking the pool would cost more than it saves, and while
/// painting it would put threads on every core next to the app's brush thread.
const SERIAL_TILES: usize = 16;

impl Encoder {
    pub fn new(
        width: u32,
        height: u32,
        tile: u32,
        pyro: Option<EncoderCache>,
        chroma444: bool,
    ) -> Self {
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
            streak: vec![0; n],
            half: false,
            pack: Packer::default(),
            drift: vec![0; n],
            lost: vec![false; n],
            last_shift: None,
            pyro,
            pyro_chroma: if chroma444 {
                pyrowave::CHROMA_444
            } else {
                pyrowave::CHROMA_420
            },
            gpu_pyro_failed: false,
            max_run: 8,
            force_full: true,
            pieces: None,
            pan_misses: 0,
            pan_skip: 0,
            pan_miss_tiles: 0,
            last_frame_us: 0,
        }
    }

    /// PyroWave chroma for the next frames (`pyrowave::CHROMA_*`).
    pub fn set_pyro_chroma(&mut self, chroma: i32) {
        self.pyro_chroma = chroma;
    }

    pub fn disable_pyro(&mut self) {
        self.pyro = None;
    }

    /// Whether the device takes `HALF_TILE` (CONFIGURE codec `TILE_HALF`).
    pub fn set_half(&mut self, on: bool) {
        self.half = on;
    }

    /// Dense lossless packing the device decodes (CONFIGURE codecs
    /// `TILE_ZSTD`, `TILE_GDIFF`).
    pub fn set_pack(&mut self, pack: Packer) {
        self.pack = pack;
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
        assert_eq!(
            (frame.width, frame.height),
            (self.width, self.height),
            "capture size changed"
        );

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

        let prev_frame_us = self.last_frame_us;
        self.last_frame_us = frame.time_us;
        // 1b. Large change -> look for a pan/scroll: if a big part of it is the
        // previous picture shifted, move that on the device with COPY (and in
        // the shadow), so only what's left differs below.
        let mut copy = None;
        // Tiles the COPY moved to within APPROX_MEAN: (index, new drift).
        let mut near: Vec<(usize, u8)> = vec![];
        let tpan = crate::proto::now_us();
        if !full {
            let n = candidate.iter().filter(|c| **c).count();
            let tc = crate::proto::now_us();
            let search = self.pan_gate(n, frame.time_us, prev_frame_us);
            let hit = if search
                && let Some(r) = self.tile_bbox(&candidate)
                && let Some((dx, dy)) = self
                    .find_shift(frame, r)
                    .or_else(|| self.find_shift_near(frame, r))
            {
                let v = self
                    .verify_shift(frame, r, dx, dy)
                    .map(|(src, near)| (src, dx, dy, near));
                log::debug!(
                    "pan search ({dx},{dy}): {} in {} us",
                    if v.is_some() { "hit" } else { "rejected" },
                    crate::proto::now_us() - tc
                );
                v
            } else {
                None
            };
            if search {
                self.pan_result(hit.is_some(), n);
            }
            self.last_shift = hit.as_ref().map(|h| (h.1, h.2));
            if let Some((src, dx, dy, n)) = hit {
                self.apply_copy(src, dx, dy);
                near = n;
                // Everything under the destination must be re-checked against
                // the new frame (e.g. a static overlay the copy covered).
                let t = self.tile;
                let (x, y) = ((src.x as i32 + dx) as u32, (src.y as i32 + dy) as u32);
                for r in y / t..(y + src.h).div_ceil(t).min(self.rows) {
                    for c in x / t..(x + src.w).div_ceil(t).min(self.cols) {
                        candidate[(r * self.cols + c) as usize] = true;
                    }
                }
                stats.copied_px = (src.w * src.h) as usize;
                copy = Some(Update::Copy { src, dx, dy });
            }
        }
        stats.pan_us = crate::proto::now_us() - tpan;

        // 2. Convert candidate tiles into the shadow, noting which really changed.
        let tile = self.tile as usize;
        let (w, h) = (self.width as usize, self.height as usize);
        let cols = self.cols as usize;
        let row_bytes = w * 3 * tile;
        let n_candidates = candidate.iter().filter(|c| **c).count();
        let convert_row = |(tr, shadow_rows): (usize, &mut [u8])| {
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
        };
        let changed: Vec<bool> = if n_candidates < SERIAL_TILES {
            self.shadow
                .chunks_mut(row_bytes)
                .enumerate()
                .flat_map(convert_row)
                .collect()
        } else {
            self.shadow
                .par_chunks_mut(row_bytes)
                .enumerate()
                .flat_map_iter(convert_row)
                .collect()
        };

        // Near matches: the device has the copied picture, close enough for
        // now. The shadow holds the real one (step 2 just wrote it), so
        // they're lossy: refinement sends them once the pan stops.
        let mut changed = changed;
        let mut is_near = vec![false; changed.len()];
        for &(i, d) in &near {
            is_near[i] = true;
            if changed[i] {
                changed[i] = false;
                self.lossy[i] = true;
                self.drift[i] = d;
                self.age[i] = 0;
            }
        }
        // Lost areas go again with this frame, like fresh content.
        for (c, l) in changed.iter_mut().zip(self.lost.iter_mut()) {
            *c |= std::mem::take(l);
        }
        // Which tiles keep changing: a FULL frame or a pause in changes
        // starts afresh (consecutive frames 100 ms apart aren't motion).
        let paused = frame.time_us > 0
            && prev_frame_us > 0
            && frame.time_us.saturating_sub(prev_frame_us) > 100_000;
        if full || paused {
            self.streak.fill(0);
        }
        let moving: Vec<bool> = self.streak.iter().map(|s| *s >= MOVING_STREAK).collect();
        for (s, ch) in self.streak.iter_mut().zip(&changed) {
            *s = if *ch { s.saturating_add(1) } else { 0 };
        }
        for (i, ch) in changed.iter().enumerate() {
            if *ch {
                self.age[i] = 0;
                self.drift[i] = 0;
            } else if !is_near[i] {
                self.age[i] = self.age[i].saturating_add(1);
            }
        }
        stats.changed_tiles = changed.iter().filter(|c| **c).count();

        let updates = self.send_changed(&changed, &moving, frame.gpu, budget, copy, &mut stats);
        stats.encode_us = crate::proto::now_us() - t0;
        (updates, full, stats)
    }

    /// Areas marked lost (see `lost`) are waiting to be sent again.
    pub fn has_lost(&self) -> bool {
        self.lost.iter().any(|l| *l)
    }

    /// No new capture, but areas were lost: send them again now, from the
    /// shadow, as one frame's worth of updates (lossless if they fit
    /// `budget`, else PyroWave per cluster, refined later).
    pub fn resend_lost(&mut self, budget: usize) -> (Vec<Update>, EncodeStats) {
        let t0 = crate::proto::now_us();
        let mut stats = EncodeStats::default();
        let changed: Vec<bool> = self.lost.iter_mut().map(std::mem::take).collect();
        for (i, c) in changed.iter().enumerate() {
            if *c {
                self.age[i] = 0;
                self.drift[i] = 0;
            }
        }
        stats.changed_tiles = changed.iter().filter(|c| **c).count();
        // Lost with a striped frame, which means motion more often than not.
        let moving: Vec<bool> = self.streak.iter().map(|s| *s >= MOVING_STREAK).collect();
        let updates = self.send_changed(&changed, &moving, None, budget, None, &mut stats);
        stats.encode_us = crate::proto::now_us() - t0;
        (updates, stats)
    }

    /// Steps 3-5 of [`Encoder::encode`]: updates for the `changed` tiles
    /// (whose pixels are in the shadow; `gpu` holds the same picture if
    /// given), after `copy`, plus refinement with what's left of `budget`.
    /// `moving`: tiles that kept changing over the frames before.
    /// Steps 3-5 for the changed tiles, text first: when the change can't
    /// all go full-res lossless, text and UI tiles (see [`Encoder::text_tiles`])
    /// go lossless before anything else, and the rest of the budget is for
    /// the other tiles' tiers ([`Encoder::send_tiers`]). If even the text
    /// doesn't fit (`TEXT_MAX_SHARE` of the budget), the tiers decide for
    /// all of it, keeping what text they can (step 4b).
    fn send_changed(
        &mut self,
        changed: &[bool],
        moving: &[bool],
        gpu: Option<GpuFrame>,
        budget: usize,
        copy: Option<Update>,
        stats: &mut EncodeStats,
    ) -> Vec<Update> {
        let lossy_tiers = self.half || self.pyro.is_some();
        let n = changed.iter().filter(|c| **c).count();
        let raw = n * (self.tile * self.tile * 3) as usize;
        if !lossy_tiers || raw <= budget {
            return self.send_tiers(changed, moving, gpu, budget, copy, stats);
        }
        let t0 = crate::proto::now_us();
        let (text, lz4_total) = self.text_tiles(changed, moving);
        let copy_len = copy.as_ref().map_or(0, |c| c.wire_len());
        let n_text = text.iter().filter(|t| **t).count();
        if lz4_total + copy_len <= budget || n_text == 0 || n_text == n {
            stats.lossless_us += crate::proto::now_us() - t0;
            return self.send_tiers(changed, moving, gpu, budget, copy, stats);
        }
        let runs = self.runs(|i| text[i]);
        let text_up = if self.pack.any() {
            self.dense_runs(&runs)
        } else {
            self.compress_runs(&runs, false)
        };
        let text_cost: usize = text_up.iter().map(|u| u.wire_len()).sum();
        if (text_cost + copy_len) as f64 > budget as f64 * TEXT_MAX_SHARE {
            stats.lossless_us += crate::proto::now_us() - t0;
            return self.send_tiers(changed, moving, gpu, budget, copy, stats);
        }
        let text_us = crate::proto::now_us() - t0;
        let rest: Vec<bool> = changed.iter().zip(&text).map(|(c, t)| *c && !t).collect();
        let mut updates = self.send_tiers(&rest, moving, gpu, budget - text_cost, copy, stats);
        for (i, t) in text.iter().enumerate() {
            if *t {
                self.lossy[i] = false;
            }
        }
        stats.lossless_bytes += text_cost;
        stats.text_bytes = text_cost;
        stats.lossless_us += text_us;
        updates.extend(text_up);
        updates
    }

    /// Changed tiles that look like text or flat UI: not moving, and packing
    /// to at most `TEXT_LZ4_BPP` bytes per pixel with LZ4 (text and UI
    /// measured 0.02-0.75, paintings 1.3 and up, noise 3). Also returns
    /// the LZ4 bytes of all changed tiles, which bounds the lossless cost.
    fn text_tiles(&self, changed: &[bool], moving: &[bool]) -> (Vec<bool>, usize) {
        let (w, h, t, cols) = (self.width, self.height, self.tile, self.cols);
        let shadow = &self.shadow;
        let sizes: Vec<(usize, usize, f64)> = changed
            .par_iter()
            .enumerate()
            .filter(|(_, c)| **c)
            .map(|(i, _)| {
                let (x, y) = ((i as u32 % cols) * t, (i as u32 / cols) * t);
                let (tw, th) = (t.min(w - x), t.min(h - y));
                let n: usize = LZ4_SCRATCH.with_borrow_mut(|(raw, out, table)| {
                    raw.clear();
                    for yy in y..y + th {
                        let o = ((yy * w + x) * 3) as usize;
                        raw.extend_from_slice(&shadow[o..o + (tw * 3) as usize]);
                    }
                    out.resize(lz4_flex::block::get_maximum_output_size(raw.len()), 0);
                    lz4_flex::block::compress_into_with_table(raw, out, table)
                        .expect("output sized for the worst case")
                });
                (i, n, (tw * th) as f64)
            })
            .collect();
        let mut text = vec![false; changed.len()];
        let mut total = 0;
        for (i, n, px) in sizes {
            total += n;
            text[i] = !moving[i] && (n as f64) <= TEXT_LZ4_BPP * px;
        }
        (text, total)
    }

    /// Steps 3-5 of encoding `changed` tiles: clusters, tiers, refinement.
    fn send_tiers(
        &mut self,
        changed: &[bool],
        moving: &[bool],
        gpu: Option<GpuFrame>,
        budget: usize,
        copy: Option<Update>,
        stats: &mut EncodeStats,
    ) -> Vec<Update> {
        // 3. Group changed tiles into clusters; lossless runs per cluster.
        let (label, boxes) = self.clusters(changed);
        let tl = crate::proto::now_us();
        // One pass over all clusters' runs (one pool dispatch, not one per
        // cluster); a run never crosses from one cluster into another.
        let runs = self.runs_by(|i| changed[i].then_some(label[i]));
        let plain: Vec<(u32, u32, u32)> = runs.iter().map(|r| (r.0, r.1, r.2)).collect();
        let mut per: Vec<Vec<Update>> = (0..boxes.len()).map(|_| vec![]).collect();
        for (u, run) in self.compress_runs(&plain, false).into_iter().zip(&runs) {
            per[run.3 as usize].push(u);
        }
        stats.lossless_us = crate::proto::now_us() - tl;
        let size = |u: &[Update]| u.iter().map(|u| u.wire_len()).sum::<usize>();
        let mut cost: Vec<usize> = per.iter().map(|u| size(u)).collect();
        let lossless: usize = cost.iter().sum();

        // 4. Over budget → step the costliest clusters down a tier until the
        // rest fits: to dense lossless, fresh ones to half-res, moving ones
        // to PyroWave; half-res ones too if the frame is still far over
        // (HALF_SLACK).
        let mut pyro_k: Vec<usize> = vec![];
        let mut half_k: Vec<usize> = vec![];
        let tp = crate::proto::now_us();
        let mut half_us = 0;
        let has_pyro = self.pyro.is_some();
        if lossless > budget && (has_pyro || self.half || self.pack.any()) {
            let n_tiles = (self.cols * self.rows) as f64;
            let clusters: Vec<TierIn> = (0..boxes.len())
                .map(|k| {
                    let (mut n, mut m) = (0usize, 0usize);
                    for (i, l) in label.iter().enumerate() {
                        if *l == k as u16 {
                            n += 1;
                            m += moving[i] as usize;
                        }
                    }
                    TierIn {
                        cost: cost[k],
                        big: n as f64 / n_tiles >= PYRO_MIN_AREA_FRACTION,
                        moving: m as f64 >= MOVING_FRACTION * n as f64,
                    }
                })
                .collect();
            let th = crate::proto::now_us();
            let mut alt_up: Vec<[Option<Vec<Update>>; 2]> =
                (0..boxes.len()).map(|_| [None, None]).collect();
            let tiers = choose_tiers(&clusters, budget, has_pyro, |k, a| {
                let runs = self.runs(|i| changed[i] && label[i] == k as u16);
                let u = match a {
                    Alt::Dense if self.pack.any() => self.dense_runs(&runs),
                    Alt::Half if self.half => self.half_runs(&runs),
                    _ => return None,
                };
                let n = size(&u);
                alt_up[k][a as usize] = Some(u);
                Some(n)
            });
            let rest = tiers.rest;
            (half_k, pyro_k) = (tiers.half, tiers.pyro);
            for (ks, a) in [(&tiers.dense, Alt::Dense), (&half_k, Alt::Half)] {
                for &k in ks {
                    per[k] = alt_up[k][a as usize].take().expect("updates were made");
                    cost[k] = size(&per[k]);
                }
            }
            half_us = crate::proto::now_us() - th;
            stats.lossless_us += half_us;
            if !pyro_k.is_empty() {
                let rects: Vec<Rect> = pyro_k.iter().map(|k| self.snap_box(boxes[*k])).collect();
                let area: u64 = rects.iter().map(|r| r.w as u64 * r.h as u64).sum();
                let pool = budget.saturating_sub(rest + 4096);
                // (cluster, rectangle, byte share). While striping, a region
                // too big for one link is split into two bands (one per
                // link), and no rectangle gets more than one link can carry.
                let jobs = plan_pyro(
                    pyro_k.iter().copied().zip(rects).map(|(k, r)| {
                        let share =
                            (pool as u64 * (r.w as u64 * r.h as u64) / area.max(1)) as usize;
                        (k, r, share)
                    }),
                    self.pieces,
                );
                let mut done: Vec<usize> = vec![];
                for (k, r, share) in jobs {
                    if !pyro_k.contains(&k) {
                        continue; // PyroWave failed meanwhile
                    }
                    // Bands of a split region: only the tiles inside each band.
                    let mask = self.mask(r, |i| label[i] == k as u16);
                    match self.encode_pyro(gpu, r, share.max(16 * 1024), mask) {
                        Ok(u) => {
                            stats.pyro_bytes += u.wire_len();
                            cost[k] = 0;
                            if done.contains(&k) {
                                per[k].push(u);
                                continue;
                            }
                            done.push(k);
                            per[k] = vec![u];
                            for (l, lossy) in label.iter().zip(self.lossy.iter_mut()) {
                                if *l == k as u16 {
                                    *lossy = true;
                                }
                            }
                        }
                        Err(e) => {
                            log::warn!("PyroWave encode failed; lossless only from now on: {e:#}");
                            self.pyro = None;
                            pyro_k.retain(|x| *x != k);
                            if done.contains(&k) {
                                // A band of it was already encoded: send the
                                // whole region losslessly instead.
                                per[k] = self
                                    .dense_runs(&self.runs(|i| changed[i] && label[i] == k as u16));
                                cost[k] = size(&per[k]);
                                stats.pyro_bytes = 0;
                            }
                            break;
                        }
                    }
                }
                // Clusters PyroWave never got to (it failed first) keep the
                // tier they had: lossless or half-res.
                for k in pyro_k
                    .iter()
                    .copied()
                    .filter(|k| !done.contains(k))
                    .collect::<Vec<_>>()
                {
                    if matches!(per[k].first(), Some(Update::Half { .. })) {
                        half_k.push(k);
                    }
                }
                pyro_k.retain(|k| done.contains(k));
            }
        }
        stats.pyro_us = crate::proto::now_us() - tp - half_us;

        // 4b. Text stays sharp: with the budget the half-res step left over,
        // send the half-res blocks that pack best losslessly (text, flat UI
        // cost little more than their half-res version; pictures cost 3-4x)
        // at full resolution instead.
        if !half_k.is_empty() {
            let th = crate::proto::now_us();
            let used: usize = per.iter().map(|u| size(u)).sum::<usize>()
                + copy.as_ref().map_or(0, |c| c.wire_len());
            if used < budget {
                self.promote_text(&mut per, &half_k, budget - used);
            }
            stats.lossless_us += crate::proto::now_us() - th;
        }
        for (i, ch) in changed.iter().enumerate() {
            if *ch && !pyro_k.contains(&(label[i] as usize)) {
                self.lossy[i] = false;
            }
        }
        stats.half_bytes = 0;
        stats.lossless_bytes = 0;
        for u in per.iter().flatten() {
            match u {
                Update::Half { hdr, .. } => {
                    stats.half_bytes += u.wire_len();
                    self.mark_rect_lossy(hdr.rect());
                }
                Update::Tile { .. } => stats.lossless_bytes += u.wire_len(),
                _ => {}
            }
        }
        let mut updates: Vec<Update> = copy.into_iter().chain(per.into_iter().flatten()).collect();

        // 5. Refinement of settled lossy tiles with what's left of the budget.
        let used: usize = updates.iter().map(|u| u.wire_len()).sum();
        if used < budget {
            let refine = self.refinement(budget - used);
            stats.refine_bytes = refine.iter().map(|u| u.wire_len()).sum();
            updates.extend(refine);
        }

        updates
    }

    /// The screen has been still for a while: every tile counts as settled,
    /// so refine lossy tiles (up to `budget` bytes) without a new capture.
    pub fn idle_refinement(&mut self, budget: usize) -> Vec<Update> {
        for a in &mut self.age {
            *a = (*a).max(REFINE_AFTER_FRAMES);
        }
        self.refinement(budget)
    }

    /// Lossless updates for lossy tiles that have settled, up to `budget` bytes.
    /// Marks the refined tiles lossless.
    pub fn refinement(&mut self, budget: usize) -> Vec<Update> {
        if !self.lossy.iter().any(|l| *l) {
            return vec![];
        }
        let ready: Vec<bool> = (0..self.lossy.len())
            .map(|i| self.lossy[i] && !self.lost[i] && self.age[i] >= REFINE_AFTER_FRAMES)
            .collect();
        let runs = self.runs(|i| ready[i]);
        // Compress in parallel batches and stop once the budget is used, so
        // a screenful of lossy tiles doesn't cost a full compression pass
        // every frame when only a slice of it fits.
        let batch = (rayon::current_num_threads() * 2).max(4);
        let mut out = vec![];
        let mut used = 0;
        'batches: for chunk in runs.chunks(batch) {
            for (u, run) in self.compress_runs(chunk, true).into_iter().zip(chunk) {
                let n = u.wire_len();
                if used + n > budget && !out.is_empty() {
                    break 'batches;
                }
                used += n;
                out.push(u);
                for c in run.1..run.1 + run.2 {
                    self.lossy[(run.0 * self.cols + c) as usize] = false;
                    self.drift[(run.0 * self.cols + c) as usize] = 0;
                }
                if used >= budget {
                    break 'batches;
                }
            }
        }
        out
    }

    /// The device may not hold what was last sent for `r` (refinement
    /// carrying it was lost with a link): mark those tiles lossy and
    /// settled, so refinement re-sends them losslessly.
    pub fn mark_unconfirmed(&mut self, r: &Rect) {
        self.mark(r, false);
    }

    /// A frame's fresh content for `r` never reached the device (a striped
    /// part that missed its deadline and was dropped): the device still
    /// shows the old picture there. Sent again with the next frame, or by
    /// [`Encoder::resend_lost`], as one update like fresh content.
    pub fn mark_lost(&mut self, r: &Rect) {
        self.mark(r, true);
    }

    fn mark(&mut self, r: &Rect, lost: bool) {
        if r.w == 0 || r.h == 0 || r.x >= self.width || r.y >= self.height {
            return;
        }
        let c0 = r.x / self.tile;
        let r0 = r.y / self.tile;
        let c1 = ((r.x + r.w).min(self.width) - 1) / self.tile;
        let r1 = ((r.y + r.h).min(self.height) - 1) / self.tile;
        for row in r0..=r1 {
            for col in c0..=c1 {
                let i = (row * self.cols + col) as usize;
                self.lossy[i] = true;
                self.age[i] = self.age[i].max(REFINE_AFTER_FRAMES);
                self.lost[i] |= lost;
            }
        }
    }

    pub fn lossy_tiles(&self) -> usize {
        self.lossy.iter().filter(|l| **l).count()
    }

    /// Horizontal runs (row, first col, len) of tiles matching `pred`.
    fn runs(&self, pred: impl Fn(usize) -> bool) -> Vec<(u32, u32, u32)> {
        self.runs_by(|i| pred(i).then_some(0))
            .into_iter()
            .map(|(r, c, n, _)| (r, c, n))
            .collect()
    }

    /// Horizontal runs (row, first col, len, key) of tiles whose `key` is
    /// `Some`; a run holds one key.
    fn runs_by(&self, key: impl Fn(usize) -> Option<u16>) -> Vec<(u32, u32, u32, u16)> {
        let mut runs = vec![];
        for r in 0..self.rows {
            let mut c = 0;
            while c < self.cols {
                if let Some(k) = key((r * self.cols + c) as usize) {
                    let start = c;
                    c += 1;
                    while c < self.cols
                        && c - start < self.max_run
                        && key((r * self.cols + c) as usize) == Some(k)
                    {
                        c += 1;
                    }
                    runs.push((r, start, c - start, k));
                } else {
                    c += 1;
                }
            }
        }
        runs
    }

    /// Whether this frame (`n` damaged tiles) gets a pan search. Big brush
    /// strokes damage as many tiles as a small pan, and a search that misses
    /// costs milliseconds of CPU: after misses, skip 1, 2, 4… up to
    /// PAN_SKIP_MAX big frames. A much bigger change than the last miss
    /// (a canvas pan after brushing) or a pause in drawing searches again.
    /// `prev_us`: `time_us` of the frame before.
    fn pan_gate(&mut self, n: usize, time_us: u64, prev_us: u64) -> bool {
        let paused = time_us > 0 && prev_us > 0 && time_us.saturating_sub(prev_us) > 100_000;
        if paused || n > 2 * self.pan_miss_tiles {
            self.pan_misses = 0;
            self.pan_skip = 0;
        }
        if n < COPY_MIN_TILES {
            return false;
        }
        if self.pan_skip > 0 {
            self.pan_skip -= 1;
            return false;
        }
        true
    }

    fn pan_result(&mut self, hit: bool, n: usize) {
        if hit {
            self.pan_misses = 0;
        } else {
            self.pan_misses += 1;
            self.pan_skip = (1 << (self.pan_misses - 1).min(4)).min(PAN_SKIP_MAX);
            self.pan_miss_tiles = n;
        }
    }

    /// One TILE per run; `dense`: packed with [`Packer`] (smaller, slower)
    /// if the device decodes it, else plain LZ4.
    fn compress_runs(&self, runs: &[(u32, u32, u32)], dense: bool) -> Vec<Update> {
        let (w, h, t) = (self.width, self.height, self.tile);
        let shadow = &self.shadow;
        let pack = dense.then_some(self.pack).filter(|p| p.any());
        let one = |&(r, c, n): &(u32, u32, u32)| {
            let x = c * t;
            let y = r * t;
            let rw = (n * t).min(w - x);
            let rh = t.min(h - y);
            let raw_len = (rw * rh * 3) as usize;
            // Per-thread scratch: the gathered rows, the compressor's
            // output and its hash table are reused rather than allocated
            // (and zeroed) for every run.
            let (encoding, format, data) = LZ4_SCRATCH.with_borrow_mut(|(raw, out, table)| {
                raw.clear();
                for yy in y..y + rh {
                    let o = ((yy * w + x) * 3) as usize;
                    raw.extend_from_slice(&shadow[o..o + (rw * 3) as usize]);
                }
                if let Some(p) = pack {
                    return p.pack(raw);
                }
                out.resize(lz4_flex::block::get_maximum_output_size(raw_len), 0);
                let n = lz4_flex::block::compress_into_with_table(raw, out, table)
                    .expect("output sized for the worst case");
                (ENC_LZ4, FMT_RGB888, out[..n].to_vec())
            });
            Update::Tile {
                hdr: TileHeader {
                    x: x as u16,
                    y: y as u16,
                    w: rw as u16,
                    h: rh as u16,
                    encoding,
                    format,
                    raw_len: raw_len as u32,
                },
                data,
            }
        };
        let tiles: usize = runs.iter().map(|r| r.2 as usize).sum();
        if tiles < SERIAL_TILES {
            runs.iter().map(one).collect()
        } else {
            runs.par_iter().map(one).collect()
        }
    }

    /// Mark the tiles of `r` (tile-aligned) lossy.
    fn mark_rect_lossy(&mut self, r: Rect) {
        let t = self.tile;
        for row in r.y / t..(r.y + r.h).div_ceil(t) {
            for col in r.x / t..(r.x + r.w).div_ceil(t) {
                self.lossy[(row * self.cols + col) as usize] = true;
            }
        }
    }

    /// Step 4b of [`Encoder::send_changed`]: swap half-res blocks of the
    /// clusters `half_k` for full-res lossless TILEs, cheapest relative to
    /// their half-res size first (text and flat UI: about 1-2x; pictures
    /// and noise: 3-4x), while the extra bytes fit in `slack`.
    fn promote_text(&self, per: &mut [Vec<Update>], half_k: &[usize], slack: usize) {
        // (cluster, index in per[k], half-res bytes, rect)
        let blocks: Vec<(usize, usize, usize, Rect)> = half_k
            .iter()
            .flat_map(|&k| {
                per[k].iter().enumerate().filter_map(move |(j, u)| match u {
                    Update::Half { hdr, .. } => Some((k, j, u.wire_len(), hdr.rect())),
                    _ => None,
                })
            })
            .collect();
        // One TILE per block (not one per tile row: fewer headers, and the
        // compressor sees the whole block).
        let (shadow, width, pack) = (&self.shadow, self.width, self.pack);
        let full: Vec<Option<Update>> = blocks
            .par_iter()
            .map(|&(_, _, _, r)| Some(pack_rect(shadow, width, pack, r)))
            .collect();
        let mut order: Vec<(f64, usize)> = full
            .iter()
            .enumerate()
            .filter_map(|(b, u)| {
                u.as_ref()
                    .map(|u| (u.wire_len() as f64 / blocks[b].2 as f64, b))
            })
            .filter(|(ratio, _)| *ratio <= PROMOTE_MAX_RATIO)
            .collect();
        order.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut slack = slack as i64;
        let mut full = full;
        for (_, b) in order {
            let (k, j, hb, _) = blocks[b];
            let u = full[b].take().expect("block was packed");
            let extra = u.wire_len() as i64 - hb as i64;
            if extra > slack {
                continue;
            }
            slack -= extra;
            per[k][j] = u;
        }
    }

    /// Tile runs `(row, first col, len)` cut to at most `cols` tiles wide,
    /// then runs with the same columns in consecutive rows merged into
    /// blocks of at most `rows` rows.
    fn blocks(&self, runs: &[(u32, u32, u32)], cols: u32, rows: u32) -> Vec<Rect> {
        let (w, h, t) = (self.width, self.height, self.tile);
        let mut blocks: Vec<(u32, u32, u32, u32)> = vec![]; // row, col, len, rows
        let runs = runs.iter().flat_map(|&(r, c, n)| {
            (c..c + n)
                .step_by(cols as usize)
                .map(move |c0| (r, c0, cols.min(c + n - c0)))
        });
        for (r, c, n) in runs {
            match blocks
                .iter_mut()
                .find(|b| b.1 == c && b.2 == n && b.0 + b.3 == r && b.3 < rows)
            {
                Some(b) => b.3 += 1,
                None => blocks.push((r, c, n, 1)),
            }
        }
        blocks
            .into_iter()
            .map(|(r, c, n, rows)| {
                let (x, y) = (c * t, r * t);
                Rect {
                    x,
                    y,
                    w: (n * t).min(w - x),
                    h: (rows * t).min(h - y),
                }
            })
            .collect()
    }

    /// Dense lossless TILEs ([`Packer`]) for tile runs: blocks of up to
    /// `DENSE_ROWS` rows (zstd finds more to reuse in a taller block).
    fn dense_runs(&self, runs: &[(u32, u32, u32)]) -> Vec<Update> {
        let blocks = self.blocks(runs, self.max_run, DENSE_ROWS);
        let (shadow, width, pack) = (&self.shadow, self.width, self.pack);
        blocks
            .par_iter()
            .map(|&r| pack_rect(shadow, width, pack, r))
            .collect()
    }

    /// `HALF_TILE`s for tile runs `(row, first col, len)`: runs with the same
    /// columns in consecutive rows are merged into blocks of up to
    /// `HALF_ROWS` rows (less apron per pixel), then each block is box-filtered
    /// to half resolution, with its apron, and LZ4-compressed.
    fn half_runs(&self, runs: &[(u32, u32, u32)]) -> Vec<Update> {
        let (w, h) = (self.width, self.height);
        let blocks = self.blocks(runs, HALF_COLS, HALF_ROWS);
        let shadow = &self.shadow;
        let pack = self.pack;
        let one = |&rect: &Rect| {
            let s = half::carried(rect, w, h);
            let raw_len = (s.w * s.h * 3) as usize;
            let (encoding, format, data) = LZ4_SCRATCH.with_borrow_mut(|(raw, out, table)| {
                half::downscale(shadow, w, h, s, raw);
                if pack.any() {
                    return pack.pack(raw);
                }
                out.resize(lz4_flex::block::get_maximum_output_size(raw_len), 0);
                let n = lz4_flex::block::compress_into_with_table(raw, out, table)
                    .expect("output sized for the worst case");
                (ENC_LZ4, FMT_RGB888, out[..n].to_vec())
            });
            Update::Half {
                hdr: HalfHeader {
                    x: rect.x as u16,
                    y: rect.y as u16,
                    w: rect.w as u16,
                    h: rect.h as u16,
                    encoding,
                    format,
                    sx: s.x as u16,
                    sy: s.y as u16,
                    sw: s.w as u16,
                    sh: s.h as u16,
                    raw_len: raw_len as u32,
                },
                data,
            }
        };
        if blocks.len() < 4 {
            blocks.iter().map(one).collect()
        } else {
            blocks.par_iter().map(one).collect()
        }
    }

    /// Group changed tiles into at most MAX_CLUSTERS clusters. Returns a
    /// label per tile (u16::MAX = unchanged) and each cluster's tile box
    /// (c0, r0, c1, r1), exclusive ends. Tiles up to one tile apart join the
    /// same cluster; boxes are then merged while that wastes little area.
    fn clusters(&self, changed: &[bool]) -> (Vec<u16>, Vec<[u32; 4]>) {
        let (cols, rows) = (self.cols as i32, self.rows as i32);
        let mut comp = vec![u16::MAX; changed.len()];
        let mut boxes: Vec<[u32; 4]> = vec![];
        let mut stack = vec![];
        for start in 0..changed.len() {
            if !changed[start] || comp[start] != u16::MAX {
                continue;
            }
            let id = boxes.len() as u16;
            let mut b = [u32::MAX, u32::MAX, 0, 0];
            comp[start] = id;
            stack.push(start);
            while let Some(i) = stack.pop() {
                let (c, r) = ((i as i32) % cols, (i as i32) / cols);
                b = [
                    b[0].min(c as u32),
                    b[1].min(r as u32),
                    b[2].max(c as u32 + 1),
                    b[3].max(r as u32 + 1),
                ];
                for dr in -2..=2 {
                    for dc in -2..=2 {
                        let (nc, nr) = (c + dc, r + dr);
                        if nc < 0 || nr < 0 || nc >= cols || nr >= rows {
                            continue;
                        }
                        let j = (nr * cols + nc) as usize;
                        if changed[j] && comp[j] == u16::MAX {
                            comp[j] = id;
                            stack.push(j);
                        }
                    }
                }
            }
            boxes.push(b);
        }
        // Merge: overlapping boxes always, others while cheap or too many.
        let area = |b: &[u32; 4]| ((b[2] - b[0]) * (b[3] - b[1])) as f64;
        let join = |a: &[u32; 4], b: &[u32; 4]| {
            [
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[2].max(b[2]),
                a[3].max(b[3]),
            ]
        };
        let mut map: Vec<u16> = (0..boxes.len() as u16).collect();
        let mut live: Vec<Option<[u32; 4]>> = boxes.into_iter().map(Some).collect();
        loop {
            let ids: Vec<usize> = (0..live.len()).filter(|i| live[*i].is_some()).collect();
            let mut best: Option<(f64, usize, usize)> = None;
            for (x, &a) in ids.iter().enumerate() {
                for &b in &ids[x + 1..] {
                    let (ba, bb) = (live[a].unwrap(), live[b].unwrap());
                    let waste = area(&join(&ba, &bb)) / (area(&ba) + area(&bb)) - 1.0;
                    if best.is_none_or(|(w, ..)| waste < w) {
                        best = Some((waste, a, b));
                    }
                }
            }
            match best {
                Some((w, a, b)) if w <= MERGE_WASTE || ids.len() > MAX_CLUSTERS => {
                    live[a] = Some(join(&live[a].unwrap(), &live[b].unwrap()));
                    live[b] = None;
                    for m in map.iter_mut() {
                        if *m == b as u16 {
                            *m = a as u16;
                        }
                    }
                }
                _ => break,
            }
        }
        // Renumber densely.
        let ids: Vec<usize> = (0..live.len()).filter(|i| live[*i].is_some()).collect();
        let boxes = ids.iter().map(|i| live[*i].unwrap()).collect();
        let label = comp
            .into_iter()
            .map(|c| {
                if c == u16::MAX {
                    c
                } else {
                    ids.iter()
                        .position(|i| *i == map[c as usize] as usize)
                        .unwrap() as u16
                }
            })
            .collect();
        (label, boxes)
    }

    /// Pixel bounding box of `tiles`.
    fn tile_bbox(&self, tiles: &[bool]) -> Option<Rect> {
        let (mut c0, mut r0, mut c1, mut r1) = (u32::MAX, u32::MAX, 0, 0);
        for (i, _) in tiles.iter().enumerate().filter(|(_, t)| **t) {
            let (c, r) = (i as u32 % self.cols, i as u32 / self.cols);
            (c0, r0, c1, r1) = (c0.min(c), r0.min(r), c1.max(c + 1), r1.max(r + 1));
        }
        (c0 != u32::MAX).then(|| {
            let t = self.tile;
            let (x, y) = (c0 * t, r0 * t);
            Rect {
                x,
                y,
                w: (c1 * t).min(self.width) - x,
                h: (r1 * t).min(self.height) - y,
            }
        })
    }

    /// RGB of `w` pixels of the new frame's row `y` from `x`.
    fn frame_rgb(frame: &Frame, x: u32, y: u32, w: usize, out: &mut [u8]) {
        let src = &frame.data[y as usize * frame.stride as usize + x as usize * 4..][..w * 4];
        to_rgb(src, &mut out[..w * 3], frame.format);
    }

    /// Guess a shift (dx, dy) of the content in `r`: new(x, y) = old(x - dx, y - dy).
    /// Takes a few row segments of the new frame and looks for them in the
    /// shadow (the device's picture) within COPY_RANGE; the shift most of
    /// them agree on wins.
    fn find_shift(&self, frame: &Frame, r: Rect) -> Option<(i32, i32)> {
        if (r.w as usize) < PROBE * 2 || r.h < 8 {
            return None;
        }
        let (w, h) = (self.width as i32, self.height as i32);
        let stride = self.width as usize * 3;
        let shadow = &self.shadow;
        let probes: Vec<(u32, u32)> = [
            (1u32, 4u32, 1u32, 2u32),
            (2, 4, 1, 3),
            (3, 4, 2, 3),
            (1, 3, 1, 4),
            (2, 3, 3, 4),
        ]
        .iter()
        .map(|&(a, b, c, d)| (r.x + (r.w - PROBE as u32) * c / d, r.y + r.h * a / b))
        .collect();
        let found: Vec<Option<(i32, i32)>> = probes
            .par_iter()
            .map(|&(px, py)| {
                let mut seg = [0u8; PROBE * 3];
                Self::frame_rgb(frame, px, py, PROBE, &mut seg);
                // A flat segment matches everywhere: useless.
                if seg.chunks(3).all(|p| p == &seg[..3]) {
                    return None;
                }
                // Unmoved here (a brush stroke, not a pan): nothing nearer.
                let o = py as usize * stride + px as usize * 3;
                if shadow[o..o + PROBE * 3] == seg[..] {
                    return Some((0, 0));
                }
                let mut best: Option<(i32, i32)> = None;
                let mut best_d = i32::MAX;
                for oy in (py as i32 - COPY_RANGE).max(0)..(py as i32 + COPY_RANGE + 1).min(h) {
                    let row = &shadow[oy as usize * stride..][..stride];
                    let x0 = (px as i32 - COPY_RANGE).max(0);
                    let x1 = (px as i32 + COPY_RANGE).min(w - PROBE as i32);
                    let head = u64::from_le_bytes(seg[..8].try_into().unwrap());
                    for ox in x0..=x1 {
                        let o = ox as usize * 3;
                        if u64::from_le_bytes(row[o..o + 8].try_into().unwrap()) == head
                            && row[o..o + PROBE * 3] == seg[..]
                        {
                            let (dx, dy) = (px as i32 - ox, py as i32 - oy);
                            let d = dx.abs() + dy.abs();
                            if d < best_d {
                                best_d = d;
                                best = Some((dx, dy));
                            }
                        }
                    }
                }
                best
            })
            .collect();
        let mut votes: Vec<((i32, i32), usize)> = vec![];
        for s in found.into_iter().flatten() {
            match votes.iter_mut().find(|(v, _)| *v == s) {
                Some((_, n)) => *n += 1,
                None => votes.push((s, 1)),
            }
        }
        votes.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        match votes.first() {
            Some(&(s, n)) if n >= 2 && s != (0, 0) => Some(s),
            _ => None,
        }
    }

    /// Guess a shift whose content matches only to within APPROX_MEAN (a pan
    /// by a fraction of a pixel, resampled): near the last pan's shift
    /// first, then within APPROX_RANGE. Probes vote; shifts one pixel apart
    /// count as agreeing.
    fn find_shift_near(&self, frame: &Frame, r: Rect) -> Option<(i32, i32)> {
        if (r.w as usize) < PROBE * 2 || r.h < 8 {
            return None;
        }
        let (w, h) = (self.width as i32, self.height as i32);
        let stride = self.width as usize * 3;
        let shadow = &self.shadow;
        let limit = (PROBE as u32 * 3 * APPROX_MEAN) / 2;
        let probes: Vec<(u32, u32)> = (1..4u32)
            .flat_map(|a| (1..4u32).map(move |c| (a, c)))
            .map(|(a, c)| (r.x + (r.w - PROBE as u32) * c / 4, r.y + r.h * a / 4))
            .collect();
        let last = self.last_shift;
        let found: Vec<Option<((i32, i32), u32)>> = probes
            .par_iter()
            .map(|&(px, py)| {
                let mut seg = [0u8; PROBE * 3];
                Self::frame_rgb(frame, px, py, PROBE, &mut seg);
                // Needs some contrast, or it matches anywhere on a plain canvas.
                let (lo, hi) = seg
                    .iter()
                    .fold((255u8, 0u8), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
                if hi - lo < 48 {
                    return None;
                }
                let at = |dx: i32, dy: i32| -> Option<u32> {
                    let (ox, oy) = (px as i32 - dx, py as i32 - dy);
                    if ox < 0 || oy < 0 || ox > w - PROBE as i32 || oy >= h {
                        return None;
                    }
                    let o = oy as usize * stride + ox as usize * 3;
                    sad_within(&seg, &shadow[o..o + PROBE * 3], limit)
                };
                let consider = |best: &mut Option<((i32, i32), u32)>, dx: i32, dy: i32| {
                    if let Some(d) = at(dx, dy)
                        && best.is_none_or(|b| d < b.1)
                    {
                        *best = Some(((dx, dy), d));
                    }
                };
                let mut best = None;
                if let Some((lx, ly)) = last {
                    for dy in ly - 3..=ly + 3 {
                        for dx in lx - 3..=lx + 3 {
                            consider(&mut best, dx, dy);
                        }
                    }
                    if best.is_some() {
                        return best;
                    }
                }
                for dy in -APPROX_RANGE..=APPROX_RANGE {
                    for dx in -APPROX_RANGE..=APPROX_RANGE {
                        consider(&mut best, dx, dy);
                    }
                }
                best
            })
            .collect();
        let found: Vec<((i32, i32), u32)> = found.into_iter().flatten().collect();
        let agree = |s: (i32, i32)| {
            found
                .iter()
                .filter(|(f, _)| (f.0 - s.0).abs() <= 1 && (f.1 - s.1).abs() <= 1)
                .count()
        };
        let (s, n) = found
            .iter()
            .map(|(s, d)| (*s, agree(*s), *d))
            .max_by_key(|(_, n, d)| (*n, std::cmp::Reverse(*d)))
            .map(|(s, n, _)| (s, n))?;
        (n >= 2 && s != (0, 0)).then_some(s)
    }

    /// Check a shift tile by tile: the destination is the part of `r` the
    /// shifted content still covers. Returns the source rect to copy if at
    /// least 80% of the tiles that changed match the shifted shadow, and
    /// the tiles that only match to within APPROX_MEAN, with their drift
    /// after this copy.
    fn verify_shift(
        &self,
        frame: &Frame,
        r: Rect,
        dx: i32,
        dy: i32,
    ) -> Option<(Rect, Vec<(usize, u8)>)> {
        let (rx0, ry0, rx1, ry1) = (
            r.x as i32,
            r.y as i32,
            (r.x + r.w) as i32,
            (r.y + r.h) as i32,
        );
        // Destination = r intersected with (r + d).
        let (x0, y0) = (rx0.max(rx0 + dx), ry0.max(ry0 + dy));
        let (x1, y1) = (rx1.min(rx1 + dx), ry1.min(ry1 + dy));
        if x1 - x0 < PROBE as i32 || y1 - y0 < 16 {
            return None;
        }
        let t = self.tile as i32;
        let stride = self.width as usize * 3;
        let shadow = &self.shadow;
        let (tc0, tc1) = ((x0 + t - 1) / t, x1 / t);
        let (tr0, tr1) = ((y0 + t - 1) / t, y1 / t);
        if tc1 <= tc0 || tr1 <= tr0 {
            return None;
        }
        let span = ((tc1 - tc0) * t) as usize;
        let ncols = (tc1 - tc0) as usize;
        let near_limit = (t * t) as u64 * 3 * APPROX_MEAN as u64;
        // Per tile: does it match the shifted picture (exactly, or to within
        // APPROX_MEAN), and is it unchanged in place (static UI around a
        // panned canvas, which mustn't count)?
        struct Row {
            moved: Vec<bool>,
            sad: Vec<u64>,
            same: Vec<bool>,
        }
        let rows: Vec<Row> = (tr0..tr1)
            .into_par_iter()
            .map(|tr| {
                let mut line = vec![0u8; span * 3];
                let mut row = Row {
                    moved: vec![true; ncols],
                    sad: vec![0; ncols],
                    same: vec![true; ncols],
                };
                let tb = t as usize * 3;
                for y in tr * t..(tr + 1) * t {
                    Self::frame_rgb(frame, (tc0 * t) as u32, y as u32, span, &mut line);
                    let old = &shadow[(y - dy) as usize * stride + ((tc0 * t - dx) as usize) * 3..]
                        [..line.len()];
                    let here =
                        &shadow[y as usize * stride + (tc0 * t) as usize * 3..][..line.len()];
                    for k in 0..ncols {
                        let seg = k * tb..(k + 1) * tb;
                        if line[seg.clone()] != old[seg.clone()] {
                            row.moved[k] = false;
                            if row.sad[k] <= near_limit {
                                row.sad[k] += line[seg.clone()]
                                    .iter()
                                    .zip(&old[seg.clone()])
                                    .map(|(a, b)| a.abs_diff(*b) as u64)
                                    .sum::<u64>();
                            }
                        }
                        row.same[k] = row.same[k] && line[seg.clone()] == here[seg];
                    }
                }
                row
            })
            .collect();
        let (mut hit, mut changed) = (0usize, 0usize);
        let (mut c0, mut r0, mut c1, mut r1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        let mut near = vec![];
        // A changed tile whose source isn't all moving content (e.g. the
        // strip a pan reveals, whose source is the static UI next to the
        // canvas) can't match; leave it out of the ratio.
        let source_moves = |c: i32, r: i32| {
            let (sx0, sy0) = (c * t - dx, r * t - dy);
            for sr in sy0.div_euclid(t)..=(sy0 + t - 1).div_euclid(t) {
                for sc in sx0.div_euclid(t)..=(sx0 + t - 1).div_euclid(t) {
                    if sr < tr0
                        || sr >= tr1
                        || sc < tc0
                        || sc >= tc1
                        || rows[(sr - tr0) as usize].same[(sc - tc0) as usize]
                    {
                        return false;
                    }
                }
            }
            true
        };
        // Drift of what a near match would copy into tile (c, r).
        let source_drift = |c: i32, r: i32| {
            let (sx0, sy0) = (c * t - dx, r * t - dy);
            let mut d = 0u8;
            for sr in sy0.div_euclid(t)..=(sy0 + t - 1).div_euclid(t) {
                for sc in sx0.div_euclid(t)..=(sx0 + t - 1).div_euclid(t) {
                    d = d.max(self.drift[(sr * self.cols as i32 + sc) as usize]);
                }
            }
            d
        };
        for (ri, row) in rows.iter().enumerate() {
            for k in 0..ncols {
                if row.same[k] {
                    continue;
                }
                let (c, r) = (tc0 + k as i32, tr0 + ri as i32);
                if !row.moved[k] && !source_moves(c, r) {
                    continue;
                }
                changed += 1;
                let close = !row.moved[k] && row.sad[k] <= near_limit && {
                    let d = source_drift(c, r);
                    d < MAX_DRIFT && {
                        near.push(((r * self.cols as i32 + c) as usize, d + 1));
                        true
                    }
                };
                if row.moved[k] || close {
                    hit += 1;
                    (c0, r0, c1, r1) = (c0.min(c), r0.min(r), c1.max(c + 1), r1.max(r + 1));
                }
            }
        }
        // Most of what changed must be the shifted picture; a partial match
        // still leaves most of the area to encode, and the search isn't free.
        if changed == 0 || hit * 5 < changed * 4 {
            log::debug!("pan ({dx},{dy}) rejected: {hit} of {changed} changed tiles match");
            return None;
        }
        // Copy only the block the matching tiles span (not the static UI around it).
        Some((
            Rect {
                x: (c0 * t - dx) as u32,
                y: (r0 * t - dy) as u32,
                w: ((c1 - c0) * t) as u32,
                h: ((r1 - r0) * t) as u32,
            },
            near,
        ))
    }

    /// Apply a COPY to the shadow and move the lossy marks with it.
    fn apply_copy(&mut self, src: Rect, dx: i32, dy: i32) {
        let stride = self.width as usize * 3;
        let row = src.w as usize * 3;
        let tmp: Vec<u8> = (src.y..src.y + src.h)
            .flat_map(|y| {
                self.shadow[y as usize * stride + src.x as usize * 3..][..row]
                    .iter()
                    .copied()
            })
            .collect();
        let (x, y) = ((src.x as i32 + dx) as usize, (src.y as i32 + dy) as usize);
        for (i, chunk) in tmp.chunks(row).enumerate() {
            self.shadow[(y + i) * stride + x * 3..][..row].copy_from_slice(chunk);
        }
        // A destination tile is lossy if any source pixel landing in it was.
        let t = self.tile as i32;
        let cols = self.cols as i32;
        let old = self.lossy.clone();
        let old_drift = self.drift.clone();
        let (dx0, dy0) = (x as i32, y as i32);
        let (dx1, dy1) = (dx0 + src.w as i32, dy0 + src.h as i32);
        for tr in dy0 / t..(dy1 + t - 1) / t {
            for tc in dx0 / t..(dx1 + t - 1) / t {
                let (sx0, sy0) = ((tc * t).max(dx0) - dx, (tr * t).max(dy0) - dy);
                let (sx1, sy1) = (((tc + 1) * t).min(dx1) - dx, ((tr + 1) * t).min(dy1) - dy);
                let (mut l, mut d) = (false, 0u8);
                for sr in sy0 / t..(sy1 + t - 1) / t {
                    for sc in sx0 / t..(sx1 + t - 1) / t {
                        l |= old[(sr * cols + sc) as usize];
                        d = d.max(old_drift[(sr * cols + sc) as usize]);
                    }
                }
                self.lossy[(tr * cols + tc) as usize] = l;
                self.drift[(tr * cols + tc) as usize] = d;
            }
        }
    }

    /// A cluster's tile box in pixels, grown to multiples of 128 px (or the
    /// full dimension) so few distinct encoder sizes are used.
    fn snap_box(&self, b: [u32; 4]) -> Rect {
        let t = self.tile;
        let (x, w) = snap(b[0] * t, (b[2] * t).min(self.width), self.width);
        let (y, h) = snap(b[1] * t, (b[3] * t).min(self.height), self.height);
        Rect { x, y, w, h }
    }

    /// Tile mask for a PyroWave rect: one bit per stream tile it overlaps.
    fn mask(&self, r: Rect, pick: impl Fn(usize) -> bool) -> Vec<u8> {
        let t = self.tile;
        let (c0, r0) = (r.x / t, r.y / t);
        let (c1, r1) = (
            (r.x + r.w).div_ceil(t).min(self.cols),
            (r.y + r.h).div_ceil(t).min(self.rows),
        );
        let n = ((c1 - c0) * (r1 - r0)) as usize;
        let mut m = vec![0u8; n.div_ceil(8)];
        let mut bit = 0;
        for row in r0..r1 {
            for col in c0..c1 {
                if pick((row * self.cols + col) as usize) {
                    m[bit / 8] |= 1 << (bit % 8);
                }
                bit += 1;
            }
        }
        m
    }

    fn encode_pyro(
        &mut self,
        gpu: Option<GpuFrame>,
        r: Rect,
        max_bytes: usize,
        mask: Vec<u8>,
    ) -> anyhow::Result<Update> {
        let chroma = (self.pyro_chroma == pyrowave::CHROMA_444) as u8;
        // Straight from the captured GPU image when possible: no CPU colour
        // conversion, no upload. (The region holds the same pixels as the
        // shadow: changed tiles were just copied into it from this frame.)
        if let Some(g) = gpu
            && !self.gpu_pyro_failed
        {
            let img = pyrowave::DmabufImage {
                key: (g.generation, g.index),
                fd: g.fd,
                width: g.width,
                height: g.height,
                offset: g.offset,
                stride: g.stride,
                modifier: g.modifier,
                usage: crate::gpucapture::CAPTURE_IMAGE_USAGE,
            };
            let crop = pyrowave::Rect2D {
                x: r.x as i32,
                y: r.y as i32,
                width: r.w,
                height: r.h,
            };
            match self
                .pyro
                .as_mut()
                .unwrap()
                .encode_dmabuf(&img, crop, self.pyro_chroma, max_bytes)
            {
                Ok(packets) => {
                    return Ok(Update::Pyro {
                        rect: r,
                        chroma,
                        packets,
                        mask,
                    });
                }
                Err(e) => {
                    log::warn!(
                        "GPU PyroWave encode failed ({e:#}); converting on the CPU from now on"
                    );
                    self.gpu_pyro_failed = true;
                }
            }
        }
        let mut planes = Planes::new(r.w as usize, r.h as usize, self.pyro_chroma);
        let stride = self.width as usize * 3;
        let src = &self.shadow[(r.y as usize * stride + r.x as usize * 3)..];
        pyrowave::rgb_to_planes(src, stride, &mut planes);
        let packets = self.pyro.as_mut().unwrap().encode(&mut planes, max_bytes)?;
        Ok(Update::Pyro {
            rect: r,
            chroma: (self.pyro_chroma == pyrowave::CHROMA_444) as u8,
            packets,
            mask,
        })
    }
}

/// Sum of absolute differences of `a` and `b`, or None once past `limit`
/// (checked every 8 pixels, so most wrong offsets stop early).
/// One lossless TILE for `r`, packed densely if the device can take it.
fn pack_rect(shadow: &[u8], width: u32, pack: Packer, r: Rect) -> Update {
    let mut raw = Vec::with_capacity((r.w * r.h * 3) as usize);
    for yy in r.y..r.y + r.h {
        let o = ((yy * width + r.x) * 3) as usize;
        raw.extend_from_slice(&shadow[o..o + (r.w * 3) as usize]);
    }
    let (encoding, format, data) = if pack.any() {
        pack.pack(&raw)
    } else {
        (ENC_LZ4, FMT_RGB888, lz4_flex::block::compress(&raw))
    };
    Update::Tile {
        hdr: TileHeader {
            x: r.x as u16,
            y: r.y as u16,
            w: r.w as u16,
            h: r.h as u16,
            encoding,
            format,
            raw_len: raw.len() as u32,
        },
        data,
    }
}

fn sad_within(a: &[u8], b: &[u8], limit: u32) -> Option<u32> {
    let mut s = 0u32;
    for (x, y) in a.chunks(24).zip(b.chunks(24)) {
        s += x
            .iter()
            .zip(y)
            .map(|(p, q)| p.abs_diff(*q) as u32)
            .sum::<u32>();
        if s > limit {
            return None;
        }
    }
    Some(s)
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
            for (s, d) in src
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<3>().0)
            {
                *d = [s[2], s[1], s[0]];
            }
        }
        PixelFormat::Rgbx => {
            for (s, d) in src
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<3>().0)
            {
                *d = [s[0], s[1], s[2]];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(data: &[u8], w: u32, h: u32, damage: Vec<Rect>) -> Frame<'_> {
        Frame {
            width: w,
            height: h,
            stride: w * 4,
            format: PixelFormat::Bgrx,
            data,
            damage,
            gpu: None,
            time_us: 0,
        }
    }

    fn tiles(enc: &Encoder, on: &[(u32, u32)]) -> Vec<bool> {
        let mut t = vec![false; (enc.cols * enc.rows) as usize];
        for (c, r) in on {
            t[(r * enc.cols + c) as usize] = true;
        }
        t
    }

    #[test]
    fn clusters_group_nearby_and_split_distant() {
        let enc = Encoder::new(2200, 1440, 64, None, true); // 35x23 tiles
        // Two blobs far apart, one with a 1-tile gap inside.
        let t = tiles(&enc, &[(1, 1), (2, 1), (4, 1), (30, 20), (31, 20)]);
        let (label, boxes) = enc.clusters(&t);
        assert_eq!(boxes.len(), 2);
        assert_eq!(
            label[(enc.cols + 1) as usize],
            label[(enc.cols + 4) as usize]
        );
        assert_ne!(
            label[(enc.cols + 1) as usize],
            label[(20 * enc.cols + 30) as usize]
        );
        assert_eq!(label[0], u16::MAX);
        // Many scattered tiles collapse to at most MAX_CLUSTERS.
        let pts: Vec<(u32, u32)> = (0..8).map(|i| (i * 4, (i * 3) % 23)).collect();
        let (label, boxes) = enc.clusters(&tiles(&enc, &pts));
        assert!(boxes.len() <= MAX_CLUSTERS);
        for (c, r) in pts {
            assert!((label[(r * enc.cols + c) as usize] as usize) < boxes.len());
        }
    }

    fn r(x: u32, y: u32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }

    #[test]
    fn split_rect_cuts_the_long_side_at_128px_steps() {
        let (a, b) = split_rect(r(0, 0, 2200, 1440), 0.6).unwrap();
        // 0.6 → 0.625 of 2200 = 1375 → 1408 (11 × 128).
        assert_eq!((a.x, a.w, a.h), (0, 1408, 1440));
        assert_eq!((b.x, b.w, b.h), (1408, 792, 1440));
        let (a, b) = split_rect(r(256, 128, 512, 1024), 0.5).unwrap();
        assert_eq!((a.y, a.h, a.w), (128, 512, 512));
        assert_eq!((b.y, b.h), (640, 512));
        // Both bands keep at least 128 px.
        let (a, b) = split_rect(r(0, 0, 256, 128), 0.75).unwrap();
        assert_eq!((a.w, b.w), (128, 128));
        assert!(split_rect(r(0, 0, 128, 128), 0.5).is_none());
    }

    #[test]
    fn striped_pyro_regions_are_capped_and_split_per_link() {
        let big = r(0, 0, 2048, 1024);
        let small = r(0, 1024, 256, 256);
        // Not striping: shares unchanged.
        let j = plan_pyro([(0, big, 600_000), (1, small, 40_000)].into_iter(), None);
        assert_eq!(j, vec![(0, big, 600_000), (1, small, 40_000)]);
        // Striping, no split: the big one is capped at one link's capacity.
        let cap = Pieces {
            max_bytes: 380_000,
            split: None,
        };
        let j = plan_pyro(
            [(0, big, 600_000), (1, small, 40_000)].into_iter(),
            Some(cap),
        );
        assert_eq!(j, vec![(0, big, 380_000), (1, small, 40_000)]);
        // Split: two bands of cluster 0 by the USB share, each within the cap.
        let split = Pieces {
            split: Some(0.6),
            ..cap
        };
        let j = plan_pyro(
            [(0, big, 600_000), (1, small, 40_000)].into_iter(),
            Some(split),
        );
        assert_eq!(j.len(), 3);
        assert_eq!((j[0].0, j[0].1.w, j[0].2), (0, 1280, 375_000));
        assert_eq!(
            (j[1].0, j[1].1.x, j[1].1.w, j[1].2),
            (0, 1280, 768, 225_000)
        );
        assert_eq!(j[2], (1, small, 40_000));
    }

    #[test]
    fn mask_marks_only_picked_tiles() {
        let enc = Encoder::new(2200, 1440, 64, None, true);
        let t = tiles(&enc, &[(2, 1), (3, 2)]);
        let r = enc.snap_box([2, 1, 4, 3]); // 128x128 at (128, 64)
        assert_eq!((r.x, r.y, r.w, r.h), (128, 64, 128, 128));
        let m = enc.mask(r, |i| t[i]);
        // 2x2 tiles: (2,1)=bit0, (3,1)=bit1, (2,2)=bit2, (3,2)=bit3.
        assert_eq!(m, vec![0b1001]);
    }

    /// Apply updates like a device would (lossless tiles and COPY only).
    fn apply(fb: &mut [u8], w: u32, u: &[Update]) {
        let stride = w as usize * 3;
        for u in u {
            match u {
                Update::Tile { hdr, data } => {
                    let raw =
                        crate::pack::unpack(hdr.encoding, hdr.format, data, hdr.raw_len as usize)
                            .unwrap();
                    for (i, row) in raw.chunks(hdr.w as usize * 3).enumerate() {
                        fb[(hdr.y as usize + i) * stride + hdr.x as usize * 3..][..row.len()]
                            .copy_from_slice(row);
                    }
                }
                Update::Copy { src, dx, dy } => {
                    let row = src.w as usize * 3;
                    let tmp: Vec<u8> = (src.y..src.y + src.h)
                        .flat_map(|y| {
                            fb[y as usize * stride + src.x as usize * 3..][..row].to_vec()
                        })
                        .collect();
                    let (x, y) = ((src.x as i32 + dx) as usize, (src.y as i32 + dy) as usize);
                    for (i, r) in tmp.chunks(row).enumerate() {
                        fb[(y + i) * stride + x * 3..][..row].copy_from_slice(r);
                    }
                }
                Update::Half { hdr, data } => {
                    let half =
                        crate::pack::unpack(hdr.encoding, hdr.format, data, hdr.raw_len as usize)
                            .unwrap();
                    let px = half::upscale(hdr, &half);
                    for (i, row) in px.chunks(hdr.w as usize * 3).enumerate() {
                        fb[(hdr.y as usize + i) * stride + hdr.x as usize * 3..][..row.len()]
                            .copy_from_slice(row);
                    }
                }
                Update::Pyro { .. } => panic!("unexpected lossy update"),
            }
        }
    }

    fn tier(cost: usize, big: bool, moving: bool) -> TierIn {
        TierIn { cost, big, moving }
    }

    /// (half-res, PyroWave, rest) of [`choose_tiers`].
    fn ct(
        c: &[TierIn],
        budget: usize,
        pyro: bool,
        alt: impl FnMut(usize, Alt) -> Option<usize>,
    ) -> (Vec<usize>, Vec<usize>, usize) {
        let t = choose_tiers(c, budget, pyro, alt);
        (t.half, t.pyro, t.rest)
    }

    #[test]
    fn dense_lossless_comes_before_half_res() {
        let c = [tier(300_000, true, false), tier(90_000, false, false)];
        // Dense packing makes it fit: no lossy tier at all (the small
        // cluster goes dense too, the dialog alone isn't enough).
        let t = choose_tiers(&c, 200_000, true, |k, a| match a {
            Alt::Dense => Some(c[k].cost / 2),
            Alt::Half => panic!("fits densely"),
        });
        assert_eq!(t.dense, vec![0, 1]);
        assert!(t.half.is_empty() && t.pyro.is_empty());
        assert_eq!(t.rest, 150_000 + 45_000);
        // Dense isn't enough: the dialog goes half-res (from its dense size).
        let t = choose_tiers(&c, 100_000, true, |k, a| match a {
            Alt::Dense => Some(c[k].cost * 2 / 3),
            Alt::Half => Some(c[k].cost / 4),
        });
        assert_eq!((t.dense, t.half, t.pyro), (vec![1], vec![0], vec![]));
        assert_eq!(t.rest, 75_000 + 60_000);
        // Moving content still goes straight to PyroWave.
        let c = [tier(300_000, true, true)];
        let t = choose_tiers(&c, 200_000, true, |_, _| panic!("motion"));
        assert_eq!(t.pyro, vec![0]);
    }

    #[test]
    fn tiers_full_then_half_then_pyrowave() {
        // Fits: nothing steps down.
        let c = [tier(100, true, false), tier(50, true, true)];
        assert_eq!(
            ct(&c, 200, true, |_, a| (a == Alt::Half).then_some(10)),
            (vec![], vec![], 150)
        );
        // A fresh dialog over budget goes half-res, even with PyroWave.
        let c = [tier(300_000, true, false)];
        assert_eq!(
            ct(&c, 200_000, true, |_, a| (a == Alt::Half)
                .then_some(120_000)),
            (vec![0], vec![], 120_000)
        );
        // Moving content goes PyroWave, and is never made half-res first.
        let c = [tier(300_000, true, true)];
        let (h, p, rest) = ct(&c, 200_000, true, |_, a| {
            assert_eq!(a, Alt::Dense, "no half-res for motion");
            None
        });
        assert_eq!((h, p, rest), (vec![], vec![0], 0));
        // Without PyroWave, moving content goes half-res too.
        assert_eq!(
            ct(&c, 200_000, false, |_, a| (a == Alt::Half)
                .then_some(120_000)),
            (vec![0], vec![], 120_000)
        );
        // Half-res still far over budget (> HALF_SLACK) → PyroWave after all;
        // within the slack it stays half-res.
        let c = [tier(1_000_000, true, false)];
        assert_eq!(
            ct(&c, 200_000, true, |_, a| (a == Alt::Half)
                .then_some(400_000))
            .1,
            vec![0]
        );
        assert_eq!(
            ct(&c, 200_000, true, |_, a| (a == Alt::Half)
                .then_some(290_000))
            .0,
            vec![0]
        );
        // Half-res that doesn't save anything isn't used; small clusters stay.
        let c = [tier(300_000, true, false), tier(5_000, false, false)];
        assert_eq!(
            ct(&c, 200_000, true, |_, a| (a == Alt::Half)
                .then_some(400_000)),
            (vec![], vec![0], 5_000)
        );
        // Moving content steps down first: if that's enough, the fresh
        // clusters stay full-res; if not, the costliest fresh one goes
        // half-res and the rest stays full-res.
        let c = [
            tier(150_000, true, false),
            tier(250_000, true, true),
            tier(40_000, true, false),
        ];
        let (h, p, _) = ct(&c, 220_000, true, |k, a| {
            (a == Alt::Half).then_some(c[k].cost / 3)
        });
        assert_eq!((h, p), (vec![], vec![1]));
        let (h, p, _) = ct(&c, 120_000, true, |k, a| {
            (a == Alt::Half).then_some(c[k].cost / 3)
        });
        assert_eq!((h, p), (vec![0], vec![1]));
    }

    /// A UI-like picture: flat panels with fine high-contrast detail.
    fn dialog_px(x: u32, y: u32) -> u8 {
        if (x / 7 + y / 11).is_multiple_of(5) && !x.is_multiple_of(3) && y % 4 != 1 {
            30
        } else if y % 64 < 2 {
            180
        } else {
            236
        }
    }

    #[test]
    fn big_fresh_change_goes_half_res_then_refines_exactly() {
        let (w, h) = (640u32, 448u32);
        let mut enc = Encoder::new(w, h, 64, None, true);
        enc.set_half(true);
        let mut img = vec![255u8; (w * h * 4) as usize];
        let mut fb = vec![0u8; (w * h * 3) as usize];
        let (u, ..) = enc.encode(&frame(&img, w, h, vec![]), usize::MAX);
        apply(&mut fb, w, &u);
        // A dialog opens in the middle.
        let d = Rect {
            x: 64,
            y: 64,
            w: 448,
            h: 320,
        };
        for y in d.y..d.y + d.h {
            for x in d.x..d.x + d.w {
                let v = dialog_px(x, y);
                img[((y * w + x) * 4) as usize..][..3].copy_from_slice(&[v, v, v]);
            }
        }
        let (u, _, st) = enc.encode(&frame(&img, w, h, vec![d]), 8_000);
        assert!(st.half_bytes > 0, "{st:?}");
        assert_eq!(st.pyro_bytes, 0);
        let halves: Vec<&HalfHeader> = u
            .iter()
            .filter_map(|u| match u {
                Update::Half { hdr, .. } => Some(hdr),
                _ => None,
            })
            .collect();
        assert!(!halves.is_empty());
        for hdr in &halves {
            assert!(hdr.valid(w, h), "{hdr:?}");
        }
        assert_eq!(enc.lossy_tiles(), 7 * 5);
        apply(&mut fb, w, &u);
        // Close to the picture already (it's a 2x upscale), exact once refined.
        let shadow = enc.shadow().to_vec();
        let err: u64 = fb
            .iter()
            .zip(&shadow)
            .map(|(a, b)| a.abs_diff(*b) as u64)
            .sum();
        assert!(err > 0);
        assert!((err as f64 / fb.len() as f64) < 30.0);
        let r = enc.idle_refinement(usize::MAX);
        assert!(r.iter().all(|u| matches!(u, Update::Tile { .. })));
        apply(&mut fb, w, &r);
        assert_eq!(enc.lossy_tiles(), 0);
        assert!(fb == shadow, "refinement leaves the exact picture");
    }

    const ALL_PACKING: Packer = Packer {
        zstd: true,
        gdiff: true,
    };

    /// A gray dialog at `d` with a noisy picture (a canvas preview) in its
    /// right part from column `pic_x`.
    fn dialog_with_picture(img: &mut [u8], w: u32, d: Rect, pic_x: u32) {
        for y in d.y..d.y + d.h {
            for x in d.x..d.x + d.w {
                let px = if x >= pic_x {
                    // A painting: smooth colour with grain.
                    let mut z = (x as u64) << 32 | y as u64;
                    z = (z ^ (z >> 31)).wrapping_mul(0x9e3779b97f4a7c15);
                    z ^= z >> 29;
                    let g = (z % 24) as u8;
                    let base = ((x / 3 + y / 2) % 200) as u8;
                    [base + g, base / 2 + g, 230 - base + g]
                } else {
                    let v = dialog_px(x, y);
                    [v, v, v]
                };
                img[((y * w + x) * 4) as usize..][..3].copy_from_slice(&px);
            }
        }
    }

    #[test]
    fn dense_packing_keeps_a_dialog_lossless() {
        let (w, h) = (640u32, 448u32);
        let d = Rect {
            x: 64,
            y: 64,
            w: 448,
            h: 320,
        };
        let run = |pack: Packer, budget: usize| {
            let mut enc = Encoder::new(w, h, 64, None, true);
            enc.set_half(true);
            enc.set_pack(pack);
            let mut img = vec![255u8; (w * h * 4) as usize];
            let mut fb = vec![0u8; (w * h * 3) as usize];
            let (u, ..) = enc.encode(&frame(&img, w, h, vec![]), usize::MAX);
            apply(&mut fb, w, &u);
            dialog_with_picture(&mut img, w, d, u32::MAX);
            let (u, _, st) = enc.encode(&frame(&img, w, h, vec![d]), budget);
            apply(&mut fb, w, &u);
            (st, enc.lossy_tiles(), fb == enc.shadow())
        };
        let (plain, ..) = run(Packer::default(), usize::MAX);
        let (dense, ..) = run(ALL_PACKING, plain.lossless_bytes - 1);
        assert!(dense.half_bytes == 0 && dense.lossless_bytes * 2 < plain.lossless_bytes);
        // A budget plain LZ4 doesn't fit but dense packing does: the
        // dialog arrives exact, with no half-res step.
        let budget = (plain.lossless_bytes + dense.lossless_bytes) / 2;
        let (st, lossy, exact) = run(ALL_PACKING, budget);
        assert_eq!((st.half_bytes, lossy), (0, 0), "{st:?}");
        assert!(exact);
        // Without packing the same budget takes the half-res step.
        let (st, lossy, exact) = run(Packer::default(), budget);
        assert!(st.half_bytes > 0 && lossy > 0 && !exact, "{st:?}");
    }

    #[test]
    fn text_blocks_of_a_half_res_change_go_back_to_full_res() {
        let (w, h) = (640u32, 448u32);
        let d = Rect {
            x: 64,
            y: 64,
            w: 512,
            h: 320,
        };
        let pic_x = 64 + 320; // columns 6..9 of the tile grid: picture
        let mut enc = Encoder::new(w, h, 64, None, true);
        enc.set_half(true);
        enc.set_pack(ALL_PACKING);
        let mut img = vec![255u8; (w * h * 4) as usize];
        let mut fb = vec![0u8; (w * h * 3) as usize];
        let (u, ..) = enc.encode(&frame(&img, w, h, vec![]), usize::MAX);
        apply(&mut fb, w, &u);
        dialog_with_picture(&mut img, w, d, pic_x);
        // Over budget even densely packed (the picture costs most), but
        // half-res leaves room to spare.
        let budget = 26_000;
        let (u, _, st) = enc.encode(&frame(&img, w, h, vec![d]), budget);
        assert!(st.half_bytes > 0 && st.lossless_bytes > 0, "{st:?}");
        let used: usize = u.iter().map(|u| u.wire_len()).sum();
        assert!(used <= budget, "{used} > {budget}");
        // Text tiles are exact; picture tiles went half-res.
        apply(&mut fb, w, &u);
        let shadow = enc.shadow().to_vec();
        let tile_exact = |c: u32, r: u32| {
            (r * 64..r * 64 + 64).all(|y| {
                let o = ((y * w + c * 64) * 3) as usize;
                fb[o..o + 64 * 3] == shadow[o..o + 64 * 3]
            })
        };
        let (mut text_exact, mut pic_exact) = (0, 0);
        for r in 1..6 {
            for c in 1..9 {
                if c < 6 {
                    text_exact += tile_exact(c, r) as u32;
                } else {
                    pic_exact += tile_exact(c, r) as u32;
                }
            }
        }
        // Columns 1-4 are whole text blocks; column 5 shares a block with
        // the picture.
        assert!(text_exact >= 20, "{text_exact} of 25 text tiles exact");
        assert_eq!(pic_exact, 0);
        // Refinement makes the rest exact.
        let r = enc.idle_refinement(usize::MAX);
        apply(&mut fb, w, &r);
        assert_eq!(enc.lossy_tiles(), 0);
        assert!(fb == enc.shadow());
    }

    /// However tight the budget, text tiles of a change go lossless first
    /// and only the picture next to them steps down; packed or not.
    #[test]
    fn text_goes_lossless_first_when_the_picture_is_over_budget() {
        let (w, h) = (640u32, 448u32);
        let d = Rect {
            x: 64,
            y: 64,
            w: 512,
            h: 320,
        };
        for pack in [Packer::default(), ALL_PACKING] {
            let mut enc = Encoder::new(w, h, 64, None, true);
            enc.set_half(true);
            enc.set_pack(pack);
            let mut img = vec![255u8; (w * h * 4) as usize];
            let mut fb = vec![0u8; (w * h * 3) as usize];
            let (u, ..) = enc.encode(&frame(&img, w, h, vec![]), usize::MAX);
            apply(&mut fb, w, &u);
            dialog_with_picture(&mut img, w, d, 64 + 320);
            // Room for the text (about 15 KB as LZ4) but far below even the
            // picture's half-res size (about 57 KB).
            let (u, _, st) = enc.encode(&frame(&img, w, h, vec![d]), 20_000);
            assert!(st.text_bytes > 0 && st.half_bytes > 0, "{pack:?} {st:?}");
            apply(&mut fb, w, &u);
            let shadow = enc.shadow().to_vec();
            for r in 1..6u32 {
                for c in 1..9u32 {
                    let exact = (r * 64..r * 64 + 64).all(|y| {
                        let o = ((y * w + c * 64) * 3) as usize;
                        fb[o..o + 64 * 3] == shadow[o..o + 64 * 3]
                    });
                    assert_eq!(exact, c < 6, "{pack:?} tile {c},{r}");
                }
            }
            assert_eq!(enc.lossy_tiles(), 5 * 3);
            let r = enc.idle_refinement(usize::MAX);
            apply(&mut fb, w, &r);
            assert!(fb == enc.shadow());
        }
    }

    /// Striped frames (§8.3): half-res works the same with `pieces` set, and
    /// a half-res part that missed its deadline (marked lost by the session)
    /// is re-sent whole, at once, then refined to the exact picture.
    #[test]
    fn striped_half_res_part_lost_is_resent_whole() {
        let (w, h) = (640u32, 448u32);
        let mut enc = Encoder::new(w, h, 64, None, true);
        enc.set_half(true);
        let mut img = vec![255u8; (w * h * 4) as usize];
        let mut fb = vec![0u8; (w * h * 3) as usize];
        let (u, ..) = enc.encode(&frame(&img, w, h, vec![]), usize::MAX);
        apply(&mut fb, w, &u);
        for (i, p) in img.chunks_mut(4).enumerate() {
            let v = dialog_px(i as u32 % w, i as u32 / w);
            p[..3].copy_from_slice(&[v, v, v]);
        }
        enc.pieces = Some(Pieces {
            max_bytes: 6_000,
            split: Some(0.5),
        });
        let all = Rect { x: 0, y: 0, w, h };
        let (u, _, st) = enc.encode(&frame(&img, w, h, vec![all]), 12_000);
        assert!(st.half_bytes > 0 && st.pyro_bytes == 0, "{st:?}");
        // Say the Wi-Fi part was the first half-res block: it never arrived,
        // so the device keeps the old picture there.
        let lost = match u.iter().find(|u| matches!(u, Update::Half { .. })) {
            Some(Update::Half { hdr, .. }) => hdr.rect(),
            _ => unreachable!(),
        };
        let arrived: Vec<Update> = u
            .into_iter()
            .filter(|u| !matches!(u, Update::Half { hdr, .. } if hdr.rect() == lost))
            .collect();
        apply(&mut fb, w, &arrived);
        enc.mark_lost(&lost);
        assert!(enc.has_lost());
        // Not trickled out as refinement: one update set covering it all.
        let refine = enc.idle_refinement(usize::MAX);
        apply(&mut fb, w, &refine);
        assert!(refine.iter().all(|u| {
            let r = match u {
                Update::Tile { hdr, .. } => Rect {
                    x: hdr.x as u32,
                    y: hdr.y as u32,
                    w: 1,
                    h: 1,
                },
                _ => unreachable!(),
            };
            !(r.x >= lost.x && r.x < lost.x + lost.w && r.y >= lost.y && r.y < lost.y + lost.h)
        }));
        let (r, st) = enc.resend_lost(12_000);
        assert!(st.changed_tiles > 0);
        // All of it at once (half-res or, now that it's small, full-res).
        let covered = |x: u32, y: u32| {
            r.iter().any(|u| {
                let q = match u {
                    Update::Half { hdr, .. } => hdr.rect(),
                    Update::Tile { hdr, .. } => Rect {
                        x: hdr.x as u32,
                        y: hdr.y as u32,
                        w: hdr.w as u32,
                        h: hdr.h as u32,
                    },
                    _ => return false,
                };
                x >= q.x && y >= q.y && x < q.x + q.w && y < q.y + q.h
            })
        };
        assert!(
            (lost.y..lost.y + lost.h)
                .step_by(64)
                .all(|y| (lost.x..lost.x + lost.w).step_by(64).all(|x| covered(x, y)))
        );
        apply(&mut fb, w, &r);
        apply(&mut fb, w, &enc.idle_refinement(usize::MAX));
        assert_eq!(enc.lossy_tiles(), 0);
        assert!(fb == enc.shadow(), "exact after re-send and refinement");
    }

    #[test]
    fn half_res_needs_the_device() {
        let (w, h) = (640u32, 448u32);
        let mut enc = Encoder::new(w, h, 64, None, true);
        let mut img = vec![255u8; (w * h * 4) as usize];
        enc.encode(&frame(&img, w, h, vec![]), usize::MAX);
        for (i, p) in img.chunks_mut(4).enumerate() {
            let v = dialog_px(i as u32 % w, i as u32 / w);
            p[..3].copy_from_slice(&[v, v, v]);
        }
        let (u, _, st) = enc.encode(&frame(&img, w, h, vec![Rect { x: 0, y: 0, w, h }]), 8_000);
        assert!(st.changed_tiles > 0);
        assert_eq!(st.half_bytes, 0);
        assert!(u.iter().all(|u| matches!(u, Update::Tile { .. })));
    }

    fn noise(x: u32, y: u32) -> u8 {
        (x.wrapping_mul(2654435761)
            .wrapping_add(y.wrapping_mul(40503))
            >> 13) as u8
    }

    #[test]
    fn pan_is_sent_as_copy_and_stays_exact() {
        // A "canvas" of detailed content in a detailed static UI.
        pan_case(
            1024,
            768,
            Rect {
                x: 128,
                y: 64,
                w: 768,
                h: 640,
            },
            37,
            -21,
        );
        // Smaller canvas: the revealed strip is a bigger share of what changed.
        pan_case(
            1024,
            768,
            Rect {
                x: 192,
                y: 128,
                w: 640,
                h: 512,
            },
            19,
            11,
        );
    }

    fn pan_case(w: u32, h: u32, canvas: Rect, sx: i32, sy: i32) {
        let draw = |ox: i32, oy: i32| {
            // Static, detailed "UI" around the canvas (like Krita's dockers).
            let mut img: Vec<u8> = (0..w * h * 4)
                .map(|i| noise(i / 4 % w + 5000, i / 4 / w) | 1)
                .collect();
            for y in canvas.y..canvas.y + canvas.h {
                for x in canvas.x..canvas.x + canvas.w {
                    let (cx, cy) = ((x as i32 - ox) as u32, (y as i32 - oy) as u32);
                    let o = ((y * w + x) * 4) as usize;
                    img[o..o + 3].copy_from_slice(&[
                        noise(cx, cy),
                        noise(cy, cx),
                        noise(cx ^ cy, cx),
                    ]);
                }
            }
            img
        };
        let mut enc = Encoder::new(w, h, 64, None, true);
        let mut fb = vec![0u8; (w * h * 3) as usize];
        let a = draw(0, 0);
        let (u, _, _) = enc.encode(&frame(&a, w, h, vec![]), usize::MAX);
        apply(&mut fb, w, &u);
        let b = draw(sx, sy);
        // The compositor damages the whole window, UI included.
        let (u, _, st) = enc.encode(
            &frame(&b, w, h, vec![Rect { x: 0, y: 0, w, h }]),
            usize::MAX,
        );
        match &u[0] {
            Update::Copy { dx, dy, .. } => assert_eq!((*dx, *dy), (sx, sy)),
            _ => panic!("expected a COPY first"),
        }
        assert!(st.copied_px > 400 * 400, "copied {}", st.copied_px);
        apply(&mut fb, w, &u);
        // The device's picture equals the new frame, and far fewer bytes went out.
        for y in 0..h {
            for x in 0..w {
                let (o4, o3) = (((y * w + x) * 4) as usize, ((y * w + x) * 3) as usize);
                assert_eq!(
                    &fb[o3..o3 + 3],
                    &[b[o4 + 2], b[o4 + 1], b[o4]],
                    "pixel {x},{y}"
                );
            }
        }
        assert_eq!(enc.shadow(), &fb[..]);
        let sent: usize = u.iter().map(|u| u.wire_len()).sum();
        assert!(sent < (canvas.w * canvas.h) as usize, "sent {sent}");
    }

    #[test]
    fn subpixel_pan_is_copied_then_refined() {
        // A smooth "canvas" drawn at a fractional offset, as Krita renders a
        // rotated or zoomed canvas panned by touch: nothing matches exactly.
        let (w, h) = (1024u32, 768u32);
        let canvas = Rect {
            x: 128,
            y: 64,
            w: 768,
            h: 640,
        };
        let draw = |ox: f32, oy: f32| {
            let mut img: Vec<u8> = (0..w * h * 4)
                .map(|i| noise(i / 4 % w + 5000, i / 4 / w) | 1)
                .collect();
            for y in canvas.y..canvas.y + canvas.h {
                for x in canvas.x..canvas.x + canvas.w {
                    let (cx, cy) = (x as f32 - ox, y as f32 - oy);
                    let v = |a: f32, b: f32| {
                        (128.0 + 110.0 * (a / 11.0).sin() * (b / 13.0).cos()) as u8
                    };
                    let o = ((y * w + x) * 4) as usize;
                    img[o..o + 3].copy_from_slice(&[v(cx, cy), v(cy, cx), v(cx + cy, cx - cy)]);
                }
            }
            img
        };
        let mut enc = Encoder::new(w, h, 64, None, true);
        let mut fb = vec![0u8; (w * h * 3) as usize];
        let a = draw(0.0, 0.0);
        let (u, _, _) = enc.encode(&frame(&a, w, h, vec![]), usize::MAX);
        apply(&mut fb, w, &u);
        let all = vec![Rect { x: 0, y: 0, w, h }];
        let b = draw(23.4, -9.6);
        let (u, _, st) = enc.encode(&frame(&b, w, h, all.clone()), usize::MAX);
        match &u[0] {
            Update::Copy { dx, dy, .. } => assert_eq!((*dx, *dy), (23, -10)),
            _ => panic!("expected a COPY first"),
        }
        assert!(st.copied_px > 400 * 400, "copied {}", st.copied_px);
        let sent: usize = u.iter().map(|u| u.wire_len()).sum();
        assert!(sent < (canvas.w * canvas.h) as usize, "sent {sent}");
        assert!(enc.lossy_tiles() > 50, "lossy {}", enc.lossy_tiles());
        apply(&mut fb, w, &u);
        // Still: refinement brings the device to the exact picture.
        for _ in 0..3 {
            let (u, _, _) = enc.encode(&frame(&b, w, h, vec![]), usize::MAX);
            apply(&mut fb, w, &u);
        }
        assert_eq!(enc.lossy_tiles(), 0);
        assert_eq!(enc.shadow(), &fb[..]);
    }

    #[test]
    fn near_match_copies_stop_after_max_drift() {
        let mut enc = Encoder::new(256, 256, 64, None, true);
        enc.drift.iter_mut().for_each(|d| *d = MAX_DRIFT);
        let f = vec![7u8; 256 * 256 * 4];
        let fr = frame(&f, 256, 256, vec![]);
        // Every tile's source has drifted as far as allowed: no near matches.
        if let Some((_, near)) = enc.verify_shift(
            &fr,
            Rect {
                x: 0,
                y: 0,
                w: 256,
                h: 256,
            },
            64,
            0,
        ) {
            assert!(near.is_empty());
        }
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
        let (u, _, _) = enc.encode(
            &frame(&img, w, h, vec![Rect { x: 0, y: 0, w, h }]),
            usize::MAX,
        );
        assert!(u.is_empty());
    }

    #[test]
    fn unconfirmed_areas_are_resent_losslessly() {
        let (w, h) = (200u32, 130u32);
        let img = vec![7u8; (w * h * 4) as usize];
        let mut enc = Encoder::new(w, h, 64, None, true);
        enc.encode(&frame(&img, w, h, vec![]), usize::MAX);
        assert_eq!(enc.lossy_tiles(), 0);
        // Lost with a link: (70,10) 60x60 touches tiles (1,0),(2,0),(1,1),(2,1).
        enc.mark_unconfirmed(&Rect {
            x: 70,
            y: 10,
            w: 60,
            h: 60,
        });
        assert_eq!(enc.lossy_tiles(), 4);
        // Refined right away (no settling wait), from the host's copy.
        let u = enc.refinement(usize::MAX);
        assert_eq!(u.len(), 2); // one run per tile row
        assert_eq!(enc.lossy_tiles(), 0);
        // Out of range is ignored.
        enc.mark_unconfirmed(&Rect {
            x: 500,
            y: 0,
            w: 10,
            h: 10,
        });
        assert_eq!(enc.lossy_tiles(), 0);
    }

    #[test]
    fn lost_areas_are_resent_whole_not_refined() {
        let (w, h) = (200u32, 130u32);
        let img = vec![7u8; (w * h * 4) as usize];
        let mut enc = Encoder::new(w, h, 64, None, true);
        enc.encode(&frame(&img, w, h, vec![]), usize::MAX);
        // A striped part for (70,10) 60x60 never arrived: tiles (1,0),(2,0),(1,1),(2,1).
        let lost = Rect {
            x: 70,
            y: 10,
            w: 60,
            h: 60,
        };
        enc.mark_lost(&lost);
        assert!(enc.has_lost());
        // Not trickled out as refinement (over Wi-Fi, a run at a time)...
        assert!(enc.refinement(usize::MAX).is_empty());
        // ...but sent in one go.
        let (u, st) = enc.resend_lost(usize::MAX);
        assert_eq!(st.changed_tiles, 4);
        assert_eq!(u.len(), 2); // one run per tile row
        assert!(!enc.has_lost());
        assert_eq!(enc.lossy_tiles(), 0);
        // With a new capture, lost areas go with that frame instead.
        enc.mark_lost(&lost);
        let (u, _, st) = enc.encode(&frame(&img, w, h, vec![]), usize::MAX);
        assert_eq!(st.changed_tiles, 4);
        assert_eq!(u.len(), 2);
        assert!(!enc.has_lost());
        assert_eq!(enc.lossy_tiles(), 0);
    }

    #[test]
    fn refinement_stops_at_the_budget() {
        let (w, h) = (640u32, 640u32);
        let img = vec![0u8; (w * h * 4) as usize];
        let mut enc = Encoder::new(w, h, 64, None, true);
        enc.encode(&frame(&img, w, h, vec![]), usize::MAX);
        enc.mark_unconfirmed(&Rect { x: 0, y: 0, w, h });
        let one = enc.refinement(1);
        assert_eq!(one.len(), 1);
        assert_eq!(enc.lossy_tiles(), 100 - 8); // one 8-tile run refined
        let rest = enc.refinement(usize::MAX);
        assert!(!rest.is_empty());
        assert_eq!(enc.lossy_tiles(), 0);
    }

    #[test]
    fn idle_refinement_refines_without_a_new_capture() {
        let (w, h) = (200u32, 130u32);
        let img = vec![0u8; (w * h * 4) as usize];
        let mut enc = Encoder::new(w, h, 64, None, true);
        enc.encode(&frame(&img, w, h, vec![]), usize::MAX);
        // Pretend tiles (1,1) and (2,1) were just sent lossy (age 0).
        for c in 1..3 {
            let i = (enc.cols + c) as usize;
            enc.lossy[i] = true;
            enc.age[i] = 0;
        }
        // Not settled yet by frame count, but the screen went still.
        assert!(enc.refinement(usize::MAX).is_empty());
        let u = enc.idle_refinement(usize::MAX);
        assert_eq!(u.len(), 1); // one run of 2 tiles
        assert_eq!(enc.lossy_tiles(), 0);
        assert!(enc.idle_refinement(usize::MAX).is_empty());
    }
}

#[cfg(test)]
mod bench {
    use super::*;
    #[test]
    #[ignore]
    fn shift_search_cost_on_random_frames() {
        let (w, h) = (2200u32, 1440u32);
        let mut enc = Encoder::new(w, h, 64, None, true);
        let mut seed = 1u32;
        let mut rnd = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 24) as u8
        };
        let a: Vec<u8> = (0..w * h * 4).map(|_| rnd()).collect();
        let f = |d: &[u8]| Frame {
            width: w,
            height: h,
            stride: w * 4,
            format: PixelFormat::Bgrx,
            data: d.to_vec().leak(),
            damage: vec![Rect { x: 0, y: 0, w, h }],
            time_us: 0,
            gpu: None,
        };
        enc.encode(&f(&a), usize::MAX);
        let b: Vec<u8> = (0..w * h * 4).map(|_| rnd()).collect();
        let fb = f(&b);
        let t = std::time::Instant::now();
        let r = enc.find_shift(&fb, Rect { x: 0, y: 0, w, h });
        eprintln!(
            "find_shift on unrelated frames: {:?} in {:?}",
            r,
            t.elapsed()
        );
        let t = std::time::Instant::now();
        let r = enc.find_shift_near(&fb, Rect { x: 0, y: 0, w, h });
        eprintln!(
            "find_shift_near on unrelated frames: {:?} in {:?}",
            r,
            t.elapsed()
        );
        // Smooth content (video, gradients): wrong offsets stay under the
        // limit for longer, the worst case for the near search.
        let smooth = |k: f32| -> Vec<u8> {
            (0..w * h * 4)
                .map(|i| {
                    let (x, y) = ((i / 4 % w) as f32, (i / 4 / w) as f32);
                    (128.0 + 100.0 * ((x + k) / 40.0).sin() * ((y * k) / 3000.0).cos()) as u8
                })
                .collect()
        };
        enc.encode(&f(&smooth(1.0)), usize::MAX);
        let fs = f(&smooth(7.0));
        let t = std::time::Instant::now();
        let r = enc.find_shift_near(&fs, Rect { x: 0, y: 0, w, h });
        eprintln!(
            "find_shift_near on smooth frames: {:?} in {:?}",
            r,
            t.elapsed()
        );
    }
}

/// Painting benchmark: `cargo test --release brush_stroke_cost -- --ignored --nocapture`.
#[cfg(test)]
mod brush_bench {
    use super::*;

    fn cpu_us() -> u64 {
        let mut u: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
        let tv = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
        tv(u.ru_utime) + tv(u.ru_stime)
    }

    /// A brush of radius `r` dabbed along a diagonal stroke, one dab per
    /// frame at 90 Hz pacing, over a textured canvas.
    fn stroke(r: u32, frames: u32) -> (f64, f64) {
        let (w, h) = (2200u32, 1440u32);
        // Paper: light, with a faint grain (compresses like a real canvas).
        let mut img: Vec<u8> = (0..w * h * 4)
            .map(|i| 232 + (i.wrapping_mul(2654435761) >> 29) as u8)
            .collect();
        let mut enc = Encoder::new(w, h, 64, None, true);
        let f = |d: &[u8], damage| Frame {
            width: w,
            height: h,
            stride: w * 4,
            format: PixelFormat::Bgrx,
            data: unsafe { std::slice::from_raw_parts(d.as_ptr(), d.len()) },
            damage,
            time_us: 0,
            gpu: None,
        };
        enc.encode(&f(&img, vec![]), usize::MAX);
        let (mut wall, mut cpu) = (0u64, 0u64);
        for k in 0..frames {
            let cx = 300 + k * 1600 / frames;
            let cy = 300 + k * 800 / frames;
            let (x0, y0) = (cx - r, cy - r);
            for y in y0..cy + r {
                for x in x0..cx + r {
                    let (dx, dy) = (x as i32 - cx as i32, y as i32 - cy as i32);
                    let d2 = (dx * dx + dy * dy) as u32;
                    if d2 <= r * r {
                        // Soft round brush building up colour.
                        let o = ((y * w + x) * 4) as usize;
                        let a = 40 + 160 * (r * r - d2) / (r * r);
                        img[o] = img[o].saturating_sub(a as u8);
                        img[o + 1] = img[o + 1].saturating_sub((a / 2) as u8);
                    }
                }
            }
            let damage = vec![Rect {
                x: x0,
                y: y0,
                w: 2 * r,
                h: 2 * r,
            }];
            let frame = f(&img, damage);
            let (c0, t0) = (cpu_us(), std::time::Instant::now());
            let _ = enc.encode(&frame, 400_000);
            wall += t0.elapsed().as_micros() as u64;
            cpu += cpu_us() - c0;
            // Idle until the next frame, like the real loop (lets pool
            // threads spin down; their spinning shows up in `cpu`).
            let c1 = cpu_us();
            std::thread::sleep(std::time::Duration::from_micros(11_111));
            cpu += cpu_us() - c1;
        }
        (wall as f64 / frames as f64, cpu as f64 / frames as f64)
    }

    #[test]
    #[ignore]
    fn brush_stroke_cost() {
        for r in [8, 48, 160, 320] {
            let (wall, cpu) = stroke(r, 200);
            eprintln!(
                "brush r={r:3}: encode {wall:7.1} us wall, {cpu:7.1} us CPU per frame (all threads)"
            );
        }
    }
}
