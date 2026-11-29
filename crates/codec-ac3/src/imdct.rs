//! Inverse MDCT of A/52:2018 7.9.4 (512-sample and block-switched 2x256-sample transforms)
//! computed with an N/4-point (resp. N/8-point) complex IFFT and pre/post twiddles, followed
//! by windowing and overlap-add. The "2 *" output gain of step 6 is folded into the window.

use crate::tables::kbd_window;
use core::f64::consts::PI;

/// 1/sqrt(2), the real and imaginary part of the eighth root of unity.
const H: f32 = core::f32::consts::FRAC_1_SQRT_2;

/// Complex inverse FFT (Z(n) = sum z(k) e^{+j 2 pi k n / N}) of N = 16 B points, B = 8 for
/// N = 128 and B = 4 for N = 64: B-point DFTs of the inputs in digit-reversed order, then
/// two radix-4 decimation-in-time passes (J. W. Cooley and J. W. Tukey, "An algorithm for
/// the machine calculation of complex Fourier series", 1965; the eight-point kernel as in
/// G. D. Bergland, "A fast Fourier transform algorithm using base 8 iterations", 1968).
/// Every pass reads and writes each point once, so the transform makes three passes over
/// memory instead of a radix-2 transform's six, and the pre- and post-twiddles ride along
/// with the first and the last pass.
#[derive(Debug)]
struct Fft<const N: usize> {
    /// cos and sin of 2 pi q k / L for q = 1..3, for the pass of length L at [L/4 + k].
    cos: [[f32; N]; 3],
    sin: [[f32; N]; 3],
}

impl<const N: usize> Fft<N> {
    fn new() -> Self {
        let mut cos = [[0f32; N]; 3];
        let mut sin = [[0f32; N]; 3];
        for l in [N / 4, N] {
            for k in 0..l / 4 {
                for q in 0..3 {
                    let a = 2.0 * PI * ((q + 1) * k) as f64 / l as f64;
                    cos[q][l / 4 + k] = a.cos() as f32;
                    sin[q][l / 4 + k] = a.sin() as f32;
                }
            }
        }
        Fft { cos, sin }
    }

    /// Transforms the points `z(k)`, k = 0..N, and passes output n multiplied by `post`
    /// (cos, sin) at n to `emit`. `re` and `im` are the work space.
    #[inline(always)]
    fn run(
        &self,
        z: impl Fn(usize) -> Complex,
        post: (&[f32; N], &[f32; N]),
        emit: impl FnMut(usize, Complex),
        re: &mut [f32; N],
        im: &mut [f32; N],
    ) {
        if N == 128 {
            dft8_pass(z, re, im);
        } else {
            dft4_pass(z, re, im);
        }
        self.radix4_pass(N / 4, re, im);
        self.last_pass(post, emit, re, im);
    }

    /// Combines four DFTs of length L/4 at each multiple of L into one of length L.
    #[inline(always)]
    fn radix4_pass(&self, l: usize, re: &mut [f32; N], im: &mut [f32; N]) {
        let q = l / 4;
        let (c, s) = (&self.cos, &self.sin);
        for (re, im) in re.chunks_exact_mut(l).zip(im.chunks_exact_mut(l)) {
            let [r0, r1, r2, r3] = quarters(re, q);
            let [i0, i1, i2, i3] = quarters(im, q);
            for k in 0..q {
                let a1 = cmul((r1[k], i1[k]), (c[0][q + k], s[0][q + k]));
                let a2 = cmul((r2[k], i2[k]), (c[1][q + k], s[1][q + k]));
                let a3 = cmul((r3[k], i3[k]), (c[2][q + k], s[2][q + k]));
                let x = dft4((r0[k], i0[k]), a1, a2, a3);
                (r0[k], i0[k]) = x[0];
                (r1[k], i1[k]) = x[1];
                (r2[k], i2[k]) = x[2];
                (r3[k], i3[k]) = x[3];
            }
        }
    }

