//! Half-resolution lossless tier (`HALF_TILE`, PROTOCOL.md §5.10).
//!
//! When a still region (a dialog that just opened) is too big for full-res
//! LZ4 on the link, the host sends it at half resolution, losslessly, and the
//! device upscales it 2x with a fixed integer Lanczos-3 filter. Sharp
//! upscaling keeps text readable for the few frames until refinement re-sends
//! the full-resolution tiles. The upscale is integer arithmetic, so it is
//! exactly reproducible; [`upscale`] is the reference implementation (the
//! device's shader and its C++ test reference must match it bit for bit).
//!
//! The half-res picture is a stream-wide grid: half pixel (u, v) covers stream
//! pixels 2u..2u+1 × 2v..2v+1. A `HALF_TILE` carries a block of it, with
//! [`APRON`] half pixels of context around the area it writes, so the result
//! has no seams where blocks meet.

use crate::capture::Rect;
use crate::proto::{Buf, Cur};
use anyhow::Result;

/// Filter taps for a stream pixel at half-res position i + 0.25 (odd
/// pixels): half pixels i-2 ..= i+3. Even pixels (i - 0.25) use the mirror
/// image, i+2 ..= i-3. Lanczos-3 at those distances, scaled to sum to 256.
pub const WEIGHTS: [i32; 6] = [8, -34, 228, 69, -17, 2];

/// Half pixels of context a block needs on each side of the area it writes.
pub const APRON: u32 = 3;

/// The fixed part of a `HALF_TILE` payload (§5.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HalfHeader {
    /// Stream rectangle written.
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub encoding: u8,
    pub format: u8,
    /// Half-res rectangle carried, in the stream's half-res grid.
    pub sx: u16,
    pub sy: u16,
    pub sw: u16,
    pub sh: u16,
    /// `sw * sh * 3`.
    pub raw_len: u32,
}

impl HalfHeader {
    pub const LEN: usize = 24;

    pub fn write(&self, b: &mut Buf) {
        b.u16(self.x)
            .u16(self.y)
            .u16(self.w)
            .u16(self.h)
            .u8(self.encoding)
            .u8(self.format)
            .u16(0)
            .u16(self.sx)
            .u16(self.sy)
            .u16(self.sw)
            .u16(self.sh)
            .u32(self.raw_len);
    }

    pub fn read(c: &mut Cur) -> Result<Self> {
        let (x, y, w, h) = (c.u16()?, c.u16()?, c.u16()?, c.u16()?);
        let (encoding, format) = (c.u8()?, c.u8()?);
        c.skip(2)?;
        Ok(HalfHeader {
            x,
            y,
            w,
            h,
            encoding,
            format,
            sx: c.u16()?,
            sy: c.u16()?,
            sw: c.u16()?,
            sh: c.u16()?,
            raw_len: c.u32()?,
        })
    }

    pub fn rect(&self) -> Rect {
        Rect {
            x: self.x as u32,
            y: self.y as u32,
            w: self.w as u32,
            h: self.h as u32,
        }
    }

    /// Whether the header is consistent for a `width`×`height` stream: the
    /// written rectangle lies inside it and the carried block covers every
    /// half pixel under it.
    pub fn valid(&self, width: u32, height: u32) -> bool {
        let (x, y, w, h) = (self.x as u32, self.y as u32, self.w as u32, self.h as u32);
        let (sx, sy, sw, sh) = (
            self.sx as u32,
            self.sy as u32,
            self.sw as u32,
            self.sh as u32,
        );
        w > 0
            && h > 0
            && x + w <= width
            && y + h <= height
            && sx + sw <= width.div_ceil(2)
            && sy + sh <= height.div_ceil(2)
            && sx <= x / 2
            && sy <= y / 2
            && (x + w - 1) / 2 < sx + sw
            && (y + h - 1) / 2 < sy + sh
            && self.raw_len as u64 == sw as u64 * sh as u64 * 3
    }
}

