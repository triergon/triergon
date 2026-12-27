//! Constructors that name one kind of [`PacketSource`] or [`CompleteSource`] each.
use super::{
    cursor::{
        CompleteSource, DemuxTrack, EditPlans, FrontMedia, PacketCursor, PacketLimits,
        PacketSource, ResumePoint, TrackSelection,
    },
    index::{GlobalSeekJob, SeekLimits},
};
use crate::{fragment::Trex, interleave::ForwardRegularMdat, payload::TerminalMdat};
use std::ops::Range;
use triergon_core::{Budget, Result};

impl<'a> PacketCursor<'a> {
    /// A cursor over a [partial source](PacketSource::Partial).
    pub fn new(
        budget: &Budget,
        tracks: &[DemuxTrack<'a>],
        media: &'a [Range<u64>],
        limits: PacketLimits,
    ) -> Result<Self> {
        Self::with_source(budget, tracks, media, limits, PacketSource::Partial)
    }

    /// A cursor over a [complete source](PacketSource::COMPLETE).
    pub fn new_complete_source(
        budget: &Budget,
        tracks: &[DemuxTrack<'a>],
        media: &'a [Range<u64>],
        limits: PacketLimits,
    ) -> Result<Self> {
        Self::with_source(budget, tracks, media, limits, PacketSource::COMPLETE)
    }

    /// A cursor over a complete source [edited](PacketSource::edited) by `plans`.
    pub fn new_encoded_regular(
        budget: &Budget,
        tracks: &[DemuxTrack<'a>],
        media: &'a [Range<u64>],
        limits: PacketLimits,
        plans: EditPlans<'a>,
    ) -> Result<Self> {
        Self::with_source(budget, tracks, media, limits, PacketSource::edited(plans))
    }

    /// A cursor over a [complete source](PacketSource::Complete) that yields the
    /// packets of the tracks whose position passes `include`.
    pub fn new_projected(
        budget: &Budget,
        tracks: &[DemuxTrack<'a>],
        media: &'a [Range<u64>],
        limits: PacketLimits,
        plans: Option<EditPlans<'a>>,
        include: impl FnMut(usize) -> bool,
    ) -> Result<Self> {
        let source = PacketSource::Complete(CompleteSource {
            edits: plans,
            tracks: TrackSelection::new(tracks.len(), include)?,
        });
        Self::with_source(budget, tracks, media, limits, source)
    }

    /// A cursor over the [extents](FrontMedia::Extents) of a forward-only input.
    pub fn new_front_source(
        budget: &Budget,
        tracks: &[DemuxTrack<'a>],
        media: &'a [Range<u64>],
        terminal: Option<TerminalMdat>,
        limits: PacketLimits,
    ) -> Result<Self> {
        Self::new_front_fragmented(budget, tracks, media, terminal, &[], limits)
    }

    /// A cursor over the [extents](FrontMedia::Extents) of a forward-only fragmented
    /// movie.
    pub fn new_front_fragmented(
        budget: &Budget,
        tracks: &[DemuxTrack<'a>],
        media: &'a [Range<u64>],
        terminal: Option<TerminalMdat>,
        defaults: &'a [Trex],
        limits: PacketLimits,
    ) -> Result<Self> {
        let source = PacketSource::Front(FrontMedia::Extents { terminal, defaults });
        Self::with_source(budget, tracks, media, limits, source)
    }

    /// A cursor over the [first `mdat`](FrontMedia::FirstMdat) of a forward-only input.
    pub fn new_front_regular(
        budget: &Budget,
        tracks: &[DemuxTrack<'a>],
        media: &'a [Range<u64>],
        bounds: ForwardRegularMdat,
        limits: PacketLimits,
    ) -> Result<Self> {
        let source = PacketSource::Front(FrontMedia::FirstMdat(bounds));
        Self::with_source(budget, tracks, media, limits, source)
    }

    /// A cursor over a forward-only input [edited](FrontMedia::Edited) by `plans`.
    pub fn new_front_with_encoded_edits(
        budget: &Budget,
        tracks: &[DemuxTrack<'a>],
        media: &'a [Range<u64>],
        limits: PacketLimits,
        plans: EditPlans<'a>,
    ) -> Result<Self> {
        let source = PacketSource::Front(FrontMedia::Edited(plans));
        Self::with_source(budget, tracks, media, limits, source)
    }

    /// [`resume_at`](Self::resume_at) for a [replay](Self::fork_checked_replay) or a
    /// [rewound](Self::rewind_at_end) cursor.
    pub fn resume_checked_replay(self, starts: &[ResumePoint]) -> Result<Self> {
        self.resume_at(starts)
    }
}

impl<'a> GlobalSeekJob<'a> {
    /// A seek over a complete source with plain edit handling.
    pub fn new_complete_source_rescaled(
        pool: &Budget,
        tracks: &[DemuxTrack<'a>],
        media: &'a [Range<u64>],
        track_id: u32,
        timestamp: i64,
        limits: SeekLimits,
    ) -> Result<Self> {
        let source = CompleteSource::default();
        Self::with_source(pool, tracks, media, (track_id, timestamp), limits, source)
    }

    /// A seek over a complete source edited by `plans`.
    pub fn new_encoded_regular_rescaled(
        pool: &Budget,
        tracks: &[DemuxTrack<'a>],
        media: &'a [Range<u64>],
        reference: (u32, i64),
        limits: SeekLimits,
        plans: EditPlans<'a>,
    ) -> Result<Self> {
        let source = CompleteSource {
            edits: Some(plans),
            tracks: TrackSelection::ALL,
        };
        Self::with_source(pool, tracks, media, reference, limits, source)
    }

    /// A seek of the tracks whose position passes `include`.
    pub fn new_projected(
        pool: &Budget,
        tracks: &[DemuxTrack<'a>],
        media: &'a [Range<u64>],
        reference: (u32, i64),
        limits: SeekLimits,
        plans: Option<EditPlans<'a>>,
        include: impl FnMut(usize) -> bool,
    ) -> Result<Self> {
        let source = CompleteSource {
            edits: plans,
            tracks: TrackSelection::new(tracks.len(), include)?,
        };
        Self::with_source(pool, tracks, media, reference, limits, source)
    }
}