    /// The final radix-4 pass (length N) with the post-twiddle of every output.
    #[inline(always)]
    fn last_pass(
        &self,
        (pc, ps): (&[f32; N], &[f32; N]),
        mut emit: impl FnMut(usize, Complex),
        re: &mut [f32; N],
        im: &mut [f32; N],
    ) {
        let q = N / 4;
        let (c, s) = (&self.cos, &self.sin);
        let [r0, r1, r2, r3] = quarters(re, q);
        let [i0, i1, i2, i3] = quarters(im, q);
        let [pc0, pc1, pc2, pc3] = quarters_of(pc, q);
        let [ps0, ps1, ps2, ps3] = quarters_of(ps, q);
        for k in 0..q {
            let a1 = cmul((r1[k], i1[k]), (c[0][q + k], s[0][q + k]));
            let a2 = cmul((r2[k], i2[k]), (c[1][q + k], s[1][q + k]));
            let a3 = cmul((r3[k], i3[k]), (c[2][q + k], s[2][q + k]));
            let x = dft4((r0[k], i0[k]), a1, a2, a3);
            emit(k, cmul(x[0], (pc0[k], ps0[k])));
            emit(q + k, cmul(x[1], (pc1[k], ps1[k])));
            emit(2 * q + k, cmul(x[2], (pc2[k], ps2[k])));
            emit(3 * q + k, cmul(x[3], (pc3[k], ps3[k])));
        }
    }
}

/// The four consecutive quarters of length `q` of `v`.
#[inline(always)]
fn quarters(v: &mut [f32], q: usize) -> [&mut [f32]; 4] {
    let (a, v) = v.split_at_mut(q);
    let (b, v) = v.split_at_mut(q);
    let (c, d) = v.split_at_mut(q);
    [a, b, c, &mut d[..q]]
}

#[inline(always)]
fn quarters_of(v: &[f32], q: usize) -> [&[f32]; 4] {
    let (a, v) = v.split_at(q);
    let (b, v) = v.split_at(q);
    let (c, d) = v.split_at(q);
    [a, b, c, &d[..q]]
}

type Complex = (f32, f32);

#[inline(always)]
fn cmul(a: Complex, w: Complex) -> Complex {
    (a.0 * w.0 - a.1 * w.1, a.1 * w.0 + a.0 * w.1)
}

/// Inverse 4-point DFT.
#[inline(always)]
fn dft4(a0: Complex, a1: Complex, a2: Complex, a3: Complex) -> [Complex; 4] {
    let t0 = (a0.0 + a2.0, a0.1 + a2.1);
    let t1 = (a0.0 - a2.0, a0.1 - a2.1);
    let t2 = (a1.0 + a3.0, a1.1 + a3.1);
    let t3 = (a1.0 - a3.0, a1.1 - a3.1);
    [
        (t0.0 + t2.0, t0.1 + t2.1),
        (t1.0 - t3.1, t1.1 + t3.0),
        (t0.0 - t2.0, t0.1 - t2.1),
        (t1.0 + t3.1, t1.1 - t3.0),
    ]
}

/// First input of the bottom DFT that lands at block `g` of 16: the two base-4 digits of
/// `g` swapped.
#[inline(always)]
fn digit_reversed(g: usize) -> usize {
    (g >> 2) | ((g & 3) << 2)
}

/// 16 inverse 4-point DFTs of the inputs k = b + 16 m, block g at 4g.
#[inline(always)]
fn dft4_pass<const N: usize>(
    z: impl Fn(usize) -> (f32, f32),
    re: &mut [f32; N],
    im: &mut [f32; N],
) {
    for g in 0..16 {
        let b = digit_reversed(g);
        let x = dft4(z(b), z(b + 16), z(b + 32), z(b + 48));
        for (m, x) in x.iter().enumerate() {
            re[4 * g + m] = x.0;
            im[4 * g + m] = x.1;
        }
    }
}

