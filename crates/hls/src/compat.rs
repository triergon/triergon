//! Compatibility projections of HLS access units.

pub mod clock;

use crate::progressive::{TsProgressiveLimits, TsProgressiveReader};
use triergon_core::{InputCursor, Result, source::Source};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum StartupSei {
    RequireDelimiter,
    AllowSamePes,
}

/// Reads progressive TS188 with one leading AVC SEI allowed in the first
/// delimiter's PES. The source clock and bytes are preserved.
/// Fails as [`TsProgressiveReader::new`] does.
pub fn progressive<S: Source>(
    input: InputCursor,
    source: S,
    limits: TsProgressiveLimits,
) -> Result<TsProgressiveReader<S>> {
    TsProgressiveReader::with_startup(input, source, limits, StartupSei::AllowSamePes)
}
