//! Output properties of the decoded picture buffer.

use crate::ps::Sps;
use triergon_pixel::{ColourDescription, FrameRef, Picture, PictureInfo, SampleAspectRatio};

/// What the SPS of a picture says about its output.
#[derive(Debug)]
pub(crate) struct OutInfo {
    /// Conformance window in luma samples (left, right, top, bottom).
    pub(crate) crop: [u32; 4],
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bit_depth: u32,
    pub(crate) sar: (u32, u32),
    pub(crate) colour: ColourDescription,
}

impl OutInfo {
    /// The output description of the pictures of `sps`.
    pub(crate) fn new(sps: &Sps) -> Self {
        let vui = &sps.vui;
        OutInfo {
            crop: sps.conf_win,
            width: sps.width,
            height: sps.height,
            bit_depth: sps.bit_depth_luma,
            sar: vui.sar,
            colour: ColourDescription {
                primaries: vui.colour_primaries,
                transfer: vui.transfer_characteristics,
                matrix: vui.matrix_coeffs,
                full_range: vui.full_range,
                video_signal_type_present: vui.video_signal_type_present,
                colour_description_present: vui.colour_description_present,
            },
        }
    }

    /// Share the visible samples inside the conformance window.
    pub(crate) fn picture(&self, poc: i32, frame: &FrameRef, pts: Option<i64>) -> Option<Picture> {
        let [left, right, top, bottom] = self.crop;
        Picture::from_frame(
            frame.clone(),
            [
                left as usize,
                top as usize,
                (self.width - left - right) as usize,
                (self.height - top - bottom) as usize,
            ],
            PictureInfo {
                bit_depth: self.bit_depth as u8,
                pts,
                sar: SampleAspectRatio::new(self.sar.0, self.sar.1),
                colour: self.colour,
                field_coded: false,
            },
            poc,
        )
    }
}
