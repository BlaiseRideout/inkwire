//! Dense lossless packing for tiles that don't fit the frame as plain LZ4
//! (PROTOCOL.md §5.3): zstd instead of LZ4, and the `GDIFF` pixel format
//! (planes of G, R−G, B−G) where it compresses better. UI text with
//! grayscale antialiasing has R = G = B, so two of its planes are all zero;
//! subpixel-antialiased text has coloured fringes and usually packs better
//! as plain RGB. Each run is packed both ways and the smaller one is sent.

use crate::proto::{ENC_LZ4, ENC_ZSTD, FMT_GDIFF, FMT_RGB888};
use std::cell::RefCell;

/// zstd level: 1 is several times faster than 3 for about 2% more bytes.
const ZSTD_LEVEL: i32 = 1;

thread_local! {
    static SCRATCH: RefCell<(Vec<u8>, Option<zstd::bulk::Compressor<'static>>)> =
        const { RefCell::new((Vec::new(), None)) };
}

/// What the device decodes beyond plain LZ4 RGB.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Packer {
    pub zstd: bool,
    pub gdiff: bool,
}

impl Packer {
    pub fn any(&self) -> bool {
        self.zstd || self.gdiff
    }

    /// Pack `rgb` (RGB888): (encoding, format, data). `raw_len` stays
    /// `rgb.len()` for either format.
    pub fn pack(&self, rgb: &[u8]) -> (u8, u8, Vec<u8>) {
        SCRATCH.with_borrow_mut(|(planes, zc)| {
            let comp = |raw: &[u8], zc: &mut Option<zstd::bulk::Compressor<'static>>| {
                if self.zstd {
                    let c = zc.get_or_insert_with(|| {
                        zstd::bulk::Compressor::new(ZSTD_LEVEL).expect("zstd compressor")
                    });
                    (ENC_ZSTD, c.compress(raw).expect("zstd compress"))
                } else {
                    (ENC_LZ4, lz4_flex::block::compress(raw))
                }
            };
            let (enc, plain) = comp(rgb, zc);
            if !self.gdiff {
                return (enc, FMT_RGB888, plain);
            }
            to_gdiff(rgb, planes);
            let (enc2, diff) = comp(planes, zc);
            if diff.len() < plain.len() {
                (enc2, FMT_GDIFF, diff)
            } else {
                (enc, FMT_RGB888, plain)
            }
        })
    }
}

/// RGB888 → planes G, R−G, B−G (mod 256), each `n` bytes.
pub fn to_gdiff(rgb: &[u8], out: &mut Vec<u8>) {
    let n = rgb.len() / 3;
    out.clear();
    out.resize(n * 3, 0);
    let (g, rest) = out.split_at_mut(n);
    let (r, b) = rest.split_at_mut(n);
    for (i, p) in rgb.as_chunks::<3>().0.iter().enumerate() {
        g[i] = p[1];
        r[i] = p[0].wrapping_sub(p[1]);
        b[i] = p[2].wrapping_sub(p[1]);
    }
}

/// Inverse of [`to_gdiff`].
pub fn from_gdiff(planes: &[u8], rgb: &mut [u8]) {
    let n = planes.len() / 3;
    let (g, rest) = planes.split_at(n);
    let (r, b) = rest.split_at(n);
    for (i, p) in rgb.as_chunks_mut::<3>().0.iter_mut().enumerate().take(n) {
        p[0] = r[i].wrapping_add(g[i]);
        p[1] = g[i];
        p[2] = b[i].wrapping_add(g[i]);
    }
}

/// Decode a packed tile back to RGB888 (the simulator and tests).
pub fn unpack(encoding: u8, format: u8, data: &[u8], raw_len: usize) -> anyhow::Result<Vec<u8>> {
    let raw = match encoding {
        crate::proto::ENC_RAW => data.to_vec(),
        ENC_LZ4 => lz4_flex::block::decompress(data, raw_len)?,
        ENC_ZSTD => zstd::bulk::decompress(data, raw_len)?,
        e => anyhow::bail!("unknown encoding {e}"),
    };
    anyhow::ensure!(
        raw.len() == raw_len,
        "tile decodes to {} bytes, not {raw_len}",
        raw.len()
    );
    match format {
        FMT_RGB888 => Ok(raw),
        FMT_GDIFF => {
            let mut rgb = vec![0; raw_len];
            from_gdiff(&raw, &mut rgb);
            Ok(rgb)
        }
        f => anyhow::bail!("unknown pixel format {f}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdiff_round_trips_and_gray_packs_small() {
        let mut rgb = vec![0u8; 64 * 64 * 3];
        let mut s = 7u32;
        for p in rgb.as_chunks_mut::<3>().0.iter_mut() {
            s = s.wrapping_mul(1103515245).wrapping_add(12345);
            let v = (s >> 16) as u8;
            p.copy_from_slice(&[v, v.wrapping_add((s >> 30) as u8), v]);
        }
        let mut planes = vec![];
        to_gdiff(&rgb, &mut planes);
        let mut back = vec![0; rgb.len()];
        from_gdiff(&planes, &mut back);
        assert_eq!(back, rgb);
        for p in [
            Packer {
                zstd: true,
                gdiff: true,
            },
            Packer {
                zstd: false,
                gdiff: true,
            },
            Packer {
                zstd: true,
                gdiff: false,
            },
        ] {
            let (e, f, d) = p.pack(&rgb);
            assert_eq!(unpack(e, f, &d, rgb.len()).unwrap(), rgb, "{p:?}");
        }
        // Near-gray noise: GDIFF wins clearly.
        let (_, f, d) = Packer {
            zstd: true,
            gdiff: true,
        }
        .pack(&rgb);
        assert_eq!(f, FMT_GDIFF);
        let (_, _, plain) = Packer {
            zstd: true,
            gdiff: false,
        }
        .pack(&rgb);
        assert!(d.len() * 2 < plain.len(), "{} vs {}", d.len(), plain.len());
    }
}
