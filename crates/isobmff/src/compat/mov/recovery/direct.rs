//! Direct recovery: a sample table whose first chunk row has description index zero, or
//! whose first chunk starts past the physical end of the file, read as FFmpeg's MOV demuxer
//! reads it. The zero is accepted only in the first row of a table with one sample
//! description, followed by a row that starts at chunk 2 with index 1. The source tables
//! stay as stated; where FFmpeg lays chunks out differently, each packet reports its own
//! byte range beside the declared sample.
use super::{
    walk::{ChunkWalk, KeyDistance, Latched, native_index_entry, require_one_track},
    *,
};
use crate::{
    CursorStatus,
    compat::mov::{
        cursor::PacketLimits,
        field_recovery::RecoveryTrackHeader,
        index::IndexLimits,
        view::{PacketProjector, PacketView},
    },
};
use std::{ops::Range, sync::atomic::AtomicBool};

/// How far past the position its input has reached FFmpeg reads forward instead of
/// seeking. Observed on the pinned release with reads of one byte to the whole file; it
/// is not an ISO rule.
const OBSERVED_FORWARD_READ_CAPACITY: u64 = 32768;
/// What the caller knows about the source for direct recovery.
#[derive(Clone, Copy, Debug)]
pub struct DirectContext {
    /// Length of the source file in bytes.
    pub physical_length: u64,
    /// How far FFmpeg's input has been read when it asks for the first packet: the start
    /// of the media data when each of its reads returns one byte, the end of the file when
    /// one read returns the whole file, and a position between the two otherwise. It
    /// decides how FFmpeg reaches a packet that starts past the end of the file.
    pub read_position: u64,
}
/// How a direct-recovery packet relates to the declared sample it is paired with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectAssociation {
    /// The packet reads the declared sample's own byte range. Its clock or extent may still
    /// be invalid; the occurrence's `range_error` reports the extent.
    DeclarationCoordinate,
    /// The packet shares only its ordinal, and so its size and clock rows, with the declared
    /// sample; its byte range comes from FFmpeg's chunk layout and is not that sample's.
    RawSizeAndClockOrdinalOnly,
}
/// Whether a direct-recovery packet's bytes can be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectRead {
    /// The packet is empty or starts before the physical end of the file.
    Available,
    /// The packet starts at or past the physical end, no more than 32,768 bytes past
    /// [`DirectContext::read_position`]: FFmpeg reads forward to the end of the file and
    /// reports end of file.
    ObservedForwardEof,
    /// The packet starts further on: FFmpeg seeks to it, the seek past the end of the file
    /// fails, and it reports invalid data.
    ObservedSeekFailure,
}
/// One packet of a [`DirectPacketCursor`]: the declared sample and the packet FFmpeg
/// reports in its place.
#[derive(Clone, Debug)]
pub struct DirectOccurrence {
    /// The sample as the table declares it; its access is unknown when the sync table was
    /// rejected.
    pub declaration: Sample,
    /// The packet FFmpeg reports.
    pub demux: PacketView,
    pub(crate) source_timescale: u32,
    /// How `demux` relates to `declaration`.
    pub association: DirectAssociation,
    pub(crate) raw_chunk_description: u32,
    /// Why the packet's byte range leaves the media extent, if it does.
    pub range_error: Option<Error>,
    /// Whether the packet's bytes can be read.
    pub read: DirectRead,
}
impl RunRecoveryBuilder {
    /// Starts direct recovery of `raw`: run recovery that also accepts a zero
    /// `sample_description_index` in the first `stsc` row, when the table has one sample
    /// description and the second row starts at chunk 2 with index 1. The table then
    /// reports an [`InitialDescriptionDiagnostic`]. Fails as [`new`](Self::new) does.
    pub fn new_direct(raw: BoxView, budget: Budget, limits: Limits) -> Result<Self> {
        let mut b = Self::new(raw, budget, limits)?;
        b.inner
            .set_acceptance(Acceptance::RunsAndInitialDescription);
        Ok(b)
    }
}
impl RunRecoveryTable {
    /// The zero description index direct recovery accepted in the first `stsc` row, if any.
    pub fn initial_description_diagnostic(&self) -> Option<InitialDescriptionDiagnostic> {
        self.initial_description
    }
    /// Whether the first chunk starts at or past `physical_length`.
    pub(super) fn starts_past(&self, physical_length: u64) -> Result<bool> {
        Ok(self.storage.sample_count() != 0
            && self.storage.chunk_offsets().get(0)? >= physical_length)
    }
    /// Walks the packets FFmpeg reports for this track. A table without an initial
    /// description diagnostic whose first chunk starts before `context`'s physical end reads
    /// as [`packet_cursor`](Self::packet_cursor) does, every packet available. Otherwise the
    /// cursor follows FFmpeg's chunk layout and needs one media extent reaching the physical
    /// end, one sample description and at most two `ctts` rows (`Error::Unsupported`
    /// otherwise), and `limits` that admit a track, an extent and every sample
    /// (`Error::Policy`), and a read position within the file (`Error::Invalid`). Fails with
    /// `Error::ForeignPool` when the table is not charged to `pool`.
    pub fn direct_packet_cursor<'a>(
        &'a self,
        pool: &Budget,
        header: &RecoveryTrackHeader,
        media: &'a [Range<u64>],
        limits: PacketLimits,
        context: DirectContext,
    ) -> Result<DirectPacketCursor<'a>> {
        if !self.raw().bytes().belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        if self.initial_description.is_none() && !self.starts_past(context.physical_length)? {
            return Ok(self.packet_cursor(pool, header, media, limits)?.into());
        }
        if media.len() != 1
            || media[0].start > media[0].end
            || media[0].end < context.physical_length
            || self.descriptions().len() != 1
        {
            return Err(Error::Unsupported(
                "direct recovery requires one terminal media extent/catalogue entry",
            ));
        }
        if context.read_position > context.physical_length {
            return Err(Error::Invalid(
                "direct recovery read position past the end of the file",
            ));
        }
        require_one_track(self.storage.sample_count(), limits)?;
        if self.storage.composition_runs().is_some_and(|t| t.count > 2) {
            return Err(Error::Unsupported(
                "direct recovery composition shift with more than two rows",
            ));
        }
        let base = header.demux_projection_base()?;
        Ok(DirectPacketCursor {
            engine: PacketEngine::Direct(DirectCursor {
                table: self,
                source: self.storage.cursor(),
                walk: ChunkWalk::default(),
                view: PacketProjector::new(base, self.storage.sync_entry_count()),
                source_timescale: header.source().timescale,
                media: &media[0],
                context,
                limits,
            }),
            latch: Latched::default(),
        })
    }
    /// Builds FFmpeg's index of this track, one entry per packet, choosing the layout as
    /// [`direct_packet_cursor`](Self::direct_packet_cursor) does.
    pub fn direct_index_cursor<'a>(
        &'a self,
        pool: &Budget,
        header: &RecoveryTrackHeader,
        media: &'a [Range<u64>],
        limits: IndexLimits,
        context: DirectContext,
    ) -> Result<DirectIndexCursor<'a>> {
        if self.initial_description.is_none() && !self.starts_past(context.physical_length)? {
            return Ok(self.index_cursor(pool, header, media, limits)?.into());
        }
        Ok(DirectIndexCursor {
            engine: IndexEngine::Direct(self.direct_packet_cursor(
                pool,
                header,
                media,
                limits.packets,
                context,
            )?),
            next: 0,
            distance: KeyDistance::default(),
            limit: limits.max_entries,
            latch: Latched::default(),
        })
    }
}
#[derive(Debug)]
struct DirectCursor<'a> {
    table: &'a RunRecoveryTable,
    source: SampleCursor<'a>,
    walk: ChunkWalk,
    view: PacketProjector,
    source_timescale: u32,
    media: &'a Range<u64>,
    context: DirectContext,
    limits: PacketLimits,
}
impl DirectCursor<'_> {
    fn poll(&mut self, work: &mut WorkBudget) -> Result<Next<DirectOccurrence>> {
        let table = &self.table.storage;
        let walk = &mut self.walk;
        if walk.ended(table) {
            return Ok(Next::End);
        }
        let declaration = match self.source.poll(work)? {
            Next::Yield => return Ok(Next::Yield),
            Next::End => return Ok(Next::End),
            Next::Item(s) => s,
        };
        if walk.left == 0 {
            walk.enter_chunk(table)?;
            walk.left = match self.table.initial_description {
                Some(initial) if walk.row == 0 => initial.observed_first_chunk_samples,
                _ => table.chunk_runs().word(walk.row, 4)?,
            };
        }
        crate::require_count(
            walk.ordinal.checked_add(1).ok_or(Error::Overflow)?,
            self.limits.max_occurrences,
            "packet occurrence count",
        )?;
        let projected = walk.place(table, &declaration)?;
        let demux = self.view.project_regular(&projected, 0)?;
        let range_error = projected.require_within(self.media.clone()).err();
        let read = if !projected.range.is_empty()
            && projected.range.start >= self.context.physical_length
        {
            let ceiling = self
                .context
                .read_position
                .checked_add(OBSERVED_FORWARD_READ_CAPACITY)
                .ok_or(Error::Overflow)?;
            if projected.range.start <= ceiling {
                DirectRead::ObservedForwardEof
            } else {
                DirectRead::ObservedSeekFailure
            }
        } else {
            DirectRead::Available
        };
        let association = if self.table.initial_description.is_some() {
            DirectAssociation::RawSizeAndClockOrdinalOnly
        } else {
            DirectAssociation::DeclarationCoordinate
        };
        let row = DirectOccurrence {
            declaration: recovery_access(declaration, self.table.sync_diagnostic.is_some()),
            demux,
            source_timescale: self.source_timescale,
            association,
            raw_chunk_description: projected.description_index,
            range_error,
            read,
        };
        walk.advance(&projected, "direct recovery zero projected chunk count")?;
        Ok(Next::Item(row))
    }
}
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "Keep either packet cursor inline without allocating for recovery"
)]
enum PacketEngine<'a> {
    Runs(RecoveryPacketCursor<'a>),
    Direct(DirectCursor<'a>),
}
impl PacketEngine<'_> {
    fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Next<DirectOccurrence>> {
        let cursor = match self {
            Self::Direct(cursor) => return cursor.poll(work),
            Self::Runs(cursor) => cursor,
        };
        match cursor.poll(work, cancel)? {
            CursorStatus::Yield => return Ok(Next::Yield),
            CursorStatus::End => return Ok(Next::End),
            CursorStatus::Ready => {}
        }
        let packet = cursor.take_occurrence()?;
        Ok(Next::Item(DirectOccurrence {
            raw_chunk_description: packet.demux.source_description,
            declaration: packet.source,
            demux: packet.demux,
            source_timescale: packet.source_timescale,
            association: DirectAssociation::DeclarationCoordinate,
            range_error: None,
            read: DirectRead::Available,
        }))
    }
}

