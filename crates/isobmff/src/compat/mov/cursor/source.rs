//! What a packet cursor's tracks and media cover of their source.
use super::DemuxTrack;
use crate::{
    compat::mov::encoded_edits::EncodedEditPlan, fragment::Trex, interleave::ForwardRegularMdat,
    payload::TerminalMdat,
};
use std::ops::Range;
use triergon_core::{BudgetVec, Error, Result};

/// The encoded edit plans of a movie's tracks, one entry per track in the order the
/// tracks are given; `None` for a track without one.
pub type EditPlans<'a> = &'a [Option<EncodedEditPlan>];

/// What the tracks and media given to a [`PacketCursor`](super::PacketCursor) cover of
/// their source. It decides the packet order, where a track without a stated start
/// begins, which edits apply and how sample ranges are checked.
#[derive(Clone, Copy, Debug)]
pub enum PacketSource<'a> {
    /// A part of a file, such as a range of fragments without the samples before them,
    /// merged as the demuxer reads a seekable input. A fragment-only track whose first
    /// sample has no decode time fails with `Error::Unsupported` at that sample.
    Partial,
    /// Every sample of the file from its start, merged as the demuxer reads a seekable
    /// input. A fragment-only track whose first sample has no decode time starts at
    /// zero, as the demuxer has it; the source sample's times stay unknown.
    Complete(CompleteSource<'a>),
    /// A forward-only input read from its start, with the movie metadata before the
    /// media. Packets come in file order, and a fragment-only track whose first sample
    /// has no decode time starts at zero.
    Front(FrontMedia<'a>),
}

impl<'a> PacketSource<'a> {
    /// A complete source whose tracks all yield packets, with plain edit handling.
    pub const COMPLETE: Self = Self::Complete(CompleteSource {
        edits: None,
        tracks: TrackSelection::ALL,
    });

    /// A complete source whose tracks all yield packets, with edited tracks following
    /// `plans`.
    pub const fn edited(plans: EditPlans<'a>) -> Self {
        Self::Complete(CompleteSource {
            edits: Some(plans),
            tracks: TrackSelection::ALL,
        })
    }
}

/// How the tracks of a complete source are read; every track with plain edit handling
/// by default.
#[derive(Clone, Copy, Debug, Default)]
pub struct CompleteSource<'a> {
    /// The encoded edits that edited tracks follow in place of the plain edit handling.
    /// `Error::Invalid` when a plan does not belong to its track.
    pub edits: Option<EditPlans<'a>>,
    /// The tracks that yield packets. The sample ranges of every track are checked, but
    /// only these need supported clocks and edits.
    pub tracks: TrackSelection,
}

/// The media of a forward-only input, as far as its metadata states it.
#[derive(Clone, Copy, Debug)]
pub enum FrontMedia<'a> {
    /// The given extents, then `terminal`, a final size-zero `mdat` whose end is
    /// unknown: samples from its payload on are checked against it. `Error::Invalid`
    /// when it overlaps the last extent.
    Extents {
        /// The final `mdat` of unknown size, if any.
        terminal: Option<TerminalMdat>,
        /// The movie's `trex` defaults. A track with one applies its initialization
        /// edit to its fragments, also when its first fragment comes after other media.
        defaults: &'a [Trex],
    },
    /// The first `mdat` of unedited regular tracks. Samples declared past it are not
    /// checked yet: read a packet's bytes only once the `mdat` that holds them has been
    /// reached. `Error::Unsupported` for edits or fragments.
    FirstMdat(ForwardRegularMdat),
    /// One extent that holds every sample of regular tracks whose edits follow these
    /// plans. `Error::Unsupported` for fragments, for more than one extent, and at a
    /// packet that starts before the previous one ends.
    Edited(EditPlans<'a>),
}

/// Which of a movie's tracks, by position in catalogue order, take part in a cursor or
/// a seek.
#[derive(Clone, Copy, Debug, Default)]
pub struct TrackSelection {
    /// A bit for each position left out.
    excluded: u64,
}

impl TrackSelection {
    /// Every track.
    pub const ALL: Self = Self { excluded: 0 };

