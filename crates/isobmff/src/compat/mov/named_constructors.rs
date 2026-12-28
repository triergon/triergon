//! Constructors that each name one packet source or one view of an encoded track.
use super::{
    cursor::{
        CompleteSource, DemuxTrack, EditPlans, FrontMedia, PacketCursor, PacketLimits,
        PacketSource, ResumePoint, TrackSelection,
    },
    encoded_edits::{EncodedEditContext, EncodedEditJob, EncodedEditLimits, EncodedEditView},
    encoded_metadata::EncodedSelection,
    encoded_stream::{EncodedEntryView, EncodedStream, EncodedStreamJob},
    index::{GlobalSeekJob, SeekLimits},
};
use crate::{
    config::ConfigurationLimits, fragment::Trex, interleave::ForwardRegularMdat,
    movie::TrackHeader, payload::TerminalMdat, table::SampleTable,
};
use std::ops::Range;
use triergon_core::{Budget, InputCursor, Result};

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

impl<'a> EncodedStreamJob<'a> {
    /// Reads the first description under [`EncodedEntryView::Regular`].
    pub fn new(
        header: &'a TrackHeader,
        table: &SampleTable,
        input: &InputCursor,
        major_brand: Option<[u8; 4]>,
        limits: ConfigurationLimits,
    ) -> Result<Self> {
        let selection = EncodedSelection {
            major_brand,
            description: 1,
            limits,
        };
        Self::with_view(header, table, input, selection, EncodedEntryView::Regular)
    }

    /// Reads a description under [`EncodedEntryView::Metadata`].
    pub fn new_description_with_metadata(
        header: &'a TrackHeader,
        table: &SampleTable,
        input: &InputCursor,
        selection: EncodedSelection,
    ) -> Result<Self> {
        Self::with_view(header, table, input, selection, EncodedEntryView::Metadata)
    }

    /// Reads a description under [`EncodedEntryView::Contexts`].
    pub fn new_description_with_contexts(
        header: &'a TrackHeader,
        table: &SampleTable,
        input: &InputCursor,
        selection: EncodedSelection,
    ) -> Result<Self> {
        Self::with_view(header, table, input, selection, EncodedEntryView::Contexts)
    }

    /// Reads a description under [`EncodedEntryView::RangePlayback`].
    pub fn new_range_playback(
        header: &'a TrackHeader,
        table: &SampleTable,
        input: &InputCursor,
        selection: EncodedSelection,
    ) -> Result<Self> {
        Self::with_view(
            header,
            table,
            input,
            selection,
            EncodedEntryView::RangePlayback,
        )
    }
}

impl<'a> EncodedEditJob<'a> {
    /// Plans an edit under [`EncodedEditView::DependencyTable`].
    pub fn new_with_dependency_table(
        context: EncodedEditContext<'a>,
        configs: &[EncodedStream],
        input: &InputCursor,
        limits: EncodedEditLimits,
    ) -> Result<Self> {
        Self::with_view(
            context,
            configs,
            input,
            limits,
            EncodedEditView::DependencyTable,
        )
    }

    /// Plans an edit under [`EncodedEditView::RecoveryGroups`].
    pub fn new_with_recovery_groups(
        context: EncodedEditContext<'a>,
        configs: &[EncodedStream],
        input: &InputCursor,
        limits: EncodedEditLimits,
    ) -> Result<Self> {
        Self::with_view(
            context,
            configs,
            input,
            limits,
            EncodedEditView::RecoveryGroups,
        )
    }

    /// Plans an edit under [`EncodedEditView::RecoveryContexts`].
    pub fn new_with_recovery_contexts(
        context: EncodedEditContext<'a>,
        configs: &[EncodedStream],
        input: &InputCursor,
        limits: EncodedEditLimits,
    ) -> Result<Self> {
        Self::with_view(
            context,
            configs,
            input,
            limits,
            EncodedEditView::RecoveryContexts,
        )
    }

    /// Plans an edit under [`EncodedEditView::RangePlayback`].
    pub fn new_range_playback(
        context: EncodedEditContext<'a>,
        configs: &[EncodedStream],
        input: &InputCursor,
        limits: EncodedEditLimits,
    ) -> Result<Self> {
        Self::with_view(
            context,
            configs,
            input,
            limits,
            EncodedEditView::RangePlayback,
        )
    }
}