/// FFmpeg's packets for a [`RunRecoveryTable`] under direct recovery, from
/// [`RunRecoveryTable::direct_packet_cursor`].
#[derive(Debug)]
pub struct DirectPacketCursor<'a> {
    engine: PacketEngine<'a>,
    latch: Latched<DirectOccurrence>,
}
impl<'a> From<RecoveryPacketCursor<'a>> for DirectPacketCursor<'a> {
    fn from(inner: RecoveryPacketCursor<'a>) -> Self {
        Self {
            engine: PacketEngine::Runs(inner),
            latch: Latched::default(),
        }
    }
}
impl DirectPacketCursor<'_> {
    /// Advances to the next packet; take it with [`take_occurrence`](Self::take_occurrence).
    /// A failure, cancellation included, is sticky.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<CursorStatus> {
        self.latch.poll(cancel, || self.engine.poll(work, cancel))
    }
    /// Takes the ready packet; fails with the sticky failure, or with `Error::Invalid` when
    /// no packet is ready.
    pub fn take_occurrence(&mut self) -> Result<DirectOccurrence> {
        self.latch.take("no ready direct recovery observation")
    }
}
/// One entry of FFmpeg's index under direct recovery, with the declared sample it stands
/// for.
#[derive(Clone, Debug)]
pub struct DirectIndexEntry {
    /// The index entry FFmpeg reports.
    pub entry: DescriptionIndexEntry,
    /// The sample as the table declares it.
    pub declaration: Sample,
    /// How the entry's packet relates to `declaration`.
    pub association: DirectAssociation,
    /// Why the packet's byte range leaves the media extent, if it does.
    pub range_error: Option<Error>,
}
// One engine is chosen per index; keep it inline rather than allocate it.
#[derive(Debug)]
enum IndexEngine<'a> {
    Runs(RecoveryIndexCursor<'a>),
    Direct(DirectPacketCursor<'a>),
}
/// FFmpeg's index of a [`RunRecoveryTable`] under direct recovery, from
/// [`RunRecoveryTable::direct_index_cursor`].
#[derive(Debug)]
pub struct DirectIndexCursor<'a> {
    engine: IndexEngine<'a>,
    next: u64,
    distance: KeyDistance,
    limit: u64,
    latch: Latched<DirectIndexEntry>,
}
impl<'a> From<RecoveryIndexCursor<'a>> for DirectIndexCursor<'a> {
    fn from(c: RecoveryIndexCursor<'a>) -> Self {
        Self {
            engine: IndexEngine::Runs(c),
            next: 0,
            distance: KeyDistance::default(),
            limit: u64::MAX,
            latch: Latched::default(),
        }
    }
}
impl DirectIndexCursor<'_> {
    /// Advances to the next entry; take it with [`take_entry`](Self::take_entry). A failure,
    /// cancellation included, is sticky.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<CursorStatus> {
        self.latch.poll(cancel, || {
            let cursor = match &mut self.engine {
                IndexEngine::Runs(cursor) => return Self::next_run(cursor, work, cancel),
                IndexEngine::Direct(cursor) => cursor,
            };
            match cursor.poll(work, cancel)? {
                CursorStatus::Yield => return Ok(Next::Yield),
                CursorStatus::End => return Ok(Next::End),
                CursorStatus::Ready => {}
            }
            if !work.try_charge(1) {
                return Ok(Next::Yield);
            }
            let next = self.next.checked_add(1).ok_or(Error::Overflow)?;
            crate::require_count(next, self.limit, "MOV index entry count")?;
            let packet = cursor.take_occurrence()?;
            let entry = native_index_entry(
                &packet.demux,
                self.next,
                self.distance.advance(packet.demux.flags & 1 != 0)?,
                "direct recovery index flags",
                "index signed position",
            )?;
            self.next = next;
            Ok(Next::Item(DirectIndexEntry {
                entry,
                declaration: packet.declaration,
                association: packet.association,
                range_error: packet.range_error,
            }))
        })
    }
    fn next_run(
        cursor: &mut RecoveryIndexCursor<'_>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Next<DirectIndexEntry>> {
        match cursor.poll(work, cancel)? {
            CursorStatus::Yield => return Ok(Next::Yield),
            CursorStatus::End => return Ok(Next::End),
            CursorStatus::Ready => {}
        }
        let entry = cursor.take_entry()?;
        Ok(Next::Item(DirectIndexEntry {
            entry: DescriptionIndexEntry {
                ordinal: entry.ordinal,
                position: entry.position,
                timestamp: entry.timestamp,
                flags: entry.flags,
                size: entry.size,
                min_distance: entry.min_distance,
            },
            declaration: entry.source,
            association: DirectAssociation::DeclarationCoordinate,
            range_error: None,
        }))
    }
    /// Takes the ready entry; fails with the sticky failure, or with `Error::Invalid` when no
    /// entry is ready.
    pub fn take_entry(&mut self) -> Result<DirectIndexEntry> {
        self.latch.take("no ready direct recovery index")
    }
}
