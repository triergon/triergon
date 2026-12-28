//! The index and backward seek of FFmpeg's MOV demuxer. [`IndexCursor`] builds a
//! track's index entries as the demuxer exposes them, [`SeekJob`] and [`GlobalSeekJob`]
//! select an entry for one track or all of them, and their plans replay the packets
//! from there. Every entry carries its source sample and packet; the walks keep no
//! per-sample array and read no payload.
use crate::{compat::mov::encoded_edits::EncodedEditPlan, seek::OpusRecoveryLanding};
use triergon_core::{Error, Result, Rounding, TimeBase};

mod entries;
mod global_seek;
mod plain_scan;
mod recovery;
mod track_seek;
pub use entries::{IndexCursor, IndexEntry, IndexLimits};
pub use global_seek::{GlobalSeekJob, GlobalSeekPlan};
pub use recovery::SeekJob;
pub use track_seek::{SeekCursor, SeekPlan};

/// The most bytes a packet may have for the demuxer's index, whose entries hold the
/// size in a signed 30-bit field.
pub(super) const MAXIMUM_INDEX_SIZE: u64 = 0x1fff_ffff;

/// Limits of a seek. Exceeding a configured count is `Error::Policy`.
#[derive(Clone, Copy, Debug)]
pub struct SeekLimits {
    /// Limits of each track's index; `max_entries` also bounds the entries a global
    /// seek reads across tracks.
    pub index: IndexLimits,
    /// Packets a [`SeekCursor`] may produce, those replayed before the landing
    /// included, and packets a range seek may skip before its landings.
    pub max_replayed_occurrences: u64,
}
impl Default for SeekLimits {
    fn default() -> Self {
        Self {
            index: IndexLimits::default(),
            max_replayed_occurrences: 1_000_000,
        }
    }
}
/// Where a seek landed on its track.
#[derive(Clone, Debug)]
pub struct SeekLanding {
    /// The requested timestamp, in ticks of the track's demux time base.
    pub requested_timestamp: i64,
    /// Latest key at or before the adjusted seek time, or the first entry on fallback.
    pub selected: IndexEntry,
    /// How many of the track's index entries the seek read.
    pub scanned_entries: u64,
    /// `true` when no key entry lies at or before the target, so the seek took the
    /// track's first entry.
    pub used_first_fallback: bool,
    /// Decoder preroll when the caller requests source Opus recovery.
    pub opus_recovery: Option<OpusRecoveryLanding>,
}
impl SeekLanding {
    /// The time a seek looks for on another track after this landing, in that track's demux
    /// time base `base`: the landing's decode time, aligned to the track's `edit`. With
    /// `opus`, the plan of a track whose decoder recovery point is sought too, it follows
    /// from the landing's presentation time.
    pub(super) fn secondary_target(
        &self,
        reference_base: TimeBase,
        base: TimeBase,
        edit: Option<&EncodedEditPlan>,
        opus: Option<&EncodedEditPlan>,
    ) -> Result<i64> {
        if let Some(plan) = opus {
            let pts = self.selected.occurrence.demux.pts;
            let pts = pts.ok_or(Error::Invalid("missing video landing PTS"))?;
            return plan.opus_seek_timestamp(pts, reference_base, base);
        }
        let timestamp =
            reference_base.rescale(self.selected.timestamp, base, Rounding::NearestAway)?;
        match edit {
            Some(plan) => plan.align_seek_timestamp(timestamp, base),
            None => Ok(timestamp),
        }
    }
}
