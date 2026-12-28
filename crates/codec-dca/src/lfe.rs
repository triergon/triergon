//! LFE interpolation (ETSI TS 102 114 clause C.3.7, Annex D.8 FIRs) and the X96 2x LFE
//! interpolator (clause 6.2.4.7, Table 6-11).

use crate::compat::ffmpeg::Policy;
use crate::header::LfeRate;
use crate::tables::{LFE_FIR_64, LFE_FIR_128};

/// Outputs computed together by the interpolator.
const GROUP: usize = 8;

#[derive(Debug)]
pub(crate) struct LfeFir {
    c64: [f32; 512],
    c128: [f32; 512],
}

impl LfeFir {
    /// `scale` is folded into the coefficients (output normalization).
    pub(crate) const fn new(scale: f64) -> Self {
        Self {
            c64: Self::regroup(&LFE_FIR_64, 64, scale),
            c128: Self::regroup(&LFE_FIR_128, 128, scale),
        }
    }

    /// Prototype `h[factor j + k]` (tap `j` of output phase `k`) in the order the
    /// interpolator reads it: for each group of `GROUP` phases, tap by tap.
    const fn regroup(proto: &[f64; 512], factor: usize, scale: f64) -> [f32; 512] {
        let taps = proto.len() / factor;
        let mut coef = [0.0; 512];
        let mut index = 0;
        while index < coef.len() {
            let group = index / (taps * GROUP);
            let tap = (index / GROUP) % taps;
            let phase = group * GROUP + index % GROUP;
            coef[index] = (proto[factor * tap + phase] * scale) as f32;
            index += 1;
        }
        coef
    }
}

/// Decimated-sample history (most recent last).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct LfeState {
    hist: [f32; 8],
}

impl LfeState {
    pub(crate) fn reset(&mut self) {
        self.hist = [0.0; 8];
    }

    /// Interpolates `input` into `out`, which holds `input.len() * rate.factor()` samples.
    pub(crate) fn interpolate(
        &mut self,
        fir: &LfeFir,
        rate: LfeRate,
        input: &[f32],
        out: &mut [f32],
        policy: Policy,
    ) {
        match rate {
            LfeRate::By128 => Self::run::<4>(&self.hist, &fir.c128, input, out),
            LfeRate::By64 => Self::run::<8>(&self.hist, &fir.c64, input, out),
        }
        // History for the next frame: the last 8 decimated samples. When the frame holds
        // fewer than 8 (8-block frames), FFmpeg (reference) refills the history by repeating
        // the frame's samples cyclically, end aligned (observed with the `blocks256s` and
        // `lfe128_short` synthetic streams). Frames of 16+ blocks are unaffected.
        let len = input.len();
        if len >= 8 {
            self.hist.copy_from_slice(&input[len - 8..]);
        } else if len > 0 && policy == Policy::Reference {
            for m in 0..8 {
                self.hist[7 - m] = input[len - 1 - (m % len)];
            }
        } else {
            self.hist.copy_within(len.., 0);
            self.hist[8 - len..].copy_from_slice(input);
        }
    }

    /// `out[factor n + k] = sum_j x[n - j] h[factor j + k]` with `TAPS = 512 / factor`.
    fn run<const TAPS: usize>(hist: &[f32; 8], coef: &[f32], input: &[f32], out: &mut [f32]) {
        let factor = 512 / TAPS;
        // x[j] for j = -7..len: window = hist ++ input.
        let mut x = [0f32; 8 + 64];
        x[..8].copy_from_slice(hist);
        x[8..8 + input.len()].copy_from_slice(input);
        for (n, chunk) in out.chunks_exact_mut(factor).enumerate().take(input.len()) {
            let s: [f32; TAPS] = std::array::from_fn(|j| x[8 + n - j]);
            // Each group of outputs accumulates over all taps in registers.
            for (o, c) in chunk
                .chunks_exact_mut(GROUP)
                .zip(coef.chunks_exact(TAPS * GROUP))
            {
                let mut acc = [0f32; GROUP];
                for (&s, c) in s.iter().zip(c.chunks_exact(GROUP)) {
                    for i in 0..GROUP {
                        acc[i] += s * c[i];
                    }
                }
                o.copy_from_slice(&acc);
            }
        }
    }
}

/// X96 2x LFE interpolator with two samples of filter history.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Lfe2x {
    x1: f32,
    x2: f32,
}

impl Lfe2x {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// `out.len() == 2 * input.len()`.
    pub(crate) fn interpolate(&mut self, input: &[f32], out: &mut [f32], policy: Policy) {
        if policy == Policy::Specification {
            self.interpolate_specification(input, out);
            return;
        }
        let mut x1 = self.x1;
        for ([even, odd], &x) in out.as_chunks_mut::<2>().0.iter_mut().zip(input) {
            *even = 0.75 * x1 + 0.25 * x;
            *odd = 0.25 * x1 + 0.75 * x;
            x1 = x;
        }
        self.x1 = x1;
    }

    fn interpolate_specification(&mut self, input: &[f32], out: &mut [f32]) {
        // The three nonzero coefficients of the symmetric Table 6-11 FIR.
        const OUTER: f32 = 0.125_536_78;
        const INNER: f32 = 0.499_999_14;
        const CENTER: f32 = 0.748_928_2;
        for ([even, odd], &x) in out.as_chunks_mut::<2>().0.iter_mut().zip(input) {
            *even = OUTER * (x + self.x2) + CENTER * self.x1;
            *odd = INNER * (x + self.x1);
            self.x2 = self.x1;
            self.x1 = x;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x96_lfe_impulse_preserves_the_polyphase_history_across_frames() {
        let mut filter = Lfe2x::default();
        let mut first = [0.0; 2];
        let mut rest = [0.0; 4];
        filter.interpolate(&[1.0], &mut first, Policy::Specification);
        filter.interpolate(&[0.0, 0.0], &mut rest, Policy::Specification);
        assert_eq!(first, [0.125_536_78, 0.499_999_14]);
        assert_eq!(rest, [0.748_928_2, 0.499_999_14, 0.125_536_78, 0.0]);
    }
}
