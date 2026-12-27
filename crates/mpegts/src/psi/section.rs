//! Incremental PSI section assembly, including pointer fields, stuffing and CRCs.

use super::fields::{PAT_TABLE_ID, PMT_TABLE_ID};
use crate::{AssemblyStep, ParseLimits, SourceRange, checked_pid, limit, prepare_range};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, BudgetVec, Bytes, Error, Refused, Result, SourceId, WorkBudget};

/// A pointer field that points past the end of the payload.
pub(crate) const POINTER_FIELD: &str = "PSI pointer";

pub use triergon_bitstream::crc::Crc32Mpeg as PsiCrc32;

/// One complete PSI section as assembled from transport payloads.
#[derive(Debug)]
pub struct Section {
    pid: u16,
    source: Bytes,
    ranges: BudgetVec<SourceRange>,
    /// Known CRC meaning only for PAT and PMT; do not guess private/SI semantics.
    crc: Option<u32>,
}
impl Section {
    /// The 13-bit PID that carried the section.
    pub fn pid(&self) -> u16 {
        self.pid
    }
    /// The whole section bytes, from the table ID through the end of the section.
    pub fn bytes(&self) -> &Bytes {
        &self.source
    }
    /// Where the section bytes lie in the source, one range per contiguous source run.
    pub fn source_ranges(&self) -> &[SourceRange] {
        self.ranges.as_slice()
    }
    /// The CRC-32 remainder over the whole section for PAT and PMT sections (0 when the CRC
    /// matches); `None` for other table IDs.
    pub fn crc_remainder(&self) -> Option<u32> {
        self.crc
    }

    pub(crate) fn repeated(
        budget: &Budget,
        pid: u16,
        accepted: &Bytes,
        entity: SourceId,
        offset: u64,
    ) -> Result<Self> {
        let mut ranges = BudgetVec::new(budget);
        ranges
            .try_push(SourceRange {
                entity,
                offset,
                bytes: accepted.len(),
            })
            .map_err(|rejected| rejected.error)?;
        Ok(Self {
            pid,
            source: accepted.clone(),
            ranges,
            crc: Some(0),
        })
    }

    /// Internal fallible clone of the actual immutable source section. It adds
    /// no validation or acceptance and preserves the original storage and ranges.
    #[cfg(feature = "reference-trace")]
    pub(crate) fn try_clone_charged(&self, budget: &Budget) -> Result<Self> {
        if !self.source.belongs_to(budget) {
            return Err(Error::ForeignPool);
        }
        let mut ranges = BudgetVec::new(budget);
        ranges.try_extend_from_slice(self.source_ranges())?;
        Ok(Self {
            pid: self.pid,
            source: self.source.clone(),
            ranges,
            crc: self.crc,
        })
    }
}

/// Where the read position of a payload lies.
#[derive(Clone, Copy, Debug)]
enum Region {
    /// Before `until`, the pointer's target or, without a unit start, the payload's end:
    /// only the section in progress continues here.
    Tail { until: usize },
    /// After a section that ended in the tail: stuffing up to `until`.
    TailStuffing { until: usize },
    /// From the pointer's target on, where sections start.
    Sections,
    /// Stuffing up to the payload's end.
    Stuffing,
}

#[derive(Debug)]
struct Payload {
    bytes: Bytes,
    position: usize,
    region: Region,
    entity: SourceId,
    offset: u64,
}

/// Assembles the PSI sections of one PID from its transport payloads in source order. The
/// caller routes that PID's payloads here and calls [`Self::discard`] after a loss of
/// continuity; one payload can complete several sections.
#[derive(Debug)]
pub struct SectionAssembler {
    pid: u16,
    budget: Budget,
    limits: ParseLimits,
    buffer: BudgetVec<u8>,
    ranges: BudgetVec<SourceRange>,
    target: Option<usize>,
    crc: PsiCrc32,
    payload: Option<Payload>,
    ended: bool,
    fault: Option<Error>,
}

impl SectionAssembler {
    /// An assembler for the sections on `pid`, charging retained bytes to `budget`.
    ///
    /// Fails with `Invalid` for a PID above 0x1FFE or invalid `limits`.
    pub fn new(pid: u16, budget: Budget, limits: ParseLimits) -> Result<Self> {
        checked_pid(pid)?;
        limits.validate()?;
        Ok(Self {
            pid,
            buffer: BudgetVec::new(&budget),
            ranges: BudgetVec::new(&budget),
            budget,
            limits,
            target: None,
            crc: PsiCrc32::default(),
            payload: None,
            ended: false,
            fault: None,
        })
    }
    pub(crate) fn table_storage(&self) -> Result<usize> {
        let ranges = crate::table_storage(&self.ranges)?;
        let data = crate::table_storage(&self.buffer)?;
        ranges.checked_add(data).ok_or(Error::Overflow)
    }