/// 16 inverse 8-point DFTs of the inputs k = b + 16 m, block g at 8g.
#[inline(always)]
fn dft8_pass<const N: usize>(
    z: impl Fn(usize) -> (f32, f32),
    re: &mut [f32; N],
    im: &mut [f32; N],
) {
    for g in 0..16 {
        let b = digit_reversed(g);
        let e = dft4(z(b), z(b + 32), z(b + 64), z(b + 96));
        let o = dft4(z(b + 16), z(b + 48), z(b + 80), z(b + 112));
        // o[m] times e^{j pi m / 4}.
        let o = [
            o[0],
            ((o[1].0 - o[1].1) * H, (o[1].0 + o[1].1) * H),
            (-o[2].1, o[2].0),
            ((-o[3].0 - o[3].1) * H, (o[3].0 - o[3].1) * H),
        ];
        for m in 0..4 {
            re[8 * g + m] = e[m].0 + o[m].0;
            im[8 * g + m] = e[m].1 + o[m].1;
            re[8 * g + m + 4] = e[m].0 - o[m].0;
            im[8 * g + m + 4] = e[m].1 - o[m].1;
        }
    }
}

#[derive(Debug)]
struct Tables {
    fft128: Fft<128>,
    fft64: Fft<64>,
    /// xcos1/xsin1 of 7.9.4.1.
    c1: [f32; 128],
    s1: [f32; 128],
    /// xcos2/xsin2 of 7.9.4.2.
    c2: [f32; 64],
    s2: [f32; 64],
    /// 2 * w[n], n = 0..256 (first half of the symmetric 512-point window).
    w: [f32; 256],
}

static TABLES: std::sync::LazyLock<Tables> = std::sync::LazyLock::new(|| {
    fn twiddles<const N: usize>() -> ([f32; N], [f32; N]) {
        let mut cos = [0.0; N];
        let mut sin = [0.0; N];
        for k in 0..N {
            let angle = 2.0 * PI * (8 * k + 1) as f64 / (32 * N) as f64;
            cos[k] = -angle.cos() as f32;
            sin[k] = -angle.sin() as f32;
        }
        (cos, sin)
    }

    let (c1, s1) = twiddles();
    let (c2, s2) = twiddles();
    Tables {
        fft128: Fft::new(),
        fft64: Fft::new(),
        c1,
        s1,
        c2,
        s2,
        w: kbd_window().map(|value| 2.0 * value),
    }
});

#[derive(Debug)]
pub(crate) struct Imdct {
    tables: &'static Tables,
    /// Work space of the IFFT.
    re: [f32; 128],
    im: [f32; 128],
    /// Post-twiddled IFFT output y[n] (y1 and y2 for the short transforms).
    yr: [f32; 128],
    yi: [f32; 128],
}

impl Imdct {
    pub(crate) fn new() -> Box<Self> {
        Box::new(Self {
            tables: &TABLES,
            re: [0.0; 128],
            im: [0.0; 128],
            yr: [0.0; 128],
            yi: [0.0; 128],
        })
    }

    /// 512-sample transform (blksw = 0). Writes 256 output samples and updates `delay`.
    pub(crate) fn long(&mut self, x: &[f32; 256], delay: &mut [f32; 256], out: &mut [f32; 256]) {
        let (c1, s1) = (&self.tables.c1, &self.tables.s1);
        // Pre-twiddle (step 2) as the transform reads its input.
        let z = |k: usize| {
            let (xr, xi) = (x[255 - 2 * k], x[2 * k]);
            (xr * c1[k] - xi * s1[k], xi * c1[k] + xr * s1[k])
        };
        let w = &self.tables.w;
        if cfg!(target_arch = "arm") {
            // Without f32 vectors (ARMv7), windowing, de-interleaving and overlap-add
            // (steps 5 and 6) of each output as the transform produces it save a pass over
            // memory: y[m] lands at samples 127 - 2m and 128 + 2m of both halves, y[64 + m]
            // at 2m and 255 - 2m. Each delay sample is read before it is replaced.
            let emit = |n: usize, (yr, yi): Complex| {
                if n < 64 {
                    let (a, b) = (127 - 2 * n, 128 + 2 * n);
                    out[a] = yr * w[a] + delay[a];
                    out[b] = -yr * w[b] + delay[b];
                    delay[a] = yi * w[b];
                    delay[b] = yi * w[a];
                } else {
                    let (a, b) = (2 * (n - 64), 255 - 2 * (n - 64));
                    out[a] = -yi * w[a] + delay[a];
                    out[b] = yi * w[b] + delay[b];
                    delay[a] = -yr * w[b];
                    delay[b] = -yr * w[a];
                }
            };
            self.tables
                .fft128
                .run(z, (c1, s1), emit, &mut self.re, &mut self.im);
        } else {
            // Elsewhere the separate loops vectorise.
            let (yr, yi) = (&mut self.yr, &mut self.yi);
            let emit = |n: usize, y: Complex| (yr[n], yi[n]) = y;
            self.tables
                .fft128
                .run(z, (c1, s1), emit, &mut self.re, &mut self.im);
            window_overlap(&self.yr, &self.yi, w, delay, out);
        }
    }

