//! The inspection of a core header as a job over one record the caller owns.
use super::inspect::observed_header_bits;
use super::{DtsPackedHeader, DtsSourceIdentity, inspect_header_bits};
use crate::check_limit;
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, Bytes, Error, Result, SourceLocation, Step, WorkBudget};

/// The result of a [`DtsHeaderInspector`]: the record and what its header holds.
#[derive(Clone, Debug)]
pub struct DtsInspection {
    raw: Bytes,
    identity: DtsSourceIdentity,
    header: DtsPackedHeader,
}

impl DtsInspection {
    /// The whole record exactly as it was given, including any bytes after the
    /// header.
    pub fn source_bytes(&self) -> &Bytes {
        &self.raw
    }
    /// Where the record came from, as the caller stated it.
    pub const fn identity(&self) -> DtsSourceIdentity {
        self.identity
    }
    /// The header fields the record holds and the constraints they break.
    pub const fn header(&self) -> &DtsPackedHeader {
        &self.header
    }
}

/// Where an inspection stands. The record is held only until the result is
/// returned.
enum State {
    /// The work the inspection costs, `unpaid` units of it still to be charged.
    Inspecting {
        raw: Bytes,
        unpaid: u8,
    },
    Complete,
    Failed(Error),
}

/// Inspects the core header of one record the caller owns, as
/// [`inspect_header_bits`] does, within a work budget: every field is reported with its
/// source bits and every constraint the header breaks, where
/// [`probe_core_header`](crate::dts::probe_core_header) refuses the header at the
/// first one. The result keeps every byte of the record as it is, including any after
/// the header.
///
/// One bit costs one unit of work, and so do an absent `HCRC`, the validation
/// and the result. A step without work does nothing; one unit always makes
/// progress. The inspector allocates and copies nothing, so a full pool never
/// delays the result. An error, cancellation included, is returned again by
/// every later step.
pub struct DtsHeaderInspector {
    identity: DtsSourceIdentity,
    record_end: SourceLocation,
    state: State,
}

impl std::fmt::Debug for DtsHeaderInspector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (unpaid, failure) = match self.state {
            State::Inspecting { unpaid, .. } => (unpaid, None),
            State::Complete => (0, None),
            State::Failed(error) => (0, Some(error)),
        };
        f.debug_struct("DtsHeaderInspector")
            .field("identity", &self.identity)
            .field("unpaid_work", &unpaid)
            .field("failure", &failure)
            .finish_non_exhaustive()
    }
}

impl DtsHeaderInspector {
    /// An inspector of `source`, a record that begins where a frame's sync word is
    /// expected and that `identity` locates. `source` must be charged to `pool`. Bytes
    /// after the header are not read. Fails with `ForeignPool` when `source` is charged
    /// to another pool; `Invalid` when `maximum_record_bytes` is zero, `Limit` when the
    /// record is longer than that; `Overflow` when the record ends beyond offset
    /// `u64::MAX`.
    pub fn new(
        pool: &Budget,
        identity: DtsSourceIdentity,
        source: Bytes,
        maximum_record_bytes: usize,
    ) -> Result<Self> {
        if !source.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        if maximum_record_bytes == 0 {
            return Err(Error::Invalid("zero DTS inspection byte policy"));
        }
        check_limit(source.len(), maximum_record_bytes)?;
        let end = identity
            .offset
            .checked_add(u64::try_from(source.len()).map_err(|_| Error::Overflow)?)
            .ok_or(Error::Overflow)?;
        Ok(Self {
            identity,
            record_end: SourceLocation {
                source: identity.source,
                offset: end,
            },
            state: State::Inspecting {
                unpaid: inspection_work(&source),
                raw: source,
            },
        })
    }

    /// Advances the inspection. `Ready` occurs once, then `End` at the record's end:
    /// the end of the owned record, not an observed end of the transport. An owned
    /// record never requests input. Fails with `Cancelled` when `cancel` is set. A
    /// header that breaks the specification is not an error: it is reported in the
    /// result.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<DtsInspection>> {
        if let State::Failed(error) = self.state {
            return Err(error);
        }
        let result = self.advance(work, cancel);
        if let Err(error) = result {
            self.state = State::Failed(error);
        }
        result
    }

    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<DtsInspection>> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let (raw, unpaid) = match &mut self.state {
            State::Inspecting { raw, unpaid } => (raw, unpaid),
            State::Complete => return Ok(Step::End(self.record_end)),
            &mut State::Failed(error) => return Err(error),
        };
        *unpaid -= work.take(u64::from(*unpaid)) as u8;
        if *unpaid != 0 {
            return Ok(Step::Yield);
        }
        let inspection = DtsInspection {
            header: inspect_header_bits(raw, header_prefix_bits(raw))?,
            raw: raw.clone(),
            identity: self.identity,
        };
        self.state = State::Complete;
        Ok(Step::Ready(inspection))
    }
}

/// Bits of `record` that a header can span.
fn header_prefix_bits(record: &[u8]) -> usize {
    record.len().min(15) * 8
}

/// One unit of work for each bit read, one for an absent `HCRC` whose place the record
/// reaches, one for the validation and one for the result.
fn inspection_work(record: &[u8]) -> u8 {
    /// Bits before `HCRC`.
    const HCRC_OFFSET: usize = 88;
    let bits = observed_header_bits(record, header_prefix_bits(record));
    let absent_crc = bits >= HCRC_OFFSET && record[4] & 2 == 0;
    bits as u8 + u8::from(absent_crc) + 2
}