    /// Supplies the payload of the PID's next transport packet: `bytes` at byte `offset` of
    /// `entity`, with `pusi` when the packet starts a section (its first byte is then the
    /// pointer field). Drain [`Self::poll`] before the next push.
    ///
    /// Refuses the payload, returned unchanged, with `Invalid` while a pushed payload is not
    /// drained, after [`Self::end_of_source`] or for a pointer field that does not point into
    /// the payload, with `ForeignPool` for bytes of another pool, with `Overflow` when the payload's end offset does not fit in a `u64`, and
    /// with the sticky fault once assembly has failed.
    pub fn push(
        &mut self,
        bytes: Bytes,
        pusi: bool,
        entity: SourceId,
        offset: u64,
    ) -> std::result::Result<(), Refused<Bytes>> {
        let failure = if self.payload.is_some() {
            Some(Error::Invalid("PSI payload not drained"))
        } else if self.ended {
            Some(Error::Invalid("PSI after EOF"))
        } else if self.fault.is_some() {
            self.fault
        } else if !bytes.belongs_to(&self.budget) {
            Some(Error::ForeignPool)
        } else if offset.checked_add(bytes.len() as u64).is_none() {
            Some(Error::Overflow)
        } else if pusi && (bytes.is_empty() || usize::from(bytes.as_ref()[0]) + 1 >= bytes.len()) {
            // H.222.0 §2.4.4.2: with the unit start set, a section begins in this payload.
            Some(Error::Invalid(POINTER_FIELD))
        } else {
            None
        };
        if let Some(error) = failure {
            return Err(Refused {
                error,
                value: bytes,
            });
        }
        let until = if pusi {
            1 + usize::from(bytes.as_ref()[0])
        } else {
            bytes.len()
        };
        self.payload = Some(Payload {
            bytes,
            position: usize::from(pusi),
            region: Region::Tail { until },
            entity,
            offset,
        });
        Ok(())
    }
    /// Declares logical end of the source; a later poll finishes or reports a partial section.
    pub fn end_of_source(&mut self) {
        self.ended = true;
    }
    /// The bytes received so far for the section in progress; empty between sections.
    pub fn partial_bytes(&self) -> &[u8] {
        self.buffer.as_slice()
    }
    pub(crate) fn idle(&self) -> bool {
        self.payload.is_none()
            && self.target.is_none()
            && self.fault.is_none()
            && !self.ended
            && self.buffer.is_empty()
    }
    /// Drops the section in progress, a pushed payload, the sticky fault and a declared end of
    /// the source, as after a loss of continuity. The end of an entity or segment needs no
    /// discard: a section continues across it.
    pub fn discard(&mut self) {
        self.buffer = BudgetVec::new(&self.budget);
        self.ranges = BudgetVec::new(&self.budget);
        self.payload = None;
        self.target = None;
        self.crc = PsiCrc32::default();
        self.fault = None;
        self.ended = false;
    }
    /// Advances assembly within `work`: returns a complete section, `NeedPayload` when the pushed
    /// payload is drained, `Yield` when `work` is spent, or `Finished` after
    /// [`end_of_source`](Self::end_of_source).
    ///
    /// Fails with `Invalid` for a bad section length, pointer or stuffing, `Truncated` for a
    /// section cut off by the end of the source, `Limit` beyond the section size limit, and
    /// `Cancelled` when `cancel` is set. `Backpressure`, `Allocation` and `Cancelled` can be
    /// retried. Every later poll returns any other error again.
    pub fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<Section>> {
        if let Some(error) = self.fault {
            return Err(error);
        }
        let result = self.poll_inner(work, cancel);
        if let Err(error) = result.as_ref()
            && !crate::retryable(*error)
        {
            self.fault = Some(*error);
        }
        result
    }
    fn publish(&mut self) -> Result<Section> {
        let buffer = std::mem::replace(&mut self.buffer, BudgetVec::new(&self.budget));
        let source = match buffer.freeze() {
            Ok(source) => source,
            Err(rejected) => {
                self.buffer = rejected.value;
                return Err(rejected.error);
            }
        };
        let crc = if matches!(source.as_ref()[0], PAT_TABLE_ID | PMT_TABLE_ID) {
            Some(self.crc.remainder())
        } else {
            None
        };
        let ranges = std::mem::replace(&mut self.ranges, BudgetVec::new(&self.budget));
        self.target = None;
        self.crc = PsiCrc32::default();
        if let Some(payload) = self.payload.as_mut()
            && let Region::Tail { until } = payload.region
        {
            payload.region = Region::TailStuffing { until };
        }
        Ok(Section {
            pid: self.pid,
            source,
            ranges,
            crc,
        })
    }

