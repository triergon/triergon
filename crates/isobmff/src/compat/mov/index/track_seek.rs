//! The entry a backward seek selects in one track's index, and the replay from there.
use super::{
    IndexCursor, IndexEntry, SeekLanding, SeekLimits,
    plain_scan::{PlainChoice, PlainScan, PlainStep},
    recovery::RecoveryReplay,
};
use crate::{
    BuildStatus, CursorStatus,
    compat::mov::cursor::{
        CompleteSource, DemuxTrack, EditPlans, PacketCursor, PacketOccurrence, PacketSource,
        TrackResume, TrackSelection,
    },
};
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
use triergon_core::{Budget, Error, Result, WorkBudget};

/// The track a seek works over and its limits.
#[derive(Debug, Clone)]
pub(super) struct Context<'a> {
    pub(super) pool: Budget,
    pub(super) track: DemuxTrack<'a>,
    pub(super) media: &'a [Range<u64>],
    pub(super) limits: SeekLimits,
    pub(super) encoded_edits: Option<EditPlans<'a>>,
}
/// Selects the entry of one track's checked index that a backward seek lands on.
#[derive(Debug)]
pub(super) struct IndexSeek<'a> {
    pub(super) context: Context<'a>,
    pub(super) index: IndexCursor<'a>,
    pub(super) timestamp: i64,
    index_timestamp: i128,
    first: Option<IndexEntry>,
    best: Option<IndexEntry>,
    /// The track's packet state at `first` and `best`, kept when a global seek
    /// starts its packets there.
    first_resume: Option<TrackResume<'a>>,
    best_resume: Option<TrackResume<'a>>,
    pub(super) keep_resume: bool,
    plain: Plain<'a>,
    scanned: u64,
    pub(super) allow_initial_prefix: bool,
    ready: bool,
    failed: Option<Error>,
}

/// Where a seek stands with reading a track's entries from its tables.
// One per seek job.
#[expect(
    clippy::large_enum_variant,
    reason = "Keep the sample scan inline without allocating per seek"
)]
#[derive(Debug)]
pub(super) enum Plain<'a> {
    /// The index has not been prepared yet.
    Untried,
    Scanning(PlainScan<'a>),
    /// The scan chose this entry; the index moves to it.
    Starting(PlainChoice<'a>),
    /// The index produces the chosen entry next.
    Selecting(PlainChoice<'a>),
    /// The seek reads every entry.
    Off,
}
/// A finished one-track seek: its landing and what is needed to replay the track
/// to it.
#[derive(Debug)]
pub struct SeekPlan<'a> {
    pub(super) context: Context<'a>,
    pub(super) landing: SeekLanding,
    pub(super) recovery: Option<RecoveryReplay<'a>>,
}
/// Yields a track's packets from a seek's landing without reading payloads.
/// It replays earlier table entries where needed to carry their clock state.
#[derive(Debug)]
pub struct SeekCursor<'a> {
    source: SeekReplay<'a>,
    selected: IndexEntry,
    next: u64,
    maximum: u64,
    reached: bool,
    ended: bool,
    ready: Option<PacketOccurrence>,
    failed: Option<Error>,
}

