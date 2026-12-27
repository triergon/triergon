//! The PES feed of a single-program TS188 source, which the progressive and
//! segment readers of `triergon-hls` assemble access units from. The module
//! exports every type a feed's caller names.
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

pub use crate::compat::pes::{AdmittedCarriage, ProgramTrack};
use crate::engine::ts::feed::InPlace;
pub use crate::engine::ts::feed::{FeedEvent, FeedSignal};
pub use triergon_mpegts::compat::pes::{FeedPacket, PesFacts, PesInput, SpentLists};

/// The progressive PES feed of a single-program TS188 source.
pub type ProgressiveFeed = Feed<true>;

/// PES of an independent TS188 segment, with owned payload spans.
pub type SegmentFeed = Feed<false>;

/// Completed PES and table, clock and fault events of a single-program TS188
/// source. Progressive feeds can retain registered carriages as compact
/// payloads. Segment feeds stage each PES before projecting its clock.
#[derive(Debug)]
pub struct Feed<const PROGRESSIVE: bool>(pub(crate) TsEngine);

impl Feed<true> {
    /// A feed of the source `input` reads.
    pub fn new(input: InputCursor, limits: ParseLimits) -> Result<Self> {
        TsEngine::progressive(input, limits)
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

impl Feed<false> {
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
}

impl<const PROGRESSIVE: bool> Feed<PROGRESSIVE> {
    /// The input cursor the feed reads.
    #[inline]
    pub fn input(&self) -> &InputCursor {
        &self.0.input
    }

    /// Applies the source reply and reports whether the cursor accepted it.
    #[inline]
    pub fn provide(&mut self, reply: &SourceReply) -> Result<bool> {
        reply.provide_to(&mut self.0.input)
    }

    /// Advances within the caller's work budget. An event is written directly
    /// to the empty output slot. `Invalid` reports an occupied slot.
    pub fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        event: &mut Option<FeedEvent>,
    ) -> Result<FeedSignal> {
        if event.is_some() {
            return Err(triergon_core::Error::Invalid(
                "PES feed event slot occupied",
            ));
        }
        self.0
            .poll::<InPlace<PROGRESSIVE>>(work, cancel, event)
            .map(|step| step.0)
    }

    /// Source events consumed without delivery since this counter was last taken.
    pub fn take_suppressed_events(&mut self) -> u64 {
        std::mem::take(&mut self.0.suppressed_events)
    }

    /// Returns the consumed PES's lists for the observer of `pid` to reuse.
    pub fn reuse_pes_lists(&mut self, pid: u16, lists: SpentLists) {
        self.0.reuse_pes_lists(pid, lists);
    }
}