/// The half-res block to carry for stream rectangle `r`: the half pixels
/// under it plus [`APRON`] on each side, clipped to the half-res grid.
pub fn carried(r: Rect, width: u32, height: u32) -> Rect {
    let (hw, hh) = (width.div_ceil(2), height.div_ceil(2));
    let x0 = (r.x / 2).saturating_sub(APRON);
    let y0 = (r.y / 2).saturating_sub(APRON);
    let x1 = ((r.x + r.w - 1) / 2 + 1 + APRON).min(hw);
    let y1 = ((r.y + r.h - 1) / 2 + 1 + APRON).min(hh);
    Rect {
        x: x0,
        y: y0,
        w: x1 - x0,
        h: y1 - y0,
    }
}

/// Box-filters block `s` of the half-res grid from `src` (packed RGB888,
/// `width`×`height`) into `out` (`s.w * s.h * 3` bytes). A half pixel past an
/// odd stream edge repeats the last column or row. (Box beats a sharper
/// downscale here: flat UI stays exactly flat, so LZ4 packs the half-res
/// picture about twice as well, for the same error after upscaling.)
pub fn downscale(src: &[u8], width: u32, height: u32, s: Rect, out: &mut Vec<u8>) {
    out.clear();
    out.reserve((s.w * s.h * 3) as usize);
    let (w, h) = (width as usize, height as usize);
    for v in s.y..s.y + s.h {
        let y0 = (2 * v as usize).min(h - 1);
        let y1 = (2 * v as usize + 1).min(h - 1);
        let (r0, r1) = (&src[y0 * w * 3..][..w * 3], &src[y1 * w * 3..][..w * 3]);
        for u in s.x..s.x + s.w {
            let x0 = (2 * u as usize).min(w - 1) * 3;
            let x1 = (2 * u as usize + 1).min(w - 1) * 3;
            for c in 0..3 {
                let sum =
                    r0[x0 + c] as u32 + r0[x1 + c] as u32 + r1[x0 + c] as u32 + r1[x1 + c] as u32;
                out.push(((sum + 2) >> 2) as u8);
            }
        }
    }
}

/// Half-res index of tap `k` for stream coordinate `p`, clamped to
/// `lo..lo+n` (normative, §5.10).
#[inline]
fn tap(p: u32, k: usize, lo: u32, n: u32) -> u32 {
    let i = (p / 2) as i64;
    let u = if p & 1 == 1 {
        i + k as i64 - 2
    } else {
        i + 2 - k as i64
    };
    u.clamp(lo as i64, (lo + n - 1) as i64) as u32
}

