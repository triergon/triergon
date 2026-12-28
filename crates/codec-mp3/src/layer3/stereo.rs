//! Joint stereo of Layer III: mid/side (ISO/IEC 11172-3 2.4.3.4.9.2) and intensity
//! stereo (2.4.3.4.9.3, and ISO/IEC 13818-3 2.4.3.2 for the low sampling frequencies).

use core::f32::consts::FRAC_1_SQRT_2;
use core::ops::Range;
use std::sync::LazyLock;

use triergon_framing::mpeg_audio::{MpegAudioHeader, MpegChannelMode, MpegVersion};

use super::bands::{Bands, MIXED_LONG_LINES};
use super::requantize::pow2_quarters;
use super::scalefactors::Scalefactors;
use super::side_info::{GranuleChannel, Window};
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

    /// Undoes the joint coding of one granule. The right channel's block type, scalefactors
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
        if let Window::Short { mixed, .. } = right_info.window {
            stereo.short(right_sf, bands, mixed);
        } else {
            stereo.long(right_sf, bands, 576);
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
    fn long(&mut self, sf: &Scalefactors, bands: &Bands, last_line: usize) {
        let end = bands
            .long
            .partition_point(|&line| usize::from(line) < last_line);
        let limits = self.limits;
        self.apply_bands((0..end).map(|band| {
            let position = band.min(20);
            IntensityBand {
                lines: bands.long_band(band),
                position: sf.long[position],
                reserved: limits.map_or(u8::MAX, |limits| limits.long[position]),
            }
        }));
    }

    /// A mixed block's long part is intensity coded only when all short windows are zero.
    fn short(&mut self, sf: &Scalefactors, bands: &Bands, mixed: bool) {
        let first = if mixed {
            bands.first_mixed_short_band()
        } else {
            0
        };
        let limits = self.limits;
        let mut short_part_zero = true;
        for window in 0..3 {
            short_part_zero &= self.apply_bands((first..13).map(|band| {
                let position = band.min(11);
                IntensityBand {
                    lines: bands.short_window(band, window),
                    position: sf.short[position][window],
                    reserved: limits.map_or(u8::MAX, |limits| limits.short[position][window]),
                }
            }));
        }
        if mixed {
            if short_part_zero {
                self.long(sf, bands, MIXED_LONG_LINES);
            } else {
                self.plain(0..MIXED_LONG_LINES);
            }
        }
    }

    /// Applies intensity above the last nonzero band of one window. The right channel's
    /// lines alone bound the zero part, whatever position that band codes.
    /// Returns true when there is no such nonzero band.
    fn apply_bands(
        &mut self,
        bands: impl DoubleEndedIterator<Item = IntensityBand> + ExactSizeIterator + Clone,
    ) -> bool {
        let first = bands
            .clone()
            .rposition(|band| self.right[band.lines].iter().any(|&line| line != 0.0))
            .map_or(0, |last| last + 1);
        for (number, band) in bands.enumerate() {
            if number < first {
                self.plain(band.lines);
            } else {
                self.band(band.lines, band.position, band.reserved);
            }
        }
        first == 0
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

struct IntensityBand {
    lines: Range<usize>,
    position: u8,
    reserved: u8,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The right channel's zero part starts above its last nonzero line, even when that
    /// line's band carries the reserved position.
    #[test]
    fn a_nonzero_band_at_the_reserved_position_still_bounds_the_zero_part() {
        let info = GranuleChannel {
            scalefac_compress: 72,
            ..GranuleChannel::default()
        };
        let mut scalefactors = Scalefactors::default();
        scalefactors.long[2] = 1; // the largest value of a one-bit position
        let bands = Bands::for_rate(22_050).unwrap();
        let stereo = JointStereo {
            mid_side: false,
            intensity: Some(Intensity::Lsf { scale: false }),
        };
        let mut left = [1.0; 576];
        let mut right = [0.0; 576];
        right[bands.long_band(0)].fill(0.5);
        right[bands.long_band(2)].fill(0.5);
        stereo.apply(
            &mut left,
            &mut right,
            &info,
            &scalefactors,
            bands,
            Policy::Specification,
        );
        assert!(right[bands.long_band(1)].iter().all(|&line| line == 0.0));
        assert!(
            right[bands.long_band(3)]
                .iter()
                .all(|line| line.to_bits() == 1.0_f32.to_bits())
        );
    }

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
