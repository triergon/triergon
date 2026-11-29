//! Synthesis (RFC 6716 section 4.3.7): the inverse MDCT of each long or short block with
//! the low-overlap window and overlap-add.

use super::tables::WINDOW;
use triergon_codec::mdct::Imdct;
use triergon_codec::{Budget, Error};

/// Window overlap between consecutive blocks.
pub(super) const OVERLAP: usize = WINDOW.len();
/// Coefficients of a short block.
const SHORT: usize = 120;
/// Coefficients of the longest (20 ms) frame.
pub(super) const MAX_FRAME: usize = SHORT << 3;

/// The transforms of every frame size, shared by all channels and streams.
#[derive(Debug)]
pub(super) struct Synthesis {
    /// IMDCTs producing `2 * 120 << lm` samples.
    imdct: [Imdct; 4],
    coefficients: [f32; MAX_FRAME],
    /// The DCT-IV of one block, from which the IMDCT output unfolds.
    dct: [f32; MAX_FRAME],
}

impl Synthesis {
    /// The transforms, with their tables charged to `budget`. Every size is a product
    /// of 2, 3 and 5, which the shared transform supports.
    pub(super) fn new(budget: &Budget) -> Result<Synthesis, Error> {
        let imdct = |lm: usize| Imdct::new((2 * SHORT) << lm, 1.0, budget);
        Ok(Synthesis {
            imdct: [imdct(0)?, imdct(1)?, imdct(2)?, imdct(3)?],
            coefficients: [0.0; MAX_FRAME],
            dct: [0.0; MAX_FRAME],
        })
    }

    /// Transform the `freq.len()` coefficients of one channel, `blocks` interleaved short
    /// blocks or one long block, into `out` (same length): the windowed blocks
    /// overlap-added onto `overlap`, which then holds the tail for the next frame.
    pub(super) fn inverse(
        &mut self,
        freq: &[f32],
        blocks: usize,
        lm: usize,
        out: &mut [f32],
        overlap: &mut [f32; OVERLAP],
    ) {
        let block = super::block_len(freq.len(), blocks);
        let imdct = &mut self.imdct[if blocks > 1 { 0 } else { lm }];
        const HALF: usize = OVERLAP / 2;
        for b in 0..blocks {
            let out = &mut out[b * block..][..block];
            let d = &mut self.dct[..block];
            if blocks == 1 {
                imdct.dct4(freq, d);
            } else {
                // Short blocks interleave their coefficients.
                let coefficients = &mut self.coefficients[..block];
                for (c, &f) in coefficients
                    .iter_mut()
                    .zip(freq[b..].iter().step_by(blocks))
                {
                    *c = f;
                }
                imdct.dct4(coefficients, d);
            }
            // The 2 * block outputs of the IMDCT unfold from its DCT-IV d (K = block):
            // y[m] = d[m + K/2] below K/2, -d[3K/2 - 1 - m] up to 3K/2, -d[m - 3K/2]
            // after. The window is zero before m = K/2 - OVERLAP/2, so output sample t
            // of the block is y[K/2 - OVERLAP/2 + t]: the overlap-added head, the
            // unwindowed middle and the windowed tail carried into the next block.
            let (head, middle) = out.split_at_mut(OVERLAP);
            for i in 0..HALF {
                let opposite = OVERLAP - 1 - i;
                let v = d[block - HALF + i];
                head[i] = overlap[i] + WINDOW[i] * v;
                head[opposite] = overlap[opposite] + WINDOW[opposite] * -v;
            }
            for (sample, &v) in middle.iter_mut().zip(d[HALF..block - HALF].iter().rev()) {
                *sample = -v;
            }
            for i in 0..HALF {
                let v = -d[i];
                overlap[HALF - 1 - i] = WINDOW[HALF + i] * v;
                overlap[HALF + i] = WINDOW[HALF - 1 - i] * v;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inverse_and_overlap_match_a_single_coefficient_at_each_scale() {
        let mut synthesis = Synthesis::new(&Budget::new(1 << 20).unwrap()).unwrap();
        for lm in 0..=3 {
            let n = SHORT << lm;
            let mut freq = vec![0.0; n];
            freq[0] = 1.0;
            let mut out = vec![0.0; n];
            let mut overlap = [0.0; OVERLAP];
            let sample = |t: usize| {
                let index = t + n - OVERLAP / 2;
                let angle = core::f64::consts::PI * (index as f64 + 0.5) / (2 * n) as f64;
                angle.cos() as f32
            };
            for repeat in 0..2 {
                synthesis.inverse(&freq, 1, lm, &mut out, &mut overlap);
                for (t, &actual) in out.iter().enumerate() {
                    let windowed = WINDOW.get(t).map_or(1.0, |&w| w) * sample(t);
                    let carry = if repeat > 0 && t < OVERLAP {
                        WINDOW[OVERLAP - 1 - t] * sample(n + t)
                    } else {
                        0.0
                    };
                    assert!(
                        (actual - (windowed + carry)).abs() < 2e-6,
                        "scale {lm}, sample {t}"
                    );
                }
                for (t, &actual) in overlap.iter().enumerate() {
                    let expected = WINDOW[OVERLAP - 1 - t] * sample(n + t);
                    assert!((actual - expected).abs() < 2e-6, "scale {lm}, tail {t}");
                }
            }
        }
    }
}