    /// Two interleaved 256-sample transforms (blksw = 1).
    pub(crate) fn short(&mut self, x: &[f32; 256], delay: &mut [f32; 256], out: &mut [f32; 256]) {
        let (c2, s2) = (&self.tables.c2, &self.tables.s2);
        // The even coefficients give y1 in yr/yi[0..64], the odd ones y2 in [64..128].
        let re = &mut self.re.as_chunks_mut::<64>().0[0];
        let im = &mut self.im.as_chunks_mut::<64>().0[0];
        for half in 0..2 {
            let z = |k: usize| {
                let (xr, xi) = (x[2 * (127 - 2 * k) + half], x[4 * k + half]);
                (xr * c2[k] - xi * s2[k], xi * c2[k] + xr * s2[k])
            };
            let (yr, yi) = (&mut self.yr, &mut self.yi);
            let emit = |n: usize, y: Complex| (yr[64 * half + n], yi[64 * half + n]) = y;
            self.tables.fft64.run(z, (c2, s2), emit, re, im);
        }
        let (y1r, y2r) = self.yr.split_at(64);
        let (y1i, y2i) = self.yi.split_at(64);
        let w = &self.tables.w;
        for n in 0..64 {
            out[2 * n] = -y1i[n] * w[2 * n] + delay[2 * n];
            out[2 * n + 1] = y1r[63 - n] * w[2 * n + 1] + delay[2 * n + 1];
            out[128 + 2 * n] = -y1r[n] * w[128 + 2 * n] + delay[128 + 2 * n];
            out[128 + 2 * n + 1] = y1i[63 - n] * w[128 + 2 * n + 1] + delay[128 + 2 * n + 1];
        }
        for n in 0..64 {
            delay[2 * n] = -y2r[n] * w[255 - 2 * n];
            delay[2 * n + 1] = y2i[63 - n] * w[254 - 2 * n];
            delay[128 + 2 * n] = y2i[n] * w[127 - 2 * n];
            delay[128 + 2 * n + 1] = -y2r[63 - n] * w[126 - 2 * n];
        }
    }
}

