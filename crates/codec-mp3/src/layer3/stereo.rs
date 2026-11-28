//! Joint stereo of Layer III: mid/side (ISO/IEC 11172-3 2.4.3.4.9.2) and intensity
//! stereo (2.4.3.4.9.3, and ISO/IEC 13818-3 2.4.3.2 for the low sampling frequencies).

use core::f32::consts::FRAC_1_SQRT_2;
use core::ops::Range;
use std::sync::LazyLock;

use triergon_framing::mpeg_audio::{MpegAudioHeader, MpegChannelMode, MpegVersion};

use super::bands::Bands;
use super::requantize::pow2_quarters;
use super::scalefactors::Scalefactors;
use super::side_info::{BlockType, GranuleChannel};
use crate::compat::ffmpeg::Policy;

/// The intensity-stereo scheme of a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Intensity {
    /// MPEG-1: positions 0 to 6 set `tan(is_pos π / 12)`; a band at position 7 (or
    /// above, which a 4-bit scalefactor can code) is not intensity coded.
    Mpeg1,
    /// Low sampling frequencies: positions are steps of `2^(-1/4)`, or of `2^(-1/2)` with
    /// `scale` (`intensity_scale`).
    Lsf { scale: bool },
}

/// Left and right gains of MPEG-1 positions 0 to 6.
static MPEG1_GAINS: LazyLock<[(f32, f32); 7]> = LazyLock::new(|| {
    core::array::from_fn(|position| {
        if position == 6 {
            return (1.0, 0.0);
        }
        let ratio = (position as f64 * core::f64::consts::PI / 12.0).tan();
        ((ratio / (1.0 + ratio)) as f32, (1.0 / (1.0 + ratio)) as f32)
    })
});

impl Intensity {
    /// Left and right gains of position `position`; `None` when it is not intensity coded.
    fn gains(self, position: u8) -> Option<(f32, f32)> {
        match self {
            Intensity::Mpeg1 => MPEG1_GAINS.get(usize::from(position)).copied(),
            Intensity::Lsf { scale } => {
                let step = if scale { 2 } else { 1 };
                // 2^(-step n / 4), n at most 8 for a 4-bit position.
                let gain = |n: u8| pow2_quarters(-step * i32::from(n));
                Some(match position {
                    0 => (1.0, 1.0),
                    p if p % 2 == 1 => (gain(p.div_ceil(2)), 1.0),
                    p => (1.0, gain(p / 2)),
                })
            }
        }
    }
}

/// The joint-stereo tools a frame's mode extension switches on.
#[derive(Clone, Copy, Debug)]
pub(crate) struct JointStereo {
    pub(crate) mid_side: bool,
    pub(crate) intensity: Option<Intensity>,
}

impl JointStereo {
    /// The tools of a joint-stereo frame; `None` for the other modes. The intensity
    /// scale of the low sampling frequencies comes with the right channel's
    /// scalefactors and is set later.
    pub(crate) fn of_frame(header: &MpegAudioHeader) -> Option<JointStereo> {
        (header.channel_mode == MpegChannelMode::JointStereo).then(|| JointStereo {
            mid_side: header.mode_extension & 2 != 0,
            intensity: (header.mode_extension & 1 != 0).then_some(
                if header.version == MpegVersion::Mpeg1 {
                    Intensity::Mpeg1
                } else {
                    Intensity::Lsf { scale: false }
                },
            ),
        })
    }

    /// Undo the joint coding of one granule. The right channel's block type, scalefactors
    /// and zero region place the intensity bands.
    pub(crate) fn apply(
        self,
        left: &mut [f32; 576],
        right: &mut [f32; 576],
        right_info: &GranuleChannel,
        right_sf: &Scalefactors,
        bands: &Bands,
        policy: Policy,
    ) {
        let Some(intensity) = self.intensity else {
            if self.mid_side {
                mid_side(left, right, 0..576);
            }
            return;
        };
        let limits = (matches!(intensity, Intensity::Lsf { .. })
            && policy == Policy::Specification)
            .then(|| Scalefactors::lsf_intensity_limits(right_info));
        let mut stereo = Stereo {
            left,
            right,
            mid_side: self.mid_side,
            intensity,
            limits: limits.as_ref(),
        };
        if right_info.block_type == BlockType::Short {
            stereo.short(right_sf, bands, right_info.mixed);
        } else {
            stereo.long(right_sf, bands, 0..576);
        }
    }
}

struct Stereo<'a> {
    left: &'a mut [f32; 576],
    right: &'a mut [f32; 576],
    mid_side: bool,
    intensity: Intensity,
    limits: Option<&'a Scalefactors>,
}