/// Reference upscale (§5.10): the RGB888 pixels of stream rectangle
/// `(hdr.x, hdr.y, hdr.w, hdr.h)` from the carried half-res block `half`
/// (`hdr.sw * hdr.sh * 3` bytes), rows `hdr.w * 3` bytes.
pub fn upscale(hdr: &HalfHeader, half: &[u8]) -> Vec<u8> {
    let (sx, sy, sw, sh) = (hdr.sx as u32, hdr.sy as u32, hdr.sw as u32, hdr.sh as u32);
    let (w, h) = (hdr.w as usize, hdr.h as usize);
    let mut out = vec![0u8; w * h * 3];
    for oy in 0..h {
        let py = hdr.y as u32 + oy as u32;
        let rows: [u32; 6] = std::array::from_fn(|k| tap(py, k, sy, sh) - sy);
        for ox in 0..w {
            let px = hdr.x as u32 + ox as u32;
            let cols: [u32; 6] = std::array::from_fn(|k| tap(px, k, sx, sw) - sx);
            for c in 0..3 {
                let mut acc = 0i32;
                for (ky, &r) in rows.iter().enumerate() {
                    let row = &half[(r * sw * 3) as usize..];
                    let mut hs = 0i32;
                    for (kx, &u) in cols.iter().enumerate() {
                        hs += WEIGHTS[kx] * row[(u * 3) as usize + c] as i32;
                    }
                    acc += WEIGHTS[ky] * hs;
                }
                out[(oy * w + ox) * 3 + c] = ((acc + 32768) >> 16).clamp(0, 255) as u8;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weights_sum_to_one_and_fit_i32() {
        assert_eq!(WEIGHTS.iter().sum::<i32>(), 256);
        let abs: i64 = WEIGHTS.iter().map(|w| w.abs() as i64).sum();
        assert!(255 * abs * abs + 32768 < i32::MAX as i64);
    }

    #[test]
    fn flat_stays_flat_and_carried_covers_the_rect() {
        let (w, h) = (130u32, 70u32);
        let src = vec![77u8; (w * h * 3) as usize];
        let r = Rect {
            x: 64,
            y: 0,
            w: 66,
            h: 64,
        };
        let s = carried(r, w, h);
        assert_eq!(
            s,
            Rect {
                x: 29,
                y: 0,
                w: 36,
                h: 35
            }
        );
        let mut half = vec![];
        downscale(&src, w, h, s, &mut half);
        let hdr = HalfHeader {
            x: r.x as u16,
            y: r.y as u16,
            w: r.w as u16,
            h: r.h as u16,
            encoding: 0,
            format: 0,
            sx: s.x as u16,
            sy: s.y as u16,
            sw: s.w as u16,
            sh: s.h as u16,
            raw_len: s.w * s.h * 3,
        };
        assert!(hdr.valid(w, h));
        assert!(upscale(&hdr, &half).iter().all(|p| *p == 77));
        let mut b = Buf::default();
        hdr.write(&mut b);
        assert_eq!(b.0.len(), HalfHeader::LEN);
        assert_eq!(HalfHeader::read(&mut Cur::new(&b.0)).unwrap(), hdr);
    }

    /// Blocks that each carry their apron give the same pixels as one block
    /// over the whole picture: no seams.
    #[test]
    fn blocks_are_seamless() {
        let (w, h) = (200u32, 140u32);
        let src: Vec<u8> = (0..w * h * 3)
            .map(|i| (i.wrapping_mul(2654435761u32) >> 13) as u8)
            .collect();
        let up = |r: Rect| {
            let s = carried(r, w, h);
            let mut half = vec![];
            downscale(&src, w, h, s, &mut half);
            let hdr = HalfHeader {
                x: r.x as u16,
                y: r.y as u16,
                w: r.w as u16,
                h: r.h as u16,
                encoding: 0,
                format: 0,
                sx: s.x as u16,
                sy: s.y as u16,
                sw: s.w as u16,
                sh: s.h as u16,
                raw_len: s.w * s.h * 3,
            };
            upscale(&hdr, &half)
        };
        let whole = up(Rect { x: 0, y: 0, w, h });
        for r in [
            Rect {
                x: 64,
                y: 64,
                w: 64,
                h: 64,
            },
            Rect {
                x: 1,
                y: 3,
                w: 9,
                h: 7,
            },
            Rect {
                x: 128,
                y: 64,
                w: 72,
                h: 76,
            },
        ] {
            let part = up(r);
            for yy in 0..r.h {
                let a = &part[(yy * r.w * 3) as usize..][..(r.w * 3) as usize];
                let b = &whole[(((r.y + yy) * w + r.x) * 3) as usize..][..(r.w * 3) as usize];
                assert_eq!(a, b, "row {yy} of {r:?}");
            }
        }
    }

    /// Shared test vector with the device (android/native/tests): a 37×23
    /// half-res block of pseudo-random pixels, upscaled into a 66×40 rect at
    /// (5, 3) of a 80×50 stream (odd origin, clamped at the block's edges).
    /// FNV-1a of the output must match on both sides.
    #[test]
    fn cross_language_vector() {
        let (sw, sh) = (37u32, 23u32);
        let mut state = 12345u32;
        let half: Vec<u8> = (0..sw * sh * 3)
            .map(|_| {
                state = state.wrapping_mul(1103515245).wrapping_add(12345);
                (state >> 16) as u8
            })
            .collect();
        let hdr = HalfHeader {
            x: 5,
            y: 3,
            w: 66,
            h: 40,
            encoding: 0,
            format: 0,
            sx: 1,
            sy: 0,
            sw: sw as u16,
            sh: sh as u16,
            raw_len: sw * sh * 3,
        };
        assert!(hdr.valid(80, 50));
        let out = upscale(&hdr, &half);
        let mut hash = 0xcbf29ce484222325u64;
        for b in out {
            hash = (hash ^ b as u64).wrapping_mul(0x100000001b3);
        }
        assert_eq!(hash, HALF_VECTOR_FNV, "got {hash:#x}");
    }

    const HALF_VECTOR_FNV: u64 = 0x2e442b5f971234f9;
}
