//! The PES feed of a single-program TS188 source, which the progressive and
//! segment readers of `triergon-hls` assemble access units from.
//!
//! A feed consumes the validated carriers of its tracks directly and delivers
//! completed PES packets with their demux clock; it delivers only the rare
//! table, clock and fault events of the source whole.

use crate::Result;
use crate::engine::ts::{Delivery, TsEngine};
use std::sync::atomic::AtomicBool;
use triergon_core::source::SourceReply;
use triergon_core::{InputCursor, WorkBudget};
use triergon_mpegts::{ParseLimits, clock::SourceTimePolicy, psi::DescriptorNamespace};

use crate::engine::ts::feed::InPlace;
pub use crate::engine::ts::feed::{FeedSignal, FeedStep};
pub use triergon_mpegts::compat::pes::{FeedPacket, PesFacts, PesInput, SpentLists};

/// The progressive PES feed of a single-program TS188 source: the PES of the tracks
/// found in its PMT, those of a registered carriage (AVC, HEVC, AAC) as compact
/// payloads, for a reader that polls it itself rather than through a
/// [`Player`](crate::Player).
#[derive(Debug)]
pub struct ProgressiveFeed(pub(crate) TsEngine);

impl ProgressiveFeed {
    /// A feed of the source `input` reads.
    pub fn new(input: InputCursor, limits: ParseLimits) -> Result<Self> {
        TsEngine::progressive(input, limits)
    }

    /// The input cursor the feed reads.
    #[inline]
    pub fn input(&self) -> &InputCursor {
        &self.0.input
    }

    /// Hands a source reply to the input; true when it was accepted.
    #[inline]
    pub fn provide(&mut self, reply: &SourceReply) -> Result<bool> {
        self.0.provide(reply)
    }

    /// Advances within the caller's work budget. An event is written directly
    /// to the empty output slot. `Invalid` reports an occupied slot.
    pub fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        event: &mut Option<FeedStep>,
    ) -> Result<FeedSignal> {
        poll::<true>(&mut self.0, work, cancel, event)
    }

    /// Source events the feed consumed without delivering since the last call.
    #[inline]
    pub fn take_suppressed_events(&mut self) -> u64 {
        self.0.take_suppressed_events()
    }

    /// Hands a consumed PES's lists back to the observer of `pid` for its next PES.
    #[inline]
    pub fn reuse_pes_lists(&mut self, pid: u16, lists: SpentLists) {
        self.0.reuse_pes_lists(pid, lists);
    }
}

/// Which PMT carriages a TS188 segment feed admits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentProfile {
    /// AVC video and ADTS AAC audio.
    AvcAac,
    /// AVC or HEVC video and ADTS AAC, AC-3 or E-AC-3 audio.
    Media,
}

/// PES of one independent TS188 segment, with owned payload spans and the
/// in-band PAT and PMT. Polling stages a completed PES before projecting its clock.
#[derive(Debug)]
pub struct SegmentFeed(TsEngine);

impl SegmentFeed {
    /// Opens the segment at the supplied input cursor.
    pub fn new(input: InputCursor, limits: ParseLimits, profile: SegmentProfile) -> Result<Self> {
        TsEngine::segment(
            input,
            limits,
            SourceTimePolicy::Unanchored,
            DescriptorNamespace::Unspecified,
            match profile {
                SegmentProfile::AvcAac => Delivery::AvcAacFeed,
                SegmentProfile::Media => Delivery::MediaFeed,
            },
        )
        .map(Self)
    }

    /// Applies the source reply and reports whether the cursor accepted it.
    pub fn provide(&mut self, reply: &SourceReply) -> Result<bool> {
        self.0.provide(reply)
    }

    /// Advances within the caller's work budget. An event is written directly
    /// to the empty output slot. `Invalid` reports an occupied slot.
    pub fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        event: &mut Option<FeedStep>,
    ) -> Result<FeedSignal> {
        poll::<false>(&mut self.0, work, cancel, event)
    }

    /// Source events consumed without delivery since this counter was last taken.
    pub fn take_suppressed_events(&mut self) -> u64 {
        self.0.take_suppressed_events()
    }

    /// Returns the consumed PES's lists for the observer of `pid` to reuse.
    pub fn reuse_pes_lists(&mut self, pid: u16, lists: SpentLists) {
        self.0.reuse_pes_lists(pid, lists);
    }
}

#[inline]
fn poll<const PROGRESSIVE: bool>(
    engine: &mut TsEngine,
    work: &mut WorkBudget,
    cancel: &AtomicBool,
    event: &mut Option<FeedStep>,
) -> Result<FeedSignal> {
    if event.is_some() {
        return Err(triergon_core::Error::Invalid(
            "HLS feed event slot occupied",
        ));
    }
    engine
        .poll::<InPlace<PROGRESSIVE>>(work, cancel, event)
        .map(|step| step.0)
}
