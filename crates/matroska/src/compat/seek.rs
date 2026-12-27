use crate::seek::{
    SeekReceipt, SeekRequest,
    plan::{BlockClock, RecoveryAudio},
};
use crate::timing::BlockTiming;
use crate::{BlockingReader, Error, Result, Track};
use std::{io::Read, num::NonZeroU64, sync::atomic::AtomicBool};
use triergon_core::{
    Rounding, Time, TimeBase,
    container::{CodecId, TrackInfo},
};

/// Blocks by their start in the comparison clock's Segment ticks.
static BLOCK_START: BlockClock = BlockClock {
    delay_ns,
    cutoff_ticks,
    keeps_block,
};
/// Audio selected by Block start.
pub(crate) const AUDIO_AT_BLOCK_START: RecoveryAudio = RecoveryAudio::Blocks(&BLOCK_START);

/// Seek for playback with audio selected by whole block in the prefix
/// recovered for subtitles. Packet timing and the video landing stay in the
/// normal reader's source clock.
pub fn at_block_start<R: Read>(
    reader: &mut BlockingReader<R>,
    track: usize,
    requested_ns: i64,
    cancel: &AtomicBool,
) -> Result<SeekReceipt> {
    reader.seek_request(
        SeekRequest {
            track,
            requested_ns,
            playback_preroll: true,
        },
        AUDIO_AT_BLOCK_START,
        cancel,
    )
}

fn delay_ns(track: &Track, scale_ns: NonZeroU64) -> Result<u64> {
    if track.codec_delay_ns == 0 {
        return Ok(0);
    }
    let rate = track.sample_rate;
    if !rate.is_finite() || rate <= 0.0 {
        return Err(Error::Invalid("seek codec-delay sample rate"));
    }
    // The packet comparison uses the integral audio sample rate and
    // counts initial padding in samples before rescaling to Segment ticks.
    let rate = rate as i32;
    if rate == 0 {
        // A positive sub-Hz rate has no integral comparison clock.
        return Ok(0);
    }
    let rate = rate as u64;
    // Opus pre-skip counts samples at 48 kHz (RFC 7845 §5.1).
    let padding_rate = if track.codec() == CodecId::Opus {
        48_000
    } else {
        rate
    };
    let samples = Time::new(i128::from(track.codec_delay_ns), 1_000_000_000)?
        .to_ticks(TimeBase::new(1, padding_rate)?, Rounding::NearestAway)?;
    let ticks = Time::new(samples, u128::from(rate))?.to_ticks(
        TimeBase::new(scale_ns.get(), 1_000_000_000)?,
        Rounding::NearestAway,
    )?;
    u64::try_from(ticks)
        .ok()
        .and_then(|ticks| ticks.checked_mul(scale_ns.get()))
        .ok_or(Error::Overflow)
}

fn cutoff_ticks(
    actual_ns: i64,
    video_delay_ns: u64,
    delay_ns: u64,
    scale: NonZeroU64,
) -> Result<i64> {
    let ticks = (i128::from(actual_ns) + i128::from(video_delay_ns)) / i128::from(scale.get());
    let start = super::clock::block_start_ticks(ticks, video_delay_ns, scale)?;
    let cutoff = start - i128::from(delay_ns / scale);
    i64::try_from(cutoff).map_err(|_| Error::Overflow)
}

fn keeps_block(timing: BlockTiming, cutoff_ticks: i64) -> Result<bool> {
    Ok(super::clock::block_start_ticks(
        timing.timestamp_ticks,
        timing.codec_delay_ns,
        timing.scale_ns,
    )? >= i128::from(cutoff_ticks))
}