/// Step 5 and 6 of 7.9.4.1 for the 512-sample transform: windowing, de-interleaving and
/// overlap-add with the previous block's second half.
#[inline(always)]
fn window_overlap(
    yr: &[f32; 128],
    yi: &[f32; 128],
    w: &[f32; 256],
    delay: &mut [f32; 256],
    out: &mut [f32; 256],
) {
    let (o_lo, o_hi) = out.split_at_mut(128);
    let (d_lo, d_hi) = delay.split_at_mut(128);
    let (w_lo, w_hi) = w.split_at(128);
    for n in 0..64 {
        o_lo[2 * n] = -yi[64 + n] * w_lo[2 * n] + d_lo[2 * n];
        o_lo[2 * n + 1] = yr[63 - n] * w_lo[2 * n + 1] + d_lo[2 * n + 1];
    }
    for n in 0..64 {
        o_hi[2 * n] = -yr[n] * w_hi[2 * n] + d_hi[2 * n];
        o_hi[2 * n + 1] = yi[127 - n] * w_hi[2 * n + 1] + d_hi[2 * n + 1];
    }
    for n in 0..64 {
        d_lo[2 * n] = -yr[64 + n] * w_hi[127 - 2 * n];
        d_lo[2 * n + 1] = yi[63 - n] * w_hi[126 - 2 * n];
    }
    for n in 0..64 {
        d_hi[2 * n] = yi[n] * w_lo[127 - 2 * n];
        d_hi[2 * n + 1] = -yr[127 - n] * w_lo[126 - 2 * n];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Direct synthesis from the forward kernel of A/52 8.2.3.2 with its phase
    /// term. The decoder's synthesis convention has scale -2 relative to the kernel.
    fn direct_synthesis(x: &[f32], alpha: f64) -> Vec<f64> {
        let len = 2 * x.len();
        (0..len)
            .map(|n| {
                let phase =
                    2.0 * PI * (2 * n + 1) as f64 / (4.0 * len as f64) + PI / 4.0 * (1.0 + alpha);
                -2.0 * x
                    .iter()
                    .enumerate()
                    .map(|(k, &x)| f64::from(x) * (phase * (2 * k + 1) as f64).cos())
                    .sum::<f64>()
            })
            .collect()
    }

    #[test]
    fn transforms_match_direct_synthesis_across_blocks() {
        let window = kbd_window();
        let transform = &mut Imdct::new();
        for (short, tolerance, mut seed, blocks) in [
            (false, 2e-5, 12_345u32, 3),
            (false, 1e-4, 99, 1),
            (true, 1e-4, 99, 1),
            (true, 1e-4, 12_345, 3),
        ] {
            let mut previous = [0.0; 256];
            let mut delay = [0.0; 256];
            let mut out = [0.0; 256];
            for block in 0..blocks {
                let coefficients: [f32; 256] = core::array::from_fn(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5
                });
                let mut want = if short {
                    transform.short(&coefficients, &mut delay, &mut out);
                    let even = coefficients.iter().step_by(2).copied().collect::<Vec<_>>();
                    let odd = coefficients
                        .iter()
                        .skip(1)
                        .step_by(2)
                        .copied()
                        .collect::<Vec<_>>();
                    let mut samples = direct_synthesis(&even, -1.0);
                    samples.extend(direct_synthesis(&odd, 1.0));
                    samples
                } else {
                    transform.long(&coefficients, &mut delay, &mut out);
                    direct_synthesis(&coefficients, 0.0)
                };
                for (sample, &gain) in want[..256].iter_mut().zip(&window) {
                    *sample *= f64::from(gain);
                }
                for (sample, &gain) in want[256..].iter_mut().zip(window.iter().rev()) {
                    *sample *= f64::from(gain);
                }
                for n in 0..256 {
                    let pcm = f64::from(out[n]);
                    let expected = want[n] + previous[n];
                    assert!(
                        (pcm - expected).abs() < tolerance,
                        "short={short} {block}:{n} {pcm} vs {expected}"
                    );
                    assert!(
                        (f64::from(delay[n]) - want[256 + n]).abs() < tolerance,
                        "short={short} {block}:{n} delay"
                    );
                }
                previous.copy_from_slice(&want[256..]);
            }
        }
    }

    #[test]
    fn single_coefficient_energy_is_preserved() {
        // A single coefficient yields a windowed cosine; energy check guards scaling.
        let mut t = Imdct::new();
        let mut x = [0f32; 256];
        x[10] = 1.0;
        let mut delay = [0f32; 256];
        let mut out = [0f32; 256];
        t.long(&x, &mut delay, &mut out);
        let e: f32 =
            out.iter().map(|v| v * v).sum::<f32>() + delay.iter().map(|v| v * v).sum::<f32>();
        // Time-domain energy of one unit coefficient through the "2 *" scaled transform.
        assert!((e - 512.0).abs() < 0.1, "energy {e}");
        let mut delay2 = [0f32; 256];
        t.short(&x, &mut delay2, &mut out);
        assert!(out.iter().any(|v| v.abs() > 1e-3));
    }
}