    fn poll_inner(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<Section>> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let builder = &mut self.buffer;
            let length = builder.len();
            if self.target == Some(length) {
                return self.publish().map(AssemblyStep::Output);
            }
            let Some(payload) = self.payload.as_mut() else {
                return if self.ended {
                    if length != 0 {
                        Err(Error::Truncated)
                    } else {
                        Ok(AssemblyStep::Finished)
                    }
                } else {
                    Ok(AssemblyStep::NeedPayload)
                };
            };
            let end = payload.bytes.len();
            let (until, stuffing) = match payload.region {
                Region::Tail { until } => (until, false),
                Region::TailStuffing { until } => (until, true),
                Region::Sections => (end, false),
                Region::Stuffing => (end, true),
            };
            if payload.position == until {
                if until == end {
                    self.payload = None;
                } else if length != 0 {
                    return Err(Error::Invalid("PSI pointer before partial end"));
                } else {
                    payload.region = Region::Sections;
                }
                continue;
            }
            if length == 0 && matches!(payload.region, Region::Tail { .. }) {
                // No section is in progress: the bytes before the next start are not ours.
                let count = work.take((until - payload.position) as u64) as usize;
                if count == 0 {
                    return Ok(AssemblyStep::Yield);
                }
                payload.position += count;
                continue;
            }
            if stuffing || (length == 0 && payload.bytes.as_ref()[payload.position] == 0xff) {
                // Check a bounded prefix of the stuffing run per cancellation poll.
                let available = (until - payload.position).min(64) as u64;
                let count = available.min(work.remaining()) as usize;
                if count == 0 {
                    return Ok(AssemblyStep::Yield);
                }
                let run = &payload.bytes.as_ref()[payload.position..payload.position + count];
                if let Some(invalid) = run.iter().position(|&byte| byte != 0xff) {
                    work.take((invalid + 1) as u64);
                    return Err(Error::Invalid("PSI stuffing tail"));
                }
                work.take(count as u64);
                if !stuffing {
                    payload.region = Region::Stuffing;
                }
                payload.position += count;
                continue;
            }
            if !work.try_charge(1) {
                return Ok(AssemblyStep::Yield);
            }
            let target = self.target.unwrap_or(3);
            let count = (target - length)
                .min(until - payload.position)
                .min(work.remaining().min(63) as usize + 1);
            let run = &payload.bytes.as_ref()[payload.position..payload.position + count];
            let physical = payload
                .offset
                .checked_add(payload.position as u64)
                .ok_or(Error::Overflow)?;
            let extent = SourceRange {
                entity: payload.entity,
                offset: physical,
                bytes: count,
            };
            builder.try_reserve_exact(target - length)?;
            let write = prepare_range(&mut self.ranges, extent, self.limits.source_spans)?;
            builder.try_extend_from_slice(run)?;
            write.commit()?;
            for &byte in run {
                self.crc.update_byte(byte);
            }
            work.take(count as u64 - 1);
            payload.position += count;
            if length + count == 3 {
                let data = builder.as_slice();
                let count = (usize::from(data[1] & 15) << 8) | usize::from(data[2]);
                let total = 3 + count;
                if (data[0] == PAT_TABLE_ID && count < 9)
                    || (data[0] == PMT_TABLE_ID && count < 13)
                    || (matches!(data[0], PAT_TABLE_ID | PMT_TABLE_ID) && total > 1024)
                    || (data[1] & 128 != 0 && count < 9)
                    // H.222.0 §2.4.4.10 and §2.4.4.11: at most 4093 bytes follow the length.
                    || count > 4093
                {
                    return Err(Error::Invalid("PSI section length"));
                }
                if total > self.limits.section_bytes {
                    return Err(limit(total, self.limits.section_bytes));
                }
                self.target = Some(total);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assembler(pool: &Budget) -> SectionAssembler {
        SectionAssembler::new(0x100, pool.clone(), ParseLimits::default()).unwrap()
    }

    #[test]
    fn a_pointer_must_point_into_its_payload() {
        let pool = Budget::new(16 * 1024).unwrap();
        let mut psi = assembler(&pool);
        let payload = Bytes::copy_from_slice(&pool, &[3, 0xff, 0xff, 0xff]).unwrap();
        let refused = psi.push(payload, true, SourceId(1), 0).unwrap_err();
        assert_eq!(refused.error, Error::Invalid(POINTER_FIELD));
        let payload = Bytes::copy_from_slice(&pool, &[2, 0xff, 0xff, 0xff]).unwrap();
        assert!(psi.push(payload, true, SourceId(1), 0).is_ok());
    }

    #[test]
    fn a_private_section_longer_than_the_standard_allows_is_invalid() {
        let pool = Budget::new(16 * 1024).unwrap();
        for (high, low, expected) in [
            (0x3f, 0xfd, None),
            (0x3f, 0xfe, Some(Error::Invalid("PSI section length"))),
            (0x3f, 0xff, Some(Error::Invalid("PSI section length"))),
        ] {
            let mut psi = assembler(&pool);
            let payload = Bytes::copy_from_slice(&pool, &[0, 0x40, high, low, 0]).unwrap();
            psi.push(payload, true, SourceId(1), 0).unwrap();
            let result = psi.poll(&mut WorkBudget::new(64), &AtomicBool::new(false));
            assert_eq!(result.err(), expected);
        }
    }
}
