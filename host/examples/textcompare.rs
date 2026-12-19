//! What a picture looks like through each tier: lossless, half-res
//! (`HALF_TILE`, §5.10) and PyroWave at the same bytes as half-res and twice
//! that, 4:4:4 and 4:2:0. Needs a Vulkan GPU for PyroWave (lavapipe crashes).
//!
//!   cargo run --release --example textcompare -- screenshot.png out/ \
//!       [--crop X,Y,W,H] [--lib /path/to/libpyrowave-shared.so.1]
//!
//! Writes one PNG per variant, plus `compare.png`: the crop (default: the
//! top-left 480x240) of each variant at 2x, stacked in the order printed.

use anyhow::{Context, Result, bail};
use inkwire_host::capture::Rect;
use inkwire_host::half::{self, HalfHeader};
use inkwire_host::pyrowave::{self, Decoder, Device, EncoderCache, Planes};

fn read_png(path: &str) -> Result<(u32, u32, Vec<u8>)> {
    let dec = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path)?));
    let mut r = dec.read_info()?;
    let mut buf = vec![0; r.output_buffer_size().context("image too big")?];
    let info = r.next_frame(&mut buf)?;
    if info.bit_depth != png::BitDepth::Eight {
        bail!("need an 8-bit PNG");
    }
    let n = match info.color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        c => bail!("need an RGB or RGBA PNG, got {c:?}"),
    };
    // PyroWave wants even sizes.
    let (w, h) = (info.width & !1, info.height & !1);
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h as usize {
        for x in 0..w as usize {
            let o = (y * info.width as usize + x) * n;
            rgb.extend_from_slice(&buf[o..o + 3]);
        }
    }
    Ok((w, h, rgb))
}

fn write_png(path: &str, w: u32, h: u32, rgb: &[u8]) -> Result<()> {
    let mut e = png::Encoder::new(std::io::BufWriter::new(std::fs::File::create(path)?), w, h);
    e.set_color(png::ColorType::Rgb);
    e.set_depth(png::BitDepth::Eight);
    e.write_header()?.write_image_data(rgb)?;
    Ok(())
}

/// LZ4 bytes the host would send for the whole picture as lossless tiles
/// (runs of 8 tiles of 64 px).
fn lossless_bytes(rgb: &[u8], w: u32, h: u32) -> usize {
    let mut n = 0;
    for y in (0..h).step_by(64) {
        for x in (0..w).step_by(512) {
            let (tw, th) = (512.min(w - x), 64.min(h - y));
            let mut t = Vec::with_capacity((tw * th * 3) as usize);
            for yy in y..y + th {
                let o = ((yy * w + x) * 3) as usize;
                t.extend_from_slice(&rgb[o..o + (tw * 3) as usize]);
            }
            n += lz4_flex::block::compress(&t).len();
        }
    }
    n
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mut pos, mut crop, mut lib) = (vec![], None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--crop" => crop = it.next().cloned(),
            "--lib" => lib = it.next().cloned(),
            _ => pos.push(a.clone()),
        }
    }
    let [src, out] = &pos[..] else {
        bail!("usage: textcompare IN.png OUTDIR [--crop X,Y,W,H] [--lib LIB]");
    };
    std::fs::create_dir_all(out)?;
    let (w, h, rgb) = read_png(src)?;
    let mut variants: Vec<(String, Vec<u8>)> = vec![];
    println!(
        "lossless       {:>8} B (full-res LZ4 tiles)",
        lossless_bytes(&rgb, w, h)
    );
    variants.push(("lossless".into(), rgb.clone()));

    // Half-res, as one block over the whole picture (the host sends it in
    // blocks with aprons, which gives the same pixels).
    let s = half::carried(Rect { x: 0, y: 0, w, h }, w, h);
    let mut hp = vec![];
    half::downscale(&rgb, w, h, s, &mut hp);
    let half_bytes = lz4_flex::block::compress(&hp).len();
    let hdr = HalfHeader {
        x: 0,
        y: 0,
        w: w as u16,
        h: h as u16,
        encoding: 0,
        format: 0,
        sx: s.x as u16,
        sy: s.y as u16,
        sw: s.w as u16,
        sh: s.h as u16,
        raw_len: s.w * s.h * 3,
    };
    println!("half           {half_bytes:>8} B (half-res LZ4, Lanczos-3 upscale)");
    variants.push(("half".into(), half::upscale(&hdr, &hp)));

    match Device::open(lib.as_deref()).and_then(|d| Ok((d, Device::open(lib.as_deref())?))) {
        Err(e) => eprintln!("no PyroWave ({e:#}): lossless and half-res only"),
        Ok((d1, d2)) => {
            let (mut enc, mut dec) = (EncoderCache::new(d1), Decoder::new(d2));
            for (name, chroma) in [("444", pyrowave::CHROMA_444), ("420", pyrowave::CHROMA_420)] {
                for mult in [1usize, 2] {
                    let mut p = Planes::new(w as usize, h as usize, chroma);
                    pyrowave::rgb_to_planes(&rgb, w as usize * 3, &mut p);
                    let packets = enc.encode(&mut p, half_bytes * mult)?;
                    let bytes: usize = packets.iter().map(|p| p.len()).sum();
                    let refs: Vec<&[u8]> = packets.iter().map(|p| p.as_slice()).collect();
                    let mut q = Planes::new(w as usize, h as usize, chroma);
                    dec.decode(&refs, &mut q)?;
                    let mut o = vec![0u8; (w * h * 3) as usize];
                    pyrowave::planes_to_rgb(&q, &mut o, w as usize * 3);
                    let label = format!("pyrowave{name}_{mult}x");
                    println!(
                        "{label:<14} {bytes:>8} B (PyroWave {name}, {mult}x the half-res bytes)"
                    );
                    variants.push((label, o));
                }
            }
        }
    }

    for (name, px) in &variants {
        write_png(&format!("{out}/{name}.png"), w, h, px)?;
    }
    let c: Vec<u32> = match &crop {
        Some(s) => s
            .split(',')
            .map(|v| v.trim().parse())
            .collect::<Result<_, _>>()?,
        None => vec![0, 0, 480.min(w), 240.min(h)],
    };
    let [cx, cy, cw, ch] = c[..] else {
        bail!("--crop X,Y,W,H");
    };
    if cw == 0 || ch == 0 || cx + cw > w || cy + ch > h {
        bail!("crop outside the {w}x{h} picture");
    }
    // Each variant's crop at 2x (nearest), 8 px gap between them.
    let (zw, zh, gap) = (cw * 2, ch * 2, 8);
    let total_h = variants.len() as u32 * (zh + gap);
    let mut sheet = vec![255u8; (zw * total_h * 3) as usize];
    for (i, (_, px)) in variants.iter().enumerate() {
        let y0 = i as u32 * (zh + gap);
        for y in 0..zh {
            for x in 0..zw {
                let s = (((cy + y / 2) * w + cx + x / 2) * 3) as usize;
                let d = (((y0 + y) * zw + x) * 3) as usize;
                sheet[d..d + 3].copy_from_slice(&px[s..s + 3]);
            }
        }
    }
    write_png(&format!("{out}/compare.png"), zw, total_h, &sheet)?;
    println!("wrote {out}/compare.png (top to bottom in the order above)");
    Ok(())
}
