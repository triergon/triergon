//! Drives finite playback comparison fixtures with caller-selected grants.

use super::playback::{
    Format, Progress, Source,
    probe::{Probe, ProbeProgress},
};
use std::sync::atomic::AtomicBool;
use triergon_core::{Result, WorkBudget};

pub(crate) fn select<S: Source>(
    probe: &mut Probe<S>,
    grant: u64,
    cancel: &AtomicBool,
) -> Result<Format> {
    loop {
        match probe.advance(&mut WorkBudget::new(grant), cancel)? {
            ProbeProgress::Detected(format) => return Ok(format),
            ProbeProgress::NeedInput(_) | ProbeProgress::Yield => {}
        }
    }
}

pub(crate) fn next_output<T, E>(
    mut read: impl FnMut(&mut Option<T>) -> std::result::Result<Progress, E>,
    unexpected: impl FnOnce(Progress) -> E,
) -> std::result::Result<Option<T>, E> {
    let mut slot = None;
    loop {
        match read(&mut slot)? {
            _ if slot.is_some() => return Ok(slot),
            Progress::Ended => return Ok(None),
            Progress::Queued | Progress::NeedInput(_) | Progress::Yield => {}
            progress => return Err(unexpected(progress)),
        }
    }
}
