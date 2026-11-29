//! Subtitle receivers over playback packets: text cues ([`text`]), closed
//! captions ([`caption`]), PGS and DVD bitmaps ([`bitmap`]) and the tracks and
//! streams that feed them in Matroska ([`matroska`]), MP4 ([`mp4_dvd`]) and MPEG-TS
//! ([`ts`]).
#![expect(
    clippy::large_enum_variant,
    clippy::result_large_err,
    reason = "subtitle steps and refusals retain bounded packet owners inline"
)]
pub mod bitmap;
pub mod caption;
pub mod matroska;
pub mod mp4_dvd;
pub mod text;
pub mod ts;

use std::convert::Infallible;
use triergon_core::{BudgetVec, Result, WorkBudget};

/// Progress of a receiver driven by complete packets or access units.
#[derive(Debug)]
pub enum ReceiverStep<T, R = Infallible> {
    /// Continue the receiver with more work.
    Yield,
    /// Provide the next packet or mark the end of input.
    NeedPacket,
    /// A decoded output.
    Output(T),
    /// The receiver declined an input and can take the next one.
    Refused(R),
    /// The receiver drained its input and outputs.
    Finished,
}

#[inline(always)]
fn copy_prefix(output: &mut BudgetVec<u8>, bytes: &[u8], work: &mut WorkBudget) -> Result<usize> {
    let count = work.take(bytes.len() as u64) as usize;
    if count != 0 {
        output.try_extend_from_slice(&bytes[..count])?;
    }
    Ok(count)
}

/// A packet-clock bitmap queue's action. A clear removes the current picture.
/// The bitmap adapters accept canvases from 160 to 8,192 pixels per side and
/// inspect at most eight rectangles in decoder order.
#[derive(Clone, Copy, Debug)]
pub enum BitmapQueueAction<P> {
    /// Clear the current picture.
    Clear {
        /// Time of the clear in nanoseconds.
        at_ns: i64,
    },
    /// Display the picture.
    Show(P),
}

const MAXIMUM_QUEUE_RECTANGLES: usize = 8;
const MAXIMUM_QUEUE_SIDE: u32 = 8192;

fn queue_canvas_dimensions(width: u32, height: u32) -> bool {
    (160..=MAXIMUM_QUEUE_SIDE).contains(&width) && (160..=MAXIMUM_QUEUE_SIDE).contains(&height)
}