    /// The tracks among the first `count` whose position passes `include`.
    /// `Error::Unsupported` for more than 64 tracks.
    pub fn new(count: usize, mut include: impl FnMut(usize) -> bool) -> Result<Self> {
        if count > 64 {
            return Err(Error::Unsupported("selection among more than 64 tracks"));
        }
        let excluded = (0..count)
            .filter(|&at| !include(at))
            .fold(0, |excluded, at| excluded | 1 << at);
        Ok(Self { excluded })
    }

    /// Checks that no position past `count` tracks is left out.
    pub(crate) fn require_tracks(self, count: usize) -> Result<()> {
        if u64::BITS - self.excluded.leading_zeros() > count as u32 {
            return Err(Error::Invalid("track selection coverage"));
        }
        Ok(())
    }

    pub(crate) fn is_all(self) -> bool {
        self.excluded == 0
    }

    pub(crate) fn includes(self, index: usize) -> bool {
        self.excluded & (1 << index) == 0
    }

    /// How many of `count` tracks are selected.
    pub(crate) fn len(self, count: usize) -> usize {
        count - self.excluded.count_ones() as usize
    }

    /// Keeps the selected entries of a list with one entry per track, in order.
    pub(crate) fn retain<T>(self, entries: &mut BudgetVec<T>) {
        if self.is_all() {
            return;
        }
        let mut kept = 0;
        for index in 0..entries.len() {
            if self.includes(index) {
                entries.as_mut_slice().swap(kept, index);
                kept += 1;
            }
        }
        entries.truncate(kept);
    }
}

/// The part of a [`PacketSource`] a cursor consults while it runs.
#[derive(Clone, Copy, Debug)]
pub(super) enum Source {
    Partial,
    Complete,
    Front(FrontBound),
}

/// How a forward-only cursor checks samples beyond the stated extents.
#[derive(Clone, Copy, Debug)]
pub(super) enum FrontBound {
    /// The extents hold every sample.
    Extents,
    /// Samples from the payload of this `mdat` on have no known end.
    Terminal(TerminalMdat),
    /// Samples past the first `mdat` wait for their own.
    FirstMdat(ForwardRegularMdat),
    /// No packet may start before `end`, where the previous one ended.
    InOrder { end: u64 },
}

impl Source {
    pub(super) fn is_complete(&self) -> bool {
        matches!(self, Self::Complete)
    }

    pub(super) fn is_front(&self) -> bool {
        matches!(self, Self::Front(_))
    }

    /// Whether the stated media extents hold every sample.
    pub(super) fn extents_hold_all(&self) -> bool {
        !matches!(
            self,
            Self::Front(FrontBound::Terminal(_) | FrontBound::FirstMdat(_))
        )
    }
}

impl<'a> FrontMedia<'a> {
    /// Checks the shape of the tracks and media for this kind of input.
    pub(super) fn bound(
        self,
        tracks: &[DemuxTrack<'a>],
        media: &[Range<u64>],
    ) -> Result<FrontBound> {
        match self {
            Self::Extents { terminal: None, .. } => Ok(FrontBound::Extents),
            Self::Extents {
                terminal: Some(tail),
                ..
            } => {
                if media
                    .last()
                    .is_some_and(|range| range.end > tail.payload_start())
                {
                    return Err(Error::Invalid("front terminal overlaps finite media"));
                }
                Ok(FrontBound::Terminal(tail))
            }
            Self::FirstMdat(first) => {
                first.require_initial_extent(media)?;
                if tracks
                    .iter()
                    .any(|track| !track.fragments.is_empty() || track.edits.is_some())
                {
                    return Err(Error::Unsupported(
                        "forward regular media with edits or fragments",
                    ));
                }
                Ok(FrontBound::FirstMdat(first))
            }
            Self::Edited(_) => match media {
                [extent] if tracks.iter().all(|track| track.fragments.is_empty()) => {
                    Ok(FrontBound::InOrder { end: extent.start })
                }
                _ => Err(Error::Unsupported(
                    "front encoded edits require regular tracks and one media extent",
                )),
            },
        }
    }
}
