#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![warn(
    missing_docs,
    missing_debug_implementations,
    unreachable_pub,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used
)]

pub mod clock;
pub mod compat;
pub mod mux;
pub mod pes;
pub mod psi;
pub mod reader;
#[cfg(feature = "reference-trace")]
pub mod reference_trace;
pub mod stream;
pub mod transport;

pub use reader::{AccessUnit, Packet, Reader, ReaderConfig, ReaderEvent, Track};
pub use transport::PacketFormat;

use triergon_core::{BudgetVec, Error, Result, SourceId};

/// Format bounds on sections, PES packets and tables, independent from the shared
/// live-capacity budget.
///
/// Byte bounds fail with `Limit` and count bounds with `Policy`. Building a parser fails with `Invalid` when
/// `section_bytes` is outside 3..=4096, `pes_bytes` is below 6 or any count is zero.
#[derive(Clone, Copy, Debug)]
pub struct ParseLimits {
    /// Maximum bytes of one PSI section, from its table ID through its CRC; 3 to 4096,
    /// default 4096. PAT and PMT sections keep their normative 1024-byte limit even when
    /// this is larger.
    pub section_bytes: usize,
    /// Maximum bytes of one PES packet, from its start code through its payload; at least
    /// 6, default 16 MiB. Also bounds an unbounded video PES.
    pub pes_bytes: usize,
    /// Maximum source ranges of one section, and of one PES header or payload span list;
    /// default 4096.
    pub source_spans: usize,
    /// Maximum program entries in one PAT version, across its sections; default 64.
    pub programs: usize,
    /// Maximum elementary streams in one PMT; default 64.
    pub streams: usize,
    /// Maximum descriptors in one PMT section, program and stream loops together; default
    /// 256.
    pub descriptors: usize,
}

impl Default for ParseLimits {
    fn default() -> Self {
        Self {
            section_bytes: 4096,
            pes_bytes: 16 * 1024 * 1024,
            source_spans: 4096,
            programs: 64,
            streams: 64,
            descriptors: 256,
        }
    }
}

impl ParseLimits {
    pub(crate) fn validate(self) -> Result<Self> {
        if !(3..=4096).contains(&self.section_bytes)
            || self.pes_bytes < 6
            || self.source_spans == 0
            || self.programs == 0
            || self.streams == 0
            || self.descriptors == 0
        {
            return Err(Error::Invalid("TS parser limits"));
        }
        Ok(self)
    }
}

/// Container-local provenance. Entity identity is not an I/O generation or epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceRange {
    /// The source entity the bytes were read from.
    pub entity: SourceId,
    /// Byte offset of the first byte in that entity.
    pub offset: u64,
    /// Length of the range in bytes.
    pub bytes: usize,
}

impl SourceRange {
    pub(crate) fn end(self) -> Result<u64> {
        self.offset
            .checked_add(u64::try_from(self.bytes).map_err(|_| Error::Overflow)?)
            .ok_or(Error::Overflow)
    }
}

/// Source facts supplied by the format coordinator; neither is an I/O token.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceEpochs {
    /// Advances at each accepted PCR discontinuity and each explicit stream
    /// discontinuity; 0 for the initial time base.
    pub clock: u64,
    /// Advances with each accepted program map, each PAT that changes the selected
    /// program's PMT PID or transport stream ID, and each explicit stream discontinuity;
    /// 0 before the first PAT.
    pub configuration: u64,
}

/// One parser poll produces at most one owned object and never performs source I/O.
#[derive(Debug)]
pub enum AssemblyStep<T> {
    /// A completed object.
    Output(T),
    /// The pushed payload is used up; push the next payload before polling again.
    NeedPayload,
    /// The work grant is spent; poll again with a new grant.
    Yield,
    /// The source has ended and every object has been returned.
    Finished,
}

impl<T> AssemblyStep<T> {
    /// The same step, with a completed object converted by `f`.
    #[inline]
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> AssemblyStep<U> {
        match self {
            Self::Output(output) => AssemblyStep::Output(f(output)),
            Self::NeedPayload => AssemblyStep::NeedPayload,
            Self::Yield => AssemblyStep::Yield,
            Self::Finished => AssemblyStep::Finished,
        }
    }
}

/// Fails with `error` at a state that the operation's own earlier steps exclude.
///
/// Out of line and cold, as a panic is: the same error written inline changes how the
/// surrounding loop is compiled (+0.9% on DTS reads at the framer dispatch).
#[cold]
#[inline(never)]
pub(crate) fn refuse<T>(error: Error) -> Result<T> {
    Err(error)
}

pub(crate) fn checked_pid(pid: u16) -> Result<()> {
    if pid >= transport::pid::NULL {
        Err(Error::Invalid("assembly PID"))
    } else {
        Ok(())
    }
}

pub(crate) fn table_storage<T>(table: &BudgetVec<T>) -> Result<usize> {
    table
        .capacity()
        .checked_mul(size_of::<T>())
        .ok_or(Error::Overflow)
}

/// Whether an operation that failed with `error` can be retried unchanged: the pool
/// was full, an allocation failed or the caller cancelled.
pub(crate) fn retryable(error: Error) -> bool {
    matches!(
        error,
        Error::Backpressure(..) | Error::Allocation | Error::Cancelled
    )
}

pub(crate) fn limit(requested: usize, maximum: usize) -> Error {
    Error::Limit { requested, maximum }
}

pub(crate) enum RangeWrite<'a> {
    Extend(&'a mut SourceRange, usize),
    Append(&'a mut BudgetVec<SourceRange>, SourceRange),
}

impl RangeWrite<'_> {
    pub(crate) fn commit(self) -> Result<()> {
        match self {
            Self::Extend(last, total) => {
                last.bytes = total;
                Ok(())
            }
            Self::Append(ranges, range) => ranges.try_push(range).map_err(|error| error.error),
        }
    }
}

/// Reserve before either byte or extent state is committed. Adjacent physical
/// regions coalesce independently of the caller's work-yield schedule.
pub(crate) fn prepare_range(
    ranges: &mut BudgetVec<SourceRange>,
    range: SourceRange,
    maximum: usize,
) -> Result<RangeWrite<'_>> {
    range.end()?;
    if let Some(last) = ranges.as_slice().last()
        && last.entity == range.entity
        && last.end().ok() == Some(range.offset)
    {
        let total = last.bytes.checked_add(range.bytes).ok_or(Error::Overflow)?;
        let index = ranges.len() - 1;
        return Ok(RangeWrite::Extend(&mut ranges.as_mut_slice()[index], total));
    }
    if ranges.len() == maximum {
        return Err(Error::Policy("MPEG-TS source span count"));
    }
    ranges.try_reserve_exact(1)?;
    Ok(RangeWrite::Append(ranges, range))
}