impl Stereo<'_> {
    /// Lines `range` of long bands, intensity coded from the first band at or above line
    /// `bound`. Bands beyond the last scalefactor take the position of band 20.
    fn long(&mut self, sf: &Scalefactors, bands: &Bands, range: Range<usize>) {
        let bound = self.limits.map_or_else(
            || last_nonzero(self.right, range.clone()),
            |limits| {
                (0..22)
                    .rev()
                    .find_map(|band| {
                        let index = band.min(20);
                        let mut lines = bands.long_band(band);
                        if lines.start >= range.end || sf.long[index] == limits.long[index] {
                            return None;
                        }
                        lines.end = lines.end.min(range.end);
                        let bound = last_nonzero(self.right, lines);
                        (bound != 0).then_some(bound)
                    })
                    .unwrap_or(0)
            },
        );
        let first = (0..22)
            .find(|&b| usize::from(bands.long[b]) >= bound)
            .unwrap_or(22);
        let start = usize::from(bands.long[first]).max(range.start);
        self.plain(range.start..start.min(range.end));
        for b in first..22 {
            let lines = bands.long_band(b);
            if lines.start >= range.end {
                break;
            }
            let index = b.min(20);
            self.band(
                lines,
                sf.long[index],
                self.limits.map_or(u8::MAX, |limits| limits.long[index]),
            );
        }
    }

    /// A short (or mixed) block: each window is intensity coded above its own last
    /// nonzero band. A mixed block's long part is intensity coded only when the whole
    /// short part of the right channel is zero.
    fn short(&mut self, sf: &Scalefactors, bands: &Bands, mixed: bool) {
        let long_lines = if mixed { 36 } else { 0 };
        let first_short = (0..13)
            .find(|&b| 3 * usize::from(bands.short[b]) >= long_lines)
            .unwrap_or(13);
        let mut short_part_zero = true;
        for w in 0..3 {
            let window_lines = |b: usize| {
                let band = bands.short_band(b);
                let start = 3 * band.start + w * band.len();
                start..start + band.len()
            };
            let first = (first_short..13)
                .rev()
                .find(|&b| {
                    let index = b.min(11);
                    let allowed = self
                        .limits
                        .is_none_or(|limits| sf.short[index][w] != limits.short[index][w]);
                    allowed && last_nonzero(self.right, window_lines(b)) > 0
                })
                .map_or(first_short, |b| {
                    short_part_zero = false;
                    b + 1
                });
            for b in first_short..first {
                self.plain(window_lines(b));
            }
            for b in first..13 {
                let index = b.min(11);
                self.band(
                    window_lines(b),
                    sf.short[index][w],
                    self.limits.map_or(u8::MAX, |limits| limits.short[index][w]),
                );
            }
        }
        if mixed {
            if short_part_zero {
                self.long(sf, bands, 0..long_lines);
            } else {
                self.plain(0..long_lines);
            }
        }
    }

    /// One band at intensity position `position`.
    fn band(&mut self, lines: Range<usize>, position: u8, reserved: u8) {
        if position == reserved {
            self.plain(lines);
            return;
        }
        match self.intensity.gains(position) {
            Some((gain_left, gain_right)) => {
                for (l, r) in self.left[lines.clone()]
                    .iter_mut()
                    .zip(&mut self.right[lines])
                {
                    let value = *l;
                    *l = value * gain_left;
                    *r = value * gain_right;
                }
            }
            None => self.plain(lines),
        }
    }

    /// Lines that are not intensity coded.
    fn plain(&mut self, lines: Range<usize>) {
        if self.mid_side {
            mid_side(self.left, self.right, lines);
        }
    }
}

fn mid_side(left: &mut [f32; 576], right: &mut [f32; 576], lines: Range<usize>) {
    for (l, r) in left[lines.clone()].iter_mut().zip(&mut right[lines]) {
        let (mid, side) = (*l, *r);
        *l = (mid + side) * FRAC_1_SQRT_2;
        *r = (mid - side) * FRAC_1_SQRT_2;
    }
}

/// One past the last nonzero line of `lines`, as a line number; 0 when all are zero.
fn last_nonzero(values: &[f32; 576], lines: Range<usize>) -> usize {
    let start = lines.start;
    values[lines]
        .iter()
        .rposition(|&v| v != 0.0)
        .map_or(0, |p| start + p + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_largest_coded_lsf_position_uses_plain_stereo() {
        // The first group uses one bit. The second group has width zero.
        let info = GranuleChannel {
            scalefac_compress: 72,
            ..GranuleChannel::default()
        };
        let mut scalefactors = Scalefactors::default();
        scalefactors.long[0] = 1;
        let bands = Bands::for_rate(22_050).unwrap();
        let stereo = JointStereo {
            mid_side: false,
            intensity: Some(Intensity::Lsf { scale: false }),
        };
        let mut left = [1.0; 576];
        let mut right = [0.0; 576];
        stereo.apply(
            &mut left,
            &mut right,
            &info,
            &scalefactors,
            bands,
            Policy::Specification,
        );
        assert_eq!((left[0], right[0]), (1.0, 0.0));
        assert_eq!(right[usize::from(bands.long[8])], 1.0);
        let mut left = [1.0; 576];
        let mut right = [0.0; 576];
        stereo.apply(
            &mut left,
            &mut right,
            &info,
            &scalefactors,
            bands,
            Policy::Reference,
        );
        assert_eq!((left[0], right[0]), (pow2_quarters(-1), 1.0));
    }
}
