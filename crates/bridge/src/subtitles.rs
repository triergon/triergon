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

use std::{convert::Infallible, num::NonZeroUsize};
use triergon_core::{BudgetVec, Result, WorkBudget};

/// Progress of a receiver driven by complete packets or access units. Every
/// receiver and transport bridge here has the same verbs: `provide` takes an
/// input, `step(work, cancel)` advances, `finish` ends the input and `reset`
/// discards state for a seek.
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

/// Geometry a consumer accepts from a packet-clock bitmap queue.
#[derive(Clone, Copy, Debug)]
pub struct BitmapQueueLimits {
    /// The smallest accepted canvas side, in pixels.
    pub minimum_canvas_side: u32,
    /// The largest accepted canvas or PGS rectangle side, in pixels.
    pub maximum_side: u32,
    /// Rectangles inspected in decoder order.
    pub maximum_rectangles: NonZeroUsize,
}

impl Default for BitmapQueueLimits {
    fn default() -> Self {
        Self {
            minimum_canvas_side: 160,
            maximum_side: 8192,
            maximum_rectangles: const { NonZeroUsize::new(8).unwrap() },
        }
    }
}

impl BitmapQueueLimits {
    fn accepts_canvas(self, width: u32, height: u32) -> bool {
        let sides = self.minimum_canvas_side..=self.maximum_side;
        sides.contains(&width) && sides.contains(&height)
    }
}
