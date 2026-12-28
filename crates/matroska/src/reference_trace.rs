//! Trace projections available with the `reference-trace` feature.
//!
//! [`Colour::trace_fields`](crate::colour::Colour::trace_fields) encodes a track's
//! colour properties, content light level and mastering display metadata in the
//! colour trace's 32 integer fields.
use crate::compat::seek::AUDIO_AT_BLOCK_START;
use crate::{BlockingReader, MatroskaSeekReceipt, Result, Track};
use std::io::Read;

mod colour;

/// Whether the seek trace includes initial padding after reopening at the start.
pub fn seek_initial_trim<R: Read>(
    reader: &BlockingReader<R>,
    track: usize,
    landing: &MatroskaSeekReceipt,
) -> Result<bool> {
    if !landing.replays_from_start {
        return Ok(false);
    }
    let tracks = reader.tracks();
    let landed = crate::seek::landing_track(tracks, track)?;
    let time = i128::from(landing.actual_ns) + i128::from(landed.codec_delay_ns);
    let mut delay = 0;
    for audio in tracks.iter().filter(|track| track.kind == Track::AUDIO) {
        delay = delay.max(AUDIO_AT_BLOCK_START.delay_ns(audio, reader.scale())?);
    }
    Ok(delay != 0 && time < i128::from(delay))
}

/// The reader's zlib decoding of one complete stream.
pub mod zlib {
    pub use crate::zlib::{InflateLimits, decompress};
}
