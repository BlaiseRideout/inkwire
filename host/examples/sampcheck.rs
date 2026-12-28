//! What the encoder sends (`decide 0|1|2`: 2200x1440, 1920x1200, 2880x1800)
//! and how long full-screen motion takes to encode (`time`), to compare
//! encoder versions: copy this file into another checkout's host/examples.
//! INKWIRE_SAMPCHECK_INPUTS: directory with the csp_* and debconf PNGs.
//! INKWIRE_PYROWAVE_TEST_LIB: path to libpyrowave-shared.so. Needs a Vulkan GPU.

use inkwire_host::capture::{Frame, PixelFormat, Rect};
use inkwire_host::encoder::{Encoder, Update};
use inkwire_host::pyrowave::{Device, EncoderCache};
type Img = (u32, u32, Vec<u8>);
/// Name, changed rect, what is painted where.
type Case<'a> = (String, Rect, Vec<(Rect, &'a Img)>);
fn png(p: &str) -> Img {
    let d = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(p).unwrap()));
    let mut r = d.read_info().unwrap();
    let mut b = vec![0; r.output_buffer_size().unwrap()];
    let i = r.next_frame(&mut b).unwrap();
    let n = if i.color_type == png::ColorType::Rgb {
        3
    } else {
        4
    };
    (
        i.width,
        i.height,
        b.chunks(n).flat_map(|p| [p[2], p[1], p[0], 255]).collect(),
    )
}
fn crop(s: &Img, x: u32, y: u32, w: u32, h: u32) -> Img {
    let mut o = vec![];
    for yy in y..y + h {
        let a = ((yy * s.0 + x) * 4) as usize;
        o.extend_from_slice(&s.2[a..a + (w * 4) as usize]);
    }
    (w, h, o)
}
/// Paint `s` tiled into rect r of `d` with a scroll offset.
fn fill(d: &mut Img, r: Rect, s: &Img, off: u32) {
    for y in r.y..r.y + r.h {
        for x in r.x..r.x + r.w {
            let (sx, sy) = ((x - r.x + off * 7) % s.0, (y - r.y + off * 11) % s.1);
            let (a, b) = (((y * d.0 + x) * 4) as usize, ((sy * s.0 + sx) * 4) as usize);
            d.2[a..a + 4].copy_from_slice(&s.2[b..b + 4]);
        }
    }
}
fn kinds(u: &[Update]) -> String {
    let (mut t, mut p, mut o) = (0, vec![], 0);
    for x in u {
        match x {
            Update::Tile { .. } => t += x.wire_len(),
            Update::Pyro { rect, mask, .. } => p.push(format!(
                "{}x{}+{}+{}:{}",
                rect.w,
                rect.h,
                rect.x,
                rect.y,
                mask.iter().map(|m| m.count_ones()).sum::<u32>()
            )),
            _ => o += x.wire_len(),
        }
    }
    format!("tile={t} other={o} pyro=[{}]", p.join(","))
}
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let lib = std::env::var("INKWIRE_PYROWAVE_TEST_LIB").ok();
    let dir = std::env::var("INKWIRE_SAMPCHECK_INPUTS").expect("INKWIRE_SAMPCHECK_INPUTS");
    let csp = png(&format!("{dir}/csp_light.png"));
    let text = png(&format!("{dir}/csp_light_textonly.png"));
    let dark = png(&format!("{dir}/csp_dark_textonly.png"));
    let term = png(&format!("{dir}/debconf_dialog.png"));
    let photo = crop(&csp, 640, 100, 400, 360);
    let mut z = 12345u32;
    let mut paint: Img = (2368, 1600, Vec::with_capacity(2368 * 1600 * 4));
    for y in 0..1600u32 {
        for x in 0..2368u32 {
            z ^= z << 13;
            z ^= z >> 17;
            z ^= z << 5;
            let b = ((x / 9 + y / 6) % 200) as u8;
            paint.2.extend_from_slice(&[
                b + (z % 24) as u8,
                b / 2 + ((z >> 8) % 24) as u8,
                220 - b + ((z >> 16) % 24) as u8,
                255,
            ]);
        }
    }
    let new = |w, h, pyro: bool| {
        Encoder::new(
            w,
            h,
            64,
            pyro.then(|| EncoderCache::new(Device::open(lib.as_deref()).unwrap())),
            true,
        )
    };
    let sizes: Vec<(u32, u32)> = vec![(2200, 1440), (1920, 1200), (2880, 1800)];
    let full = |w, h| Rect { x: 0, y: 0, w, h };
    if a[1] == "decide" {
        let (w, h): (u32, u32) = sizes[a[2].parse::<usize>().unwrap()];
        let mut e = new(w, h, true);
        let mut e0 = new(w, h, false);
        // name, change rect, [(sub rect, source)]
        let mut cases: Vec<Case> = vec![];
        for (n, s) in [
            ("text", &text),
            ("dark", &dark),
            ("term", &term),
            ("photo", &photo),
            ("paint", &paint),
        ] {
            cases.push((format!("full-{n}"), full(w, h), vec![(full(w, h), s)]));
        }
        // photo canvas on one side / in the middle third, text elsewhere
        let t = w / 64 / 3 * 64;
        for (n, x) in [("left", 0), ("mid", t), ("right", w - t)] {
            cases.push((
                format!("full-text+photo-{n}"),
                full(w, h),
                vec![(full(w, h), &text), (Rect { x, y: 0, w: t, h }, &photo)],
            ));
        }
        for (dw, dh) in [(1024u32, 640u32), (1408, 832), (1536, 1024)] {
            let r = Rect {
                x: 128,
                y: 128,
                w: dw,
                h: dh,
            };
            cases.push((format!("dlg{dw}-text"), r, vec![(r, &text)]));
            let pw = dw * 3 / 8 / 64 * 64;
            for (n, x) in [("left", 128), ("right", 128 + dw - pw)] {
                cases.push((
                    format!("dlg{dw}-photo-{n}"),
                    r,
                    vec![
                        (r, &text),
                        (
                            Rect {
                                x,
                                y: 128,
                                w: pw,
                                h: dh,
                            },
                            &photo,
                        ),
                    ],
                ));
            }
        }
        for (name, r, parts) in &cases {
            let base: Img = (w, h, vec![200; (w * h * 4) as usize]);
            let mut img: Img = (w, h, base.2.clone());
            for (r, s) in parts {
                fill(&mut img, *r, s, 3);
            }
            let fr = |d, r| Frame {
                width: w,
                height: h,
                stride: w * 4,
                format: PixelFormat::Bgrx,
                data: d,
                damage: vec![r],
                time_us: 0,
                gpu: None,
            };
            // exact plain size
            e0.force_full = true;
            e0.encode(&fr(&base.2, full(w, h)), usize::MAX);
            let s: usize = e0
                .encode(&fr(&img.2, *r), usize::MAX)
                .0
                .iter()
                .map(|u| u.wire_len())
                .sum();
            for pct in [20usize, 30, 40, 50, 60, 70, 80, 90, 101, 120] {
                e.force_full = true;
                e.encode(&fr(&base.2, full(w, h)), usize::MAX);
                let (u, _, _) = e.encode(&fr(&img.2, *r), s * pct / 100);
                let mut settle = 0;
                while e.lossy_tiles() > 0 && settle < 500 {
                    let mut f = fr(&img.2, *r);
                    f.damage.clear();
                    e.encode(&f, s * pct / 100);
                    settle += 1;
                }
                println!(
                    "{w}x{h} {name} budget={pct}% of {s}: {} lossless_after={settle}",
                    kinds(&u)
                );
            }
        }
    } else {
        // motion timing: every frame different; median encode/lossless/pyro us
        let (w, h) = (2200, 1440);
        for (n, s) in [("text", &text), ("photo", &photo), ("paint", &paint)] {
            let imgs: Vec<Vec<u8>> = (0..8)
                .map(|i| {
                    let mut d = (w, h, vec![200; (w * h * 4) as usize]);
                    fill(&mut d, full(w, h), s, i * 13 + (i % 2) * 40);
                    d.2
                })
                .collect();
            for (bn, mbit) in [("300M", 300u64), ("1000M", 1000), ("2500M", 2500)] {
                let budget = (mbit * 1_000_000 / 8 / 90 * 85 / 100) as usize;
                let mut e = new(w, h, true);
                let mut v: Vec<[u64; 4]> = vec![];
                let (mut py, mut by) = (0, 0);
                for i in 0..260 {
                    let f = Frame {
                        width: w,
                        height: h,
                        stride: w * 4,
                        format: PixelFormat::Bgrx,
                        data: &imgs[i % 8],
                        damage: vec![full(w, h)],
                        time_us: 1 + i as u64 * 11111,
                        gpu: None,
                    };
                    let (u, _, st) = e.encode(&f, budget);
                    if i >= 20 {
                        v.push([st.encode_us, st.pan_us, st.lossless_us, st.pyro_us]);
                        py += (st.pyro_bytes > 0) as u32;
                        by += u.iter().map(|u| u.wire_len()).sum::<usize>();
                    }
                }
                let m = |k: usize, q: usize| {
                    let mut x: Vec<u64> = v.iter().map(|a| a[k]).collect();
                    x.sort();
                    x[x.len() * q / 100]
                };
                println!(
                    "{n} {bn} budget {budget}: encode p50 {} p95 {} | pan {} lossless {} pyro {} us; pyro frames {py}/240, {} B/frame",
                    m(0, 50),
                    m(0, 95),
                    m(1, 50),
                    m(2, 50),
                    m(3, 50),
                    by / 240
                );
            }
        }
    }
}
