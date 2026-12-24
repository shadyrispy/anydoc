//! det depthwise 4/8 列内核同进程 A/B（`ANYDOC_ZD_DET_DW2`）。

use qppocr_kernels::activation::Activation;
use qppocr_kernels::buf::F32Buf;
use qppocr_kernels::conv::{ConvParams, conv2d};

struct Case {
    name: &'static str,
    c: usize,
    h: usize,
    w: usize,
    k: usize,
    s: usize,
}

const fn dw(name: &'static str, c: usize, oh: usize, ow: usize, k: usize, s: usize) -> Case {
    let p = (k - 1) / 2;
    Case {
        name,
        c,
        h: (oh - 1) * s + k - 2 * p,
        w: (ow - 1) * s + k - 2 * p,
        k,
        s,
    }
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn main() {
    let mut args = std::env::args().skip(1);
    let threads: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(10);
    let rounds: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(9);
    qppocr_kernels::par::set_threads(threads);

    #[rustfmt::skip]
    let cases = [
        dw("dw 64->64  k5x5 @240x168", 64, 240, 168, 5, 1),
        dw("dw 32->32  k3x3 @240x168", 32, 240, 168, 3, 1),
        dw("dw 64->64  k3x3 @ 60x42", 64,  60,  42, 3, 1),
        dw("dw 48->48  k3x3 @120x84", 48, 120,  84, 3, 1),
        dw("dw 160->160 k3x3 @ 30x21", 160, 30, 21, 3, 1),
        dw("dw 32->32  k3x3 @240x168 s2", 32, 240, 168, 3, 2),
        dw("dw 16->16  k5x5 @ 25x17", 16, 25, 17, 5, 1),
        dw("dw  8->8   k3x3 @  7x5", 8, 7, 5, 3, 1),
        dw("dw 16->16  k3x3 @ 31x19 s2", 16, 31, 19, 3, 2),
    ];

    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        rng ^= rng >> 12;
        rng ^= rng << 25;
        rng ^= rng >> 27;
        let v = rng.wrapping_mul(0x2545_F491_4F6C_DD1D);
        (((v >> 40) as i64 - (1 << 23)) as f64 / (1i64 << 23) as f64) as f32
    };

    println!("threads={threads} rounds={rounds}");
    for c in &cases {
        let oh = (c.h + 2 * ((c.k - 1) / 2) - c.k) / c.s + 1;
        let ow = (c.w + 2 * ((c.k - 1) / 2) - c.k) / c.s + 1;
        let x: Vec<f32> = (0..c.c * c.h * c.w).map(|_| next()).collect();
        let w: Vec<f32> = (0..c.c * c.k * c.k).map(|_| next()).collect();
        let bias: Vec<f32> = (0..c.c).map(|_| next()).collect();
        let params = ConvParams {
            sh: c.s,
            sw: c.s,
            ph: (c.k - 1) / 2,
            pw: (c.k - 1) / 2,
            peh: (c.k - 1) / 2,
            pew: (c.k - 1) / 2,
            dh: 1,
            dw: 1,
            group: c.c,
        };
        let x_shape = [1, c.c as i64, c.h as i64, c.w as i64];
        let w_shape = [c.c as i64, 1, c.k as i64, c.k as i64];
        let macs = (c.c * c.k * c.k * oh * ow) as f64;

        for (label, dwv, dw0) in [("pad16", "1", "0"), ("dir16", "1", "1"), ("dir4", "0", "1")] {
            let mut y_off = F32Buf::new();
            let mut y_on = F32Buf::new();
            let run = |y: &mut F32Buf, on: bool| {
                if on {
                    unsafe {
                        std::env::set_var("ANYDOC_ZD_DET_DW2", dwv);
                        std::env::set_var("ANYDOC_ZD_DET_DW0", dw0);
                    }
                } else {
                    unsafe {
                        std::env::remove_var("ANYDOC_ZD_DET_DW2");
                        std::env::remove_var("ANYDOC_ZD_DET_DW0");
                    }
                }
                let t0 = std::time::Instant::now();
                conv2d(
                    &x,
                    &x_shape,
                    &w,
                    &w_shape,
                    Some(&bias),
                    &params,
                    &Activation::default(),
                    y,
                );
                t0.elapsed().as_secs_f64() * 1000.0
            };
            run(&mut y_off, false);
            run(&mut y_on, true);
            let mut t_off = Vec::with_capacity(rounds);
            let mut t_on = Vec::with_capacity(rounds);
            for r in 0..rounds {
                if r % 2 == 0 {
                    t_off.push(run(&mut y_off, false));
                    t_on.push(run(&mut y_on, true));
                } else {
                    t_on.push(run(&mut y_on, true));
                    t_off.push(run(&mut y_off, false));
                }
            }
            let a = y_off.as_slice();
            let b = y_on.as_slice();
            let diffs = a
                .iter()
                .zip(b)
                .filter(|(p, q)| p.to_bits() != q.to_bits())
                .count();
            let m_off = median(&mut t_off);
            let m_on = median(&mut t_on);
            let verdict = if diffs == 0 {
                "bitexact".to_string()
            } else {
                let mut v = String::from("DIFF ");
                v.push_str(&diffs.to_string());
                v
            };
            println!(
                "{:<30} {label:<5} off={m_off:7.3} on={m_on:7.3} ms  x{:.3}  {:7.1} GMAC/s  {verdict}",
                c.name,
                m_off / m_on,
                macs / m_on / 1e6
            );
        }
    }
}