#[expect(clippy::large_enum_variant, reason = "Keep the packet cursor inline")]
#[derive(Debug)]
enum SeekReplay<'a> {
    Validated(PacketCursor<'a>),
    Recovery(RecoveryReplay<'a>),
}

impl<'a> IndexSeek<'a> {
    pub(super) fn build(context: Context<'a>, timestamp: i64) -> Result<Self> {
        if timestamp == i64::MIN {
            return Err(Error::Unsupported("seek timestamp is the null value"));
        }
        let index = IndexCursor::new(
            &context.pool,
            context.track,
            context.media,
            context.limits.index,
            context.encoded_edits,
        )?;
        Ok(Self {
            context,
            index,
            timestamp,
            index_timestamp: i128::from(timestamp),
            first: None,
            best: None,
            first_resume: None,
            best_resume: None,
            keep_resume: false,
            plain: Plain::Untried,
            scanned: 0,
            allow_initial_prefix: false,
            ready: false,
            failed: None,
        })
    }
    /// Advances the seek; failures are sticky. `Error::Unsupported` where the
    /// demuxer's choice is not reproduced: no key entry to land on.
    pub(super) fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStatus> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let result = self.poll_inner(work, cancel);
        if let Err(error) = result {
            self.failed = Some(error);
        }
        result
    }
    fn poll_inner(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStatus> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if self.ready {
                return Ok(BuildStatus::Ready);
            }
            if !matches!(self.plain, Plain::Off) && self.poll_plain(work, cancel)? {
                return Ok(BuildStatus::Yield);
            }
            if self.ready {
                return Ok(BuildStatus::Ready);
            }
            match self.index.poll(work, cancel)? {
                CursorStatus::Yield => return Ok(BuildStatus::Yield),
                CursorStatus::Ready => {
                    if !work.try_charge(1) {
                        return Ok(BuildStatus::Yield);
                    }
                    let (fields, occurrence) = self.index.ready_entry()?;
                    // The index field as the demuxer compares it: signed, its null
                    // value and the times that wrap from 2^63 on included.
                    let (timestamp, key) = (fields.timestamp, fields.flags & 1 != 0);
                    // A secondary track can replay its non-sync prefix. The
                    // primary needs a preceding key.
                    let nonkey_first = self.scanned == 0
                        && !key
                        && (occurrence.source.fragment_flags.is_some()
                            || self.context.encoded_edits.is_some());
                    if self.scanned == 0 {
                        // Convert the query to the packet index clock before
                        // searching. Packet and presentation clocks can differ: the
                        // demuxer lowers the query by an edit's offset and by its
                        // composition shift.
                        let cursor = &self.index.cursor;
                        self.index_timestamp -= i128::from(cursor.index_edit_offset())
                            + i128::from(cursor.index_composition_shift());
                    }
                    self.scanned = self.scanned.checked_add(1).ok_or(Error::Overflow)?;
                    let first = nonkey_first || (key && self.first.is_none());
                    let best = key && i128::from(timestamp) <= self.index_timestamp;
                    if !first && !best {
                        // Only selectable entries leave the index cursor.
                        self.index.skip_entry();
                        continue;
                    }
                    if self.keep_resume {
                        let cursor = &self.index.cursor;
                        if first {
                            cursor.store_track_resume(fields.ordinal, &mut self.first_resume)?;
                        }
                        if best {
                            cursor.store_track_resume(fields.ordinal, &mut self.best_resume)?;
                        }
                    }
                    let entry = self.index.take_entry()?;
                    match (first, best) {
                        (true, true) => {
                            self.first = Some(entry.clone());
                            self.best = Some(entry);
                        }
                        (true, false) => self.first = Some(entry),
                        _ => self.best = Some(entry),
                    }
                }
                CursorStatus::End => {
                    if !work.try_charge(1) {
                        return Ok(BuildStatus::Yield);
                    }
                    // Repeated edits can put earlier times after later ones. The
                    // compatibility landing uses the last qualifying key in index order.
                    if self.best.is_none()
                        && self
                            .first
                            .as_ref()
                            .is_none_or(|entry| entry.flags & 1 == 0 && !self.allow_initial_prefix)
                    {
                        return Err(Error::Unsupported("seek fallback is not a key packet"));
                    }
                    self.ready = true;
                    return Ok(BuildStatus::Ready);
                }
            }
        }
    }
    /// Seeks a plain regular track from its table where it can. `true` when the
    /// work is spent; otherwise the seek is ready or reads every entry.
    fn poll_plain(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<bool> {
        loop {
            match &mut self.plain {
                Plain::Off => return Ok(false),
                Plain::Untried => {
                    self.plain = self.index.prepare_plain(
                        work,
                        cancel,
                        self.index_timestamp,
                        self.allow_initial_prefix,
                    )?;
                    if matches!(self.plain, Plain::Untried) {
                        return Ok(true);
                    }
                }
                Plain::Scanning(scan) => match scan.poll(work) {
                    PlainStep::Yield => return Ok(true),
                    PlainStep::GiveUp => self.plain = Plain::Off,
                    PlainStep::Done(choice) => self.plain = Plain::Starting(choice),
                },
                Plain::Starting(choice) => {
                    let choice = *choice;
                    if !self
                        .index
                        .start_plain_at(choice.start, choice.ordinal, work)?
                    {
                        return Ok(true);
                    }
                    self.plain = Plain::Selecting(choice);
                }
                Plain::Selecting(choice) => {
                    let choice = *choice;
                    match self.index.poll(work, cancel)? {
                        CursorStatus::Yield => return Ok(true),
                        CursorStatus::End => {
                            return Err(Error::Invalid("plain seek selection vanished"));
                        }
                        CursorStatus::Ready => {}
                    }
                    let resume = if choice.first_fallback {
                        &mut self.first_resume
                    } else {
                        &mut self.best_resume
                    };
                    if self.keep_resume {
                        self.index
                            .cursor
                            .store_track_resume(choice.ordinal, resume)?;
                    } else {
                        *resume = None;
                    }
                    let entry = self.index.take_entry()?;
                    if entry.ordinal != choice.ordinal
                        || (entry.flags & 1 == 0 && !choice.first_fallback)
                    {
                        return Err(Error::Invalid("plain seek selection disagreement"));
                    }
                    if choice.first_fallback {
                        self.first = Some(entry);
                    } else {
                        self.best = Some(entry);
                    }
                    self.scanned = choice.scanned;
                    self.plain = Plain::Off;
                    self.ready = true;
                    return Ok(false);
                }
            }
        }
    }
    /// The landing of a ready seek and the track's packet state there, when
    /// it was kept. Takes them out of the job, which is spent afterwards.
    pub(super) fn take_landing(&mut self) -> Result<(SeekLanding, Option<TrackResume<'a>>)> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        if !self.ready {
            return Err(Error::Invalid("seek plan not ready"));
        }
        let used_first_fallback = self.best.is_none();
        let selected = self
            .best
            .take()
            .or_else(|| self.first.take())
            .ok_or(Error::Invalid("missing seek selection"))?;
        let resume = if used_first_fallback {
            self.first_resume.take()
        } else {
            self.best_resume.take()
        };
        let landing = SeekLanding {
            requested_timestamp: self.timestamp,
            selected,
            scanned_entries: self.scanned,
            used_first_fallback,
            opus_recovery: None,
        };
        Ok((landing, resume))
    }
}
impl<'a> SeekPlan<'a> {
    /// Selected index entry and the target in demux ticks, with the fallback decision.
    pub fn landing(&self) -> &SeekLanding {
        &self.landing
    }
    /// A cursor that replays the track from its start and yields its packets from
    /// the landing on.
    pub fn cursor(&self) -> Result<SeekCursor<'a>> {
        let c = &self.context;
        let (source, next) = if let Some(replay) = self.recovery {
            (SeekReplay::Recovery(replay), self.landing.selected.ordinal)
        } else {
            let source = PacketSource::Complete(CompleteSource {
                edits: c.encoded_edits,
                tracks: TrackSelection::ALL,
            });
            let cursor = PacketCursor::with_source(
                &c.pool,
                &[c.track],
                c.media,
                c.limits.index.packets,
                source,
            )?;
            (SeekReplay::Validated(cursor), 0)
        };
        Ok(SeekCursor {
            source,
            selected: self.landing.selected.clone(),
            next,
            maximum: c.limits.max_replayed_occurrences,
            reached: false,
            ended: false,
            ready: None,
            failed: None,
        })
    }
}
impl SeekCursor<'_> {
    /// Advances to the next packet; failures are sticky. `Error::Invalid` when the
    /// replay does not reach a packet equal to the selected entry's.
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
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if self.ready.is_some() {
                return Ok(CursorStatus::Ready);
            }
            if self.ended {
                return Ok(CursorStatus::End);
            }
            let cursor = match &mut self.source {
                SeekReplay::Recovery(replay) => {
                    let status = replay.poll(work, self.next, self.maximum, &mut self.ready)?;
                    if status == CursorStatus::Ready {
                        self.next += 1;
                    }
                    return Ok(status);
                }
                SeekReplay::Validated(cursor) => cursor,
            };
            match cursor.poll(work, cancel)? {
                CursorStatus::Yield => return Ok(CursorStatus::Yield),
                CursorStatus::End => {
                    if !self.reached {
                        return Err(Error::Invalid("seek selection vanished during replay"));
                    }
                    self.ended = true;
                    return Ok(CursorStatus::End);
                }
                CursorStatus::Ready => {
                    if !work.try_charge(1) {
                        return Ok(CursorStatus::Yield);
                    }
                    let next = self.next.checked_add(1).ok_or(Error::Overflow)?;
                    crate::require_count(next, self.maximum, "MOV seek replay occurrence count")?;
                    let row = cursor.take_occurrence()?;
                    let ordinal = self.next;
                    self.next = next;
                    if ordinal < self.selected.ordinal {
                        continue;
                    }
                    if !self.reached {
                        let selected = &self.selected.occurrence;
                        if ordinal != self.selected.ordinal
                            || row.track_id != selected.track_id
                            || row.source.ordinal != selected.source.ordinal
                            || row.source.description_index != selected.source.description_index
                            || row.source.range != selected.source.range
                            || row.demux != selected.demux
                            || row.clock_origin != selected.clock_origin
                        {
                            return Err(Error::Invalid("seek replay selects another entry"));
                        }
                        self.reached = true;
                    }
                    self.ready = Some(row);
                    return Ok(CursorStatus::Ready);
                }
            }
        }
    }
    /// Takes the ready packet; `Error::Invalid` when none is ready.
    pub fn take_occurrence(&mut self) -> Result<PacketOccurrence> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        self.ready
            .take()
            .ok_or(Error::Invalid("no ready seek occurrence"))
    }
}
