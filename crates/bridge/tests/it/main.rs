//! Integration tests of the packet and subtitle bridges.
#![forbid(unsafe_code)]
mod aac_program;
mod access;
mod dvb_ts;
mod framing;
mod matroska_bitmap;
mod matroska_discovery;
mod matroska_feed;
mod mp4_avc_av1;
mod mp4_hevc_aac;
mod subtitle_bridges;
mod subtitle_receivers;
#[path = "../../../playback/tests/it/support/mod.rs"]
#[allow(
    dead_code,
    reason = "the bridge tests use the playback fixtures of their inputs only"
)]
mod support;

use triergon_core::{Result, WorkBudget};
use triergon_playback::{Output, Player, Progress, Source};

fn collect_direct<S: Source>(player: &mut Player<S>, units: u64) -> Result<Vec<Output>> {
    let mut outputs = Vec::new();
    support::bounded("direct player", || {
        let mut slot = None;
        let progress =
            player.read_output(&mut slot, &mut WorkBudget::new(units), &support::off())?;
        if let Some(output) = slot {
            assert!(player.current(&output));
            outputs.push(output);
        }
        Ok(matches!(progress, Progress::Ended))
    })?;
    Ok(outputs)
}
