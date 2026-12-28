//! AAC timestamp projection on the demux frame grid.

use triergon_core::{Error, Result, Rounding, Time, TimeBase};

/// The AAC demux clock in 90 kHz ticks. The decode and presentation
/// time share one tick on this projection. Source DTS stays on the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HlsAacDemuxClock90 {
    /// The presentation and decode tick.
    pub pts_and_dts: i64,
    /// The frame duration in ticks, rounded down.
    pub duration: i64,
}

// Keep the tick displacement from the nearest rounded frame-grid point.
pub(crate) fn step_on_frame_grid(
    tick: TimeBase,
    pts: i64,
    duration: Time,
    step: i128,
) -> Result<i64> {
    let numerator = u64::try_from(duration.numerator())
        .map_err(|_| Error::Invalid("AAC segment frame duration"))?;
    let denominator = u64::try_from(duration.denominator()).map_err(|_| Error::Overflow)?;
    let frame = TimeBase::new(numerator, denominator)?;
    let current =
        Time::from_ticks(i128::from(pts), tick)?.to_ticks(frame, Rounding::NearestAway)?;
    let adjacent = current.checked_add(step).ok_or(Error::Overflow)?;
    let project = |index| Time::from_ticks(index, frame)?.to_ticks(tick, Rounding::NearestAway);
    let delta = project(adjacent)?
        .checked_sub(project(current)?)
        .ok_or(Error::Overflow)?;
    i64::try_from(i128::from(pts).checked_add(delta).ok_or(Error::Overflow)?)
        .map_err(|_| Error::Overflow)
}
