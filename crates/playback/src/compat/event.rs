//! Events produced by reference-compatible packet delivery.

use super::pes::AdmittedCarriage;
use crate::TrackKey;
use triergon_core::Error;
use triergon_mpegts::compat::pes::{DemuxPacket, DemuxTimeView};

/// The transport packet delivery and carriage facts of a compatibility policy.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "retain the PES in the caller's event slot"
)]
pub enum DemuxEvent {
    /// A demux PES of a selected TS track.
    Pes {
        /// The PES and its payload spans.
        packet: DemuxPacket,
        /// Its times on the program's demux clock.
        clock: DemuxTimeView,
    },
    /// The carriage of a selected TS track, admitted from the active PMT.
    Carriage(AdmittedCarriage),
    /// A selected TS track the demux view refuses.
    Refusal {
        /// The selected track, which delivers no more demux PES.
        track: TrackKey,
        /// Why it is refused.
        error: Error,
        /// The ordinal of the source event the refusal follows.
        source_event_ordinal: u64,
    },
}
