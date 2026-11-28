//! Subtitle receivers over playback packets: text cues ([`text`]), closed
//! captions ([`caption`]), PGS and DVD bitmaps ([`bitmap`]) and the tracks and
//! streams that feed them in Matroska ([`matroska`]), MP4 ([`mp4_dvd`]) and MPEG-TS
//! ([`ts`]). Of the access-unit half they use only the Matroska demux clock.
pub mod bitmap;
pub mod caption;
pub mod matroska;
pub mod mp4_dvd;
pub mod text;
pub mod ts;

use triergon_core::{BudgetVec, Result, WorkBudget};

#[inline(always)]
fn copy_prefix(output: &mut BudgetVec<u8>, bytes: &[u8], work: &mut WorkBudget) -> Result<usize> {
    let count = work.take(bytes.len() as u64) as usize;
    if count != 0 {
        output.try_extend_from_slice(&bytes[..count])?;
    }
    Ok(count)
}
