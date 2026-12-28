//! What the recovery cursors share: the latch around a step, FFmpeg's walk of the chunks
//! it lays samples out in, and the fields of an index entry.
use super::DescriptionIndexEntry;
use crate::{
    CursorStatus, Next, Sample,
    compat::mov::{cursor::PacketLimits, index::MAXIMUM_INDEX_SIZE, view::PacketView},
    table::SampleTable,
};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Error, Result};

/// A cursor's ready item and latched failure.
#[derive(Debug)]
pub(super) struct Latched<T> {
    ready: Option<T>,
    failed: Option<Error>,
}
impl<T> Default for Latched<T> {
    fn default() -> Self {
        Self {
            ready: None,
            failed: None,
        }
    }
}
impl<T> Latched<T> {
    /// Takes the next item from `step` unless one is waiting. Any error, cancellation
    /// included, latches and drops the waiting item.
    pub(super) fn poll(
        &mut self,
        cancel: &AtomicBool,
        step: impl FnOnce() -> Result<Next<T>>,
    ) -> Result<CursorStatus> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let next = if cancel.load(Ordering::Relaxed) {
            Err(Error::Cancelled)
        } else if self.ready.is_some() {
            return Ok(CursorStatus::Ready);
        } else {
            step()
        };
        match next {
            Ok(Next::Item(item)) => {
                self.ready = Some(item);
                Ok(CursorStatus::Ready)
            }
            Ok(Next::Yield) => Ok(CursorStatus::Yield),
            Ok(Next::End) => Ok(CursorStatus::End),
            Err(error) => {
                self.failed = Some(error);
                self.ready = None;
                Err(error)
            }
        }
    }
    /// The ready item unless a failure is latched.
    pub(super) fn take(&mut self, missing: &'static str) -> Result<T> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        self.ready.take().ok_or(Error::Invalid(missing))
    }
}

/// Packets since the last key packet, as FFmpeg's index counts them.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct KeyDistance(Option<u64>);
impl KeyDistance {
    /// The distance of the next packet; 0 for a key packet and for the first packet.
    pub(super) fn advance(&mut self, key: bool) -> Result<u64> {
        let distance = match self.0 {
            Some(distance) if !key => distance.checked_add(1).ok_or(Error::Overflow)?,
            _ => 0,
        };
        self.0 = Some(distance);
        Ok(distance)
    }
}

/// The position of FFmpeg's layout in a table: each chunk takes the row whose first chunk
/// it reaches, however that row reads otherwise.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ChunkWalk {
    /// Samples laid out.
    pub(super) ordinal: u64,
    /// Chunks entered, which is the current chunk's 1-based number.
    pub(super) chunk: u32,
    /// The current chunk's 0-based `stsc` row.
    pub(super) row: u32,
    /// Samples left in the current chunk.
    pub(super) left: u32,
    /// Absolute file offset of the next sample.
    byte: u64,
}
impl ChunkWalk {
    /// Whether every sample is laid out or the last chunk is used up.
    pub(super) fn ended(&self, table: &SampleTable) -> bool {
        self.ordinal == table.sample_count()
            || (self.left == 0 && self.chunk == table.chunk_offsets().table.count)
    }
    /// Moves to the next chunk and its row. The caller sets how many samples it holds.
    pub(super) fn enter_chunk(&mut self, table: &SampleTable) -> Result<()> {
        let runs = table.chunk_runs();
        let number = self.chunk.checked_add(1).ok_or(Error::Overflow)?;
        if self.row + 1 < runs.count && runs.word(self.row + 1, 0)? == number {
            self.row += 1;
        }
        self.byte = table.chunk_offsets().get(self.chunk)?;
        self.chunk = number;
        Ok(())
    }
    /// `declaration` with the byte range and description index the layout gives it.
    pub(super) fn place(&self, table: &SampleTable, declaration: &Sample) -> Result<Sample> {
        let mut placed = declaration.clone();
        placed.description_index = table.chunk_runs().word(self.row, 8)?;
        placed.range = self.byte
            ..self
                .byte
                .checked_add(u64::from(table.sample_sizes().get(self.ordinal)?))
                .ok_or(Error::Overflow)?;
        Ok(placed)
    }
    /// Moves past `placed`; `Error::Invalid` with `empty_chunk` when its chunk holds no
    /// sample.
    pub(super) fn advance(&mut self, placed: &Sample, empty_chunk: &'static str) -> Result<()> {
        self.byte = placed.range.end;
        self.left = self
            .left
            .checked_sub(1)
            .ok_or(Error::Invalid(empty_chunk))?;
        self.ordinal += 1;
        Ok(())
    }
}

/// Checks one track of `samples` samples in one media extent against `limits`.
pub(super) fn require_one_track(samples: u64, limits: PacketLimits) -> Result<()> {
    crate::require_count(1, limits.max_tracks as u64, "packet track count")?;
    crate::require_count(
        1,
        limits.max_media_extents as u64,
        "packet media extent count",
    )?;
    crate::require_count(
        samples,
        limits.max_source_samples,
        "packet source sample count",
    )
}

/// Native index fields of a demux packet; the error texts name the profile.
pub(super) fn native_index_entry(
    packet: &PacketView,
    ordinal: u64,
    distance: u64,
    flags_error: &'static str,
    position_error: &'static str,
) -> Result<DescriptionIndexEntry> {
    let size = packet
        .source_range
        .end
        .checked_sub(packet.source_range.start)
        .ok_or(Error::Overflow)?;
    if size > MAXIMUM_INDEX_SIZE {
        return Err(Error::Unsupported("index signed size"));
    }
    if packet.flags & !1 != 0 {
        return Err(Error::Unsupported(flags_error));
    }
    Ok(DescriptionIndexEntry {
        ordinal,
        position: i64::try_from(packet.source_range.start)
            .map_err(|_| Error::Unsupported(position_error))?,
        timestamp: packet.dts_field.signed_ticks(),
        flags: i32::from(packet.flags & 1 != 0),
        size: u32::try_from(size).map_err(|_| Error::Overflow)?,
        min_distance: i32::try_from(distance).map_err(|_| Error::Overflow)?,
    })
}
