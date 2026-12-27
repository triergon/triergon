//! The entries of one track's index as FFmpeg's MOV demuxer builds them.
use super::{
    MAXIMUM_INDEX_SIZE,
    plain_scan::{PlainScan, PlainTrack},
    track_seek::Plain,
};
use crate::{
    CursorStatus,
    compat::mov::{
        cursor::{
            ClockOrigin, CompleteSource, DemuxTrack, EditPlans, PacketCursor, PacketLimits,
            PacketOccurrence, PacketSource, PlainPrepare, PlainStart, TrackSelection,
        },
        encoded_edits::EncodedEditPlan,
    },
};
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
use triergon_core::{Budget, Error, Result, WorkBudget};

/// Limits of an [`IndexCursor`]. Exceeding a configured count is `Error::Policy`.
#[derive(Clone, Copy, Debug)]
pub struct IndexLimits {
    /// Limits of the packet cursor the index reads.
    pub packets: PacketLimits,
    /// Total entries the cursor may produce.
    pub max_entries: u64,
}
impl Default for IndexLimits {
    fn default() -> Self {
        Self {
            packets: PacketLimits::default(),
            max_entries: 1_000_000,
        }
    }
}
/// One entry of a track's index as FFmpeg's MOV demuxer exposes it, with the packet
/// it was built from.
#[derive(Clone, Debug)]
pub struct IndexEntry {
    /// 0-based position of the entry in the track's index; not the 1-based sample
    /// ordinal.
    pub ordinal: u64,
    /// `track_ID` of the entry's track.
    pub track_id: u32,
    /// Absolute file offset of the packet's bytes.
    pub position: i64,
    /// The packet's decode time as the demuxer's signed field holds it, in ticks of
    /// the track's demux time base.
    pub timestamp: i64,
    /// The flags as the demuxer's two-bit signed field reads them: 1 key, -2
    /// discard, -1 key and discard, 0 neither. These differ from the packet flags
    /// and from the source sample's flags.
    pub flags: i32,
    /// The same two bits unsigned: bit 0 key, bit 1 discard.
    pub raw_flag_bits: u8,
    /// Size of the packet's bytes; below 2^29.
    pub size: u32,
    /// The demuxer's distance in entries from the last key entry; 0 at a key and at
    /// the first entry of a fragment.
    pub min_distance: i32,
    /// The packet the entry was built from.
    pub occurrence: PacketOccurrence,
}
/// The last entry's fragment run, from which a following run can carry the distance.
#[derive(Debug, Clone, Copy)]
struct PreviousRun {
    fragment: usize,
    run: usize,
    flags: u32,
    source_ordinal: u64,
    source_duration: u32,
    source_dts: Option<i128>,
    source_cts_unknown: bool,
    demux_dts: Option<i64>,
    demux_exact_dts: i128,
}
impl PreviousRun {
    fn clocks_continue(self, current: &PacketOccurrence) -> bool {
        match (self.source_dts, current.source.dts_ticks) {
            // A demux API null is not an unknown source time. Use the
            // existing exact demux projection input for this known-source
            // continuity check; retain every signed/raw/null output field.
            (Some(previous), Some(next)) => {
                next > previous && current.demux.dts_field.exact_ticks > self.demux_exact_dts
            }
            (None, None) if self.source_cts_unknown && current.source.cts_ticks.is_none() => {
                let (Some(previous_demux), Some(current_demux)) =
                    (self.demux_dts, current.demux.dts)
                else {
                    return false;
                };
                if current_demux <= previous_demux {
                    return false;
                }
                // For unknown source time, carry the clock only with a matching
                // predecessor ordinal, duration and representable ticks.
                match current.clock_origin {
                    ClockOrigin::PredecessorEnd(witness) => {
                        witness.predecessor_sample == self.source_ordinal
                            && witness.predecessor_duration_ticks == self.source_duration
                            && !witness.predecessor_source_dts_known
                            && witness.predecessor_demux_dts_ticks == i128::from(previous_demux)
                            && witness.derived_dts_ticks == i128::from(current_demux)
                            && witness
                                .predecessor_demux_dts_ticks
                                .checked_add(i128::from(witness.predecessor_duration_ticks))
                                == Some(witness.derived_dts_ticks)
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }
}
/// The fields of a ready [`IndexEntry`] other than its occurrence, which stays in
/// the packet cursor until the entry is taken.
#[derive(Clone, Copy, Debug)]
pub(super) struct EntryFields {
    pub(super) ordinal: u64,
    pub(super) position: i64,
    pub(super) timestamp: i64,
    pub(super) flags: i32,
    pub(super) raw_flag_bits: u8,
    pub(super) size: u32,
    pub(super) min_distance: i32,
}

/// Builds one track's index as FFmpeg's MOV demuxer does, an [`IndexEntry`] per
/// packet in decode order, holding one entry at a time. It reads the track over the
/// complete source, so a fragment-only track without `tfdt` starts at zero.
#[derive(Debug)]
pub struct IndexCursor<'a> {
    pub(super) cursor: PacketCursor<'a>,
    max_entries: u64,
    next: u64,
    distance: u64,
    previous: Option<PreviousRun>,
    ready: Option<EntryFields>,
    failed: Option<Error>,
    allow_initial_nonkey: bool,
    dependency_table: bool,
}
impl<'a> IndexCursor<'a> {
    pub(super) fn from_cursor(
        cursor: PacketCursor<'a>,
        max_entries: u64,
        allow_initial_nonkey: bool,
        dependency_table: bool,
    ) -> Self {
        Self {
            cursor,
            max_entries,
            next: 0,
            distance: 0,
            previous: None,
            ready: None,
            failed: None,
            allow_initial_nonkey,
            dependency_table,
        }
    }

    pub(super) fn starts_before_sync(track: DemuxTrack<'_>) -> bool {
        track.fragments.is_empty()
            && track.edits.is_none()
            && track.table.unused_sync_entries() != 0
    }

    /// The index of `track`, whose samples lie in `media`, read as a complete source;
    /// `edits`, when given, holds the one plan entry for this track. An edited track, and
    /// a regular one whose `stss` lists samples past its end, may start with a non-key
    /// entry.
    pub fn new(
        pool: &Budget,
        track: DemuxTrack<'a>,
        media: &'a [Range<u64>],
        limits: IndexLimits,
        edits: Option<EditPlans<'a>>,
    ) -> Result<Self> {
        let source = PacketSource::Complete(CompleteSource {
            edits,
            tracks: TrackSelection::ALL,
        });
        let cursor = PacketCursor::with_source(pool, &[track], media, limits.packets, source)?;
        let (starts_before_sync, dependency_table) = match edits {
            Some(plans) => (
                plans[0].is_some(),
                plans[0]
                    .as_ref()
                    .is_some_and(EncodedEditPlan::has_dependency_view),
            ),
            // A regular table with an explicitly bounded sync prefix may start
            // before any usable sync marker. The first index distance is zero;
            // this does not grant a seek point.
            None => (Self::starts_before_sync(track), false),
        };
        Ok(Self::from_cursor(
            cursor,
            limits.max_entries,
            starts_before_sync,
            dependency_table,
        ))
    }

    /// Replay one track from a completed packet cursor using its checked sample
    /// extents and initial clock facts. The index has its own entry limit.
    /// `Error::Invalid` unless the cursor has ended cleanly over a complete,
    /// seekable source and holds the track without an encoded edit.
    pub fn replay_track(
        checked: &PacketCursor<'a>,
        track_id: u32,
        max_entries: u64,
    ) -> Result<Self> {
        let (cursor, track) = checked.fork_index_track(track_id)?;
        Ok(Self::from_cursor(
            cursor,
            max_entries,
            Self::starts_before_sync(track),
            false,
        ))
    }
    pub(crate) fn allow_recovery_initial_nonkey(&mut self) {
        self.allow_initial_nonkey = true;
    }
    /// Advances to the next entry; failures are sticky. `Error::Unsupported` for an
    /// entry the demuxer's index would hold in a form not reproduced here: packet
    /// flags other than key, discard and disposable, a size of 2^29 bytes or more,
    /// or a non-key entry whose distance would carry over from another run.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<CursorStatus> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let result = self.poll_inner(work, cancel);
        if let Err(error) = result {
            self.failed = Some(error);
            self.ready = None;
        }
        result
    }
    fn poll_inner(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<CursorStatus> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if self.ready.is_some() {
            return Ok(CursorStatus::Ready);
        }
        match self.cursor.poll(work, cancel)? {
            CursorStatus::Yield => Ok(CursorStatus::Yield),
            CursorStatus::End => Ok(CursorStatus::End),
            CursorStatus::Ready => {
                if !work.try_charge(1) {
                    return Ok(CursorStatus::Yield);
                }
                let next = self.next.checked_add(1).ok_or(Error::Overflow)?;
                crate::require_count(next, self.max_entries, "MOV index entry count")?;
                let ready = self.cursor.indexed_occurrence()?;
                let occurrence = ready.packet;
                let source_run = ready.source_run;
                // The index records key and discard. The disposable flag stays
                // with the packet occurrence.
                let admitted = 5 | if self.dependency_table { 16 } else { 0 };
                if occurrence.demux.flags & !admitted != 0 {
                    return Err(Error::Unsupported("index packet flags"));
                }
                let size = occurrence
                    .source
                    .range
                    .end
                    .checked_sub(occurrence.source.range.start)
                    .ok_or(Error::Overflow)?;
                if size > MAXIMUM_INDEX_SIZE {
                    return Err(Error::Unsupported("index signed size"));
                }
                let key = occurrence.demux.flags & 1 != 0;
                let transition = self.previous.zip(source_run);
                // Reset the distance at the first sample of a following `traf`
                // when the fragment order and source ordinals are continuous.
                let starts_fragment = transition.is_some_and(|(previous, (fragment, run, _))| {
                    fragment > previous.fragment
                        && run == 0
                        && previous.source_ordinal.checked_add(1) == Some(occurrence.source.ordinal)
                });
                // Consecutive runs in one fragment may carry the previous
                // distance when their clocks and sample fields agree.
                let continued_run = transition.is_some_and(|(previous, (fragment, run, flags))| {
                    previous.fragment == fragment
                        && previous.run.checked_add(1) == Some(run)
                        // CTS presence changes no sample-flag or decode
                        // distance state. Preserve both raw layouts while
                        // requiring every other optional-field bit to match.
                        && (previous.flags ^ flags) & !0x800 == 0
                        && flags & 0x400 != 0
                        && occurrence.demux.flags & 4 == 0
                        && previous.clocks_continue(occurrence)
                });
                let changes_run = source_run.is_some_and(|(fragment, run, _)| {
                    self.previous
                        .is_none_or(|previous| (previous.fragment, previous.run) != (fragment, run))
                });
                let first_fragment_sample =
                    self.next == 0 && source_run.is_some() && occurrence.source.ordinal == 1;
                let starts_at_zero = key
                    || starts_fragment
                    || first_fragment_sample
                    || (self.next == 0 && self.allow_initial_nonkey);
                if !starts_at_zero && (self.next == 0 || (changes_run && !continued_run)) {
                    return Err(Error::Unsupported("index no-key append distance carry"));
                }
                // Carry the last distance at an admitted run boundary and
                // increment it within the run.
                let distance = if starts_at_zero {
                    0
                } else if changes_run {
                    self.distance
                } else {
                    self.distance.checked_add(1).ok_or(Error::Overflow)?
                };
                let (raw_flag_bits, flags) = match (occurrence.demux.flags & 4 != 0, key) {
                    (false, false) => (0, 0),
                    (false, true) => (1, 1),
                    (true, false) => (2, -2),
                    (true, true) => (3, -1),
                };
                let previous = source_run.map(|(fragment, run, flags)| PreviousRun {
                    fragment,
                    run,
                    flags,
                    source_ordinal: occurrence.source.ordinal,
                    source_duration: occurrence.source.duration_ticks,
                    source_dts: occurrence.source.dts_ticks,
                    source_cts_unknown: occurrence.source.cts_ticks.is_none(),
                    demux_dts: occurrence.demux.dts,
                    demux_exact_dts: occurrence.demux.dts_field.exact_ticks,
                });
                let entry = EntryFields {
                    ordinal: self.next,
                    position: i64::try_from(occurrence.source.range.start)
                        .map_err(|_| Error::Unsupported("index signed position"))?,
                    timestamp: occurrence.demux.dts_field.signed_ticks(),
                    flags,
                    raw_flag_bits,
                    size: u32::try_from(size).map_err(|_| Error::Overflow)?,
                    min_distance: i32::try_from(distance)
                        .map_err(|_| Error::Unsupported("index signed distance"))?,
                };
                self.next = next;
                self.distance = distance;
                self.previous = previous;
                self.ready = Some(entry);
                Ok(CursorStatus::Ready)
            }
        }
    }
    /// Takes the ready entry; `Error::Invalid` when none is ready.
    pub fn take_entry(&mut self) -> Result<IndexEntry> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let fields = self
            .ready
            .take()
            .ok_or(Error::Invalid("no ready index entry"))?;
        let occurrence = self.cursor.take_occurrence()?;
        Ok(IndexEntry {
            ordinal: fields.ordinal,
            track_id: occurrence.track_id,
            position: fields.position,
            timestamp: fields.timestamp,
            flags: fields.flags,
            raw_flag_bits: fields.raw_flag_bits,
            size: fields.size,
            min_distance: fields.min_distance,
            occurrence,
        })
    }

    pub(super) fn ready_entry(&self) -> Result<(EntryFields, &PacketOccurrence)> {
        // Returning the fields from poll instead costs 1.38% on a regular seek.
        let fields = self.ready.ok_or(Error::Invalid("no ready index entry"))?;
        let occurrence = self
            .cursor
            .occurrence()
            .ok_or(Error::Invalid("no ready packet"))?;
        Ok((fields, occurrence))
    }

    /// Drop the ready entry without moving its occurrence.
    pub(super) fn skip_entry(&mut self) {
        self.ready = None;
        self.cursor.discard_occurrence();
    }

    /// Prepares the index and, before its first entry, finds whether a seek to
    /// `query` can read its entries from the track's tables: still `Untried`
    /// when the work is spent.
    pub(super) fn prepare_plain(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        query: i128,
        allow_initial_prefix: bool,
    ) -> Result<Plain<'a>> {
        if self.next != 0 || self.ready.is_some() || self.dependency_table {
            return Ok(Plain::Off);
        }
        let PlainPrepare::Ready(source) = self.cursor.prepare_plain(work, cancel)? else {
            return Ok(Plain::Untried);
        };
        Ok(source.map_or(Plain::Off, |source| {
            Plain::Scanning(PlainScan::new(PlainTrack {
                source,
                allow_initial_nonkey: self.allow_initial_nonkey,
                allow_initial_prefix,
                max_entries: self.max_entries,
                // As the first entry does, take a fragment edit's media start and
                // the composition shift from the query.
                target: query
                    - i128::from(self.cursor.index_edit_offset())
                    - i128::from(self.cursor.index_composition_shift()),
            }))
        }))
    }

    /// Continue a prepared plain index from `start`, whose sample is entry
    /// `ordinal`. `false` when the work is spent.
    pub(super) fn start_plain_at(
        &mut self,
        start: PlainStart<'a>,
        ordinal: u64,
        work: &mut WorkBudget,
    ) -> Result<bool> {
        self.next = ordinal;
        self.cursor.start_plain_at(start, work)
    }
}
