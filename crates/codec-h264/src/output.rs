//! Cropped output pictures of the decoded picture buffer.

use crate::picture::{Coding, FrameStore};
use crate::ps::Crop;
use triergon_pixel::{FrameRef, Picture, PictureInfo, SampleAspectRatio};

/// Share the cropped samples of a frame that exists in the decoded picture buffer.
pub(crate) fn output_picture(poc: i32, fs: &FrameStore) -> Option<Picture> {
    if fs.non_existing {
        return None;
    }
    let frame = fs.buf.as_ref()?;
    let Crop {
        left,
        top,
        width,
        height,
    } = fs.info.crop;
    Picture::from_frame(
        FrameRef::U8(frame.clone()),
        [left, top, width, height].map(|samples| samples as usize),
        PictureInfo {
            bit_depth: 8,
            pts: fs.pts,
            sar: SampleAspectRatio::new(fs.info.sar.0, fs.info.sar.1),
            colour: fs.info.colour,
            field_coded: fs.coding == Coding::Fields,
        },
        poc,
    )
}
