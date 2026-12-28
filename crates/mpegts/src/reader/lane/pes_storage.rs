//! Shared lower bound for materializing a validated PES-backed unit.
use super::{Piece, SpanCursor, table_storage};
use crate::pes::{BackingAudit, Pes};
use crate::reader::model::{PacketData, Shared};
use crate::reader::{PayloadSource, PesSource};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, BudgetVec, Bytes, Error, Result, WorkBudget};

/// Freeze a completed copy, restoring its buffer if the shared owner cannot be allocated.
#[inline(always)]
pub(super) fn freeze_copy(buffer: &mut BudgetVec<u8>) -> Result<Bytes> {
    let empty = BudgetVec::new(buffer.budget());
    std::mem::replace(buffer, empty).freeze().map_err(|error| {
        *buffer = error.value;
        error.error
    })
}

// Count each allocation pinned by this PES once, regardless of its slice count.
// Other pool reservations can still cause retryable backpressure.
pub(super) struct Storage(BackingAudit);

impl Storage {
    pub(super) fn new(pes: &Pes, pieces: &BudgetVec<Piece>, copy: Option<usize>) -> Result<Self> {
        let minimum = Budget::control_storage_bytes()
            .checked_add(table_storage(pieces)?)
            .and_then(|n| n.checked_add(pes.table_storage().ok()?))
            .and_then(|n| n.checked_add(PesSource::allocation_bytes().ok()?))
            .and_then(|n| n.checked_add(Shared::<PacketData>::allocation_bytes().ok()?))
            .and_then(|n| n.checked_add(size_of::<PayloadSource>()))
            .and_then(|n| match copy {
                None => Some(n),
                Some(size) => n
                    .checked_add(size)?
                    .checked_add(Bytes::owner_overhead_bytes()),
            })
            .ok_or(Error::Overflow)?;
        Ok(Self(BackingAudit::new(minimum)))
    }

    pub(super) fn check_limit(&self, pool: &Budget) -> Result<()> {
        if self.0.minimum() > pool.limit() {
            return Err(Error::Limit {
                requested: self.0.minimum(),
                maximum: pool.limit(),
            });
        }
        Ok(())
    }

    pub(super) fn step(
        &mut self,
        pes: &Pes,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        self.0.step(pes.spans(), None, work, cancel)
    }
}

/// Publish an already validated extent, borrowing a contiguous source or copying a split one.
#[derive(Default)]
pub(super) enum Output {
    #[default]
    Scanning,
    Borrowing,
    Auditing(Storage),
    Copying(Copy),
}

pub(super) struct Copy {
    buffer: BudgetVec<u8>,
    cursor: SpanCursor,
    position: usize,
}

impl Output {
    pub(super) fn step<const PREFIX_BYTES: usize>(
        &mut self,
        pes: &Pes,
        pieces: &BudgetVec<Piece>,
        end: usize,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<Bytes>> {
        let first = pes.spans().first().ok_or(Error::Truncated)?;
        let size = end - PREFIX_BYTES;
        let contiguous = first.as_ref().len() >= end;
        let pool = pieces.budget();
        if matches!(self, Self::Scanning) {
            *self = if PREFIX_BYTES == 0 && contiguous {
                Self::Borrowing
            } else {
                Self::Auditing(Storage::new(pes, pieces, (!contiguous).then_some(size))?)
            };
        }
        if let Self::Auditing(storage) = self {
            if !storage.step(pes, work, cancel)? {
                return Ok(None);
            }
            storage.check_limit(pool)?;
            if contiguous {
                *self = Self::Borrowing;
            } else {
                if !work.try_charge(1) {
                    return Ok(None);
                }
                let mut buffer = BudgetVec::new(pool);
                buffer.try_reserve_exact(size)?;
                *self = Self::Copying(Copy {
                    buffer,
                    cursor: SpanCursor::default(),
                    position: 0,
                });
            }
        }
        if matches!(self, Self::Borrowing) {
            if PREFIX_BYTES == 0 {
                return first.payload_bytes().map(Some);
            }
            if !work.try_charge(1) {
                return Ok(None);
            }
            return first.payload_bytes()?.slice(PREFIX_BYTES..end).map(Some);
        }
        let Self::Copying(copy) = self else {
            return Err(Error::Internal("PES extent copy phase"));
        };
        while copy.position < end {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let span = pes
                .spans()
                .get(copy.cursor.span)
                .ok_or(Error::Truncated)?
                .as_ref();
            let Some(part) = copy
                .cursor
                .take(span, (end - copy.position).min(4096), work)
            else {
                return Ok(None);
            };
            let skip = PREFIX_BYTES.saturating_sub(copy.position).min(part.len());
            copy.buffer.try_extend_from_slice(&part[skip..])?;
            copy.cursor.advance(part.len(), span.len());
            copy.position += part.len();
        }
        if PREFIX_BYTES != 0 && cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if !work.try_charge(1) {
            return Ok(None);
        }
        freeze_copy(&mut copy.buffer).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AssemblyStep, ParseLimits, SourceEpochs, pes::PesAssembler};
    use triergon_core::SourceId;

    #[test]
    fn the_minimum_includes_charged_pes_tables_and_backing() {
        let pool = Budget::new(4096).unwrap();
        let mut assembler = PesAssembler::new(
            256,
            true,
            pool.clone(),
            ParseLimits::default(),
            SourceEpochs::default(),
        )
        .unwrap();
        let data = Bytes::copy_from_slice(&pool, &[0, 0, 1, 0xe0, 0, 4, 0x80, 0, 0, 1]).unwrap();
        assembler.push(data, true, SourceId(1), 0).unwrap();
        let cancel = AtomicBool::new(false);
        let AssemblyStep::Output(pes) = assembler.poll(&mut WorkBudget::new(64), &cancel).unwrap()
        else {
            panic!("finite PES was not assembled");
        };
        drop(assembler);

        let projected = pool.used()
            + PesSource::allocation_bytes().unwrap()
            + Shared::<PacketData>::allocation_bytes().unwrap()
            + size_of::<PayloadSource>();
        let mut storage = Storage::new(&pes, &BudgetVec::new(&pool), None).unwrap();
        assert!(
            storage
                .step(&pes, &mut WorkBudget::new(1), &cancel)
                .unwrap()
        );
        assert_eq!(
            storage.check_limit(&Budget::new(projected - 1).unwrap()),
            Err(Error::Limit {
                requested: projected,
                maximum: projected - 1,
            })
        );
    }
}
