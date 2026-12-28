use crate::avc::{AvcAnnexBLimits, IDR};
use crate::nal::{Codec, NalHeader, split_length_prefixed};
use crate::nal::{NalFacts, NalUnit};
use crate::retryable;
use crate::{BuildStep, check_count, check_limit, hevc};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, BudgetVec, Bytes, Error, Result, WorkBudget};

/// The four-byte start code written before every NAL unit; a three-byte code
/// is its last three bytes.
pub(crate) const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// One NAL unit behind a four-byte start code, as [`AnnexBWriter`] writes it.
#[derive(Clone, Debug)]
pub struct AnnexBOutput {
    bytes: Bytes,
    source_facts: NalFacts,
}

impl AnnexBOutput {
    /// `00 00 00 01` followed by the NAL unit's bytes.
    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }
    /// Where the NAL unit lay in its source and how it was framed there.
    pub const fn source_facts(&self) -> NalFacts {
        self.source_facts
    }
}

/// Writes one NAL unit behind `00 00 00 01`, its bytes unchanged: nothing is added,
/// emulation prevention included. The four-byte code carries the Annex B `zero_byte`,
/// which is valid whether or not the NAL unit starts an access unit.
#[derive(Debug)]
pub struct AnnexBWriter {
    total: usize,
    reserved: bool,
    state: State,
}

/// Where a write stands. The NAL unit and the output are held only while it is
/// written.
#[derive(Debug)]
enum State {
    Writing {
        input: NalUnit,
        output: BudgetVec<u8>,
    },
    Complete,
    Failed(Error),
}

impl AnnexBWriter {
    /// A writer for `input`, whose bytes are charged to `pool`; the output is charged
    /// to it too. Fails with [`Error::ForeignPool`] when `input` is charged to another
    /// pool; [`Error::Limit`] when the NAL unit and its start code exceed
    /// `maximum_output_bytes`.
    pub fn new(pool: &Budget, input: NalUnit, maximum_output_bytes: usize) -> Result<Self> {
        if !input.bytes().belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        let total = input.bytes().len().checked_add(4).ok_or(Error::Overflow)?;
        if total > maximum_output_bytes {
            return Err(Error::Limit {
                requested: total,
                maximum: maximum_output_bytes,
            });
        }
        Ok(Self {
            total,
            reserved: false,
            state: State::Writing {
                input,
                output: BudgetVec::new(pool),
            },
        })
    }

    /// Writes for as long as `work` lasts: one unit per byte copied and one per
    /// reservation or freeze attempt. Fails with [`Error::Cancelled`] when `cancel` is
    /// set. [`Error::Backpressure`] and [`Error::Allocation`] are retryable: the writer
    /// keeps its progress. Every other error is final and returned again by each later
    /// call.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<AnnexBOutput>> {
        if let State::Failed(error) = self.state {
            return Err(error);
        }
        if cancel.load(Ordering::Relaxed) {
            self.state = State::Failed(Error::Cancelled);
            return Err(Error::Cancelled);
        }
        let result = self.write(work, cancel);
        if let Err(error) = result
            && !retryable(error)
        {
            self.state = State::Failed(error);
        }
        result
    }

    fn write(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<AnnexBOutput>> {
        let State::Writing { input, output } = &mut self.state else {
            return Ok(BuildStep::Complete);
        };
        if !self.reserved {
            if !work.try_charge(1) {
                return Ok(BuildStep::Yield);
            }
            output.try_reserve_exact(self.total)?;
            self.reserved = true;
        }

        let mut copied = output.len();
        if !copy_annex_b_segment(4, input.bytes(), output, &mut copied, work, cancel)? {
            return Ok(BuildStep::Yield);
        }
        if !work.try_charge(1) {
            return Ok(BuildStep::Yield);
        }
        let source_facts = input.facts();
        let bytes = crate::freeze_whole(output)?;
        self.state = State::Complete;
        Ok(BuildStep::Ready(AnnexBOutput {
            bytes,
            source_facts,
        }))
    }
}

/// The checked extent and random-access status of an Annex B sample in progress.
#[derive(Debug)]
pub(crate) struct SampleScan<'a> {
    rest: Option<&'a [u8]>,
    limits: AvcAnnexBLimits,
    nals: usize,
    bytes: usize,
    random_access: bool,
    failure: Option<Error>,
}

impl<'a> SampleScan<'a> {
    pub(crate) fn new(sample: &'a [u8], limits: AvcAnnexBLimits, codec: Codec) -> Result<Self> {
        if limits.maximum_nals == 0
            || limits.maximum_output_bytes == 0
            || limits.maximum_packet_bytes == 0
        {
            return Err(Error::Invalid(match codec {
                Codec::Avc => "zero AVC feed limit",
                Codec::Hevc => "zero HEVC feed limit",
            }));
        }
        if sample.is_empty() {
            return Err(Error::Invalid(match codec {
                Codec::Avc => "empty AVC access unit",
                Codec::Hevc => "empty HEVC access unit",
            }));
        }
        check_limit(sample.len(), limits.maximum_packet_bytes)?;
        Ok(Self {
            rest: Some(sample),
            limits,
            nals: 0,
            bytes: 0,
            random_access: false,
            failure: None,
        })
    }

    #[inline]
    pub(crate) fn step(
        &mut self,
        codec: Codec,
        width: usize,
        parameter_bytes: usize,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<(bool, usize)>> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let result = self.scan(codec, width, parameter_bytes, work, cancel);
        if let Err(error) = result {
            self.failure = Some(error);
        }
        result
    }

    #[inline]
    fn scan(
        &mut self,
        codec: Codec,
        width: usize,
        parameter_bytes: usize,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<(bool, usize)>> {
        let Some(mut rest) = self.rest else {
            return Ok(BuildStep::Complete);
        };
        while !rest.is_empty() {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(BuildStep::Yield);
            }
            self.nals = self.nals.checked_add(1).ok_or(Error::Overflow)?;
            check_count(
                self.nals,
                self.limits.maximum_nals,
                match codec {
                    Codec::Avc => "AVC sample NAL unit count",
                    Codec::Hevc => "HEVC sample NAL unit count",
                },
            )?;
            let (nal, tail) = split_length_prefixed(rest, width).ok_or(Error::Truncated)?;
            if nal.is_empty() {
                return Err(Error::Invalid(match codec {
                    Codec::Avc => "empty AVC NAL",
                    Codec::Hevc => "empty HEVC NAL",
                }));
            }
            let nal_type = NalHeader::parse(codec, nal)?.nal_unit_type();
            self.random_access |= match codec {
                Codec::Avc => nal_type == IDR,
                Codec::Hevc => hevc::is_irap(nal_type),
            };
            self.bytes = add_nal_bytes(self.bytes, nal.len())?;
            check_limit(self.bytes, self.limits.maximum_output_bytes)?;
            self.rest = Some(tail);
            rest = tail;
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let mut bytes = self.bytes;
        if self.random_access {
            bytes = bytes.checked_add(parameter_bytes).ok_or(Error::Overflow)?;
            check_limit(bytes, self.limits.maximum_output_bytes)?;
        }
        self.rest = None;
        Ok(BuildStep::Ready((self.random_access, bytes)))
    }
}

pub(crate) fn add_nal_bytes(bytes: usize, payload: usize) -> Result<usize> {
    bytes
        .checked_add(START_CODE.len())
        .and_then(|n| n.checked_add(payload))
        .ok_or(Error::Overflow)
}

pub(crate) fn sample_nals(
    mut rest: &[u8],
    width: super::LengthSize,
) -> impl Iterator<Item = &[u8]> {
    let width = usize::from(width.bytes());
    std::iter::from_fn(move || {
        let (nal, tail) = split_length_prefixed(rest, width)?;
        rest = tail;
        Some(nal)
    })
}

/// The most bytes copied between two work and cancellation checkpoints.
pub(crate) const COPY_CHUNK: usize = 4096;

/// Resume copying one start code and its payload without crossing a work or
/// cancellation checkpoint. The cursor is relative to the start code.
#[inline(never)]
pub(crate) fn copy_annex_b_segment(
    prefix: usize,
    payload: &[u8],
    output: &mut BudgetVec<u8>,
    copied: &mut usize,
    work: &mut WorkBudget,
    cancel: &AtomicBool,
) -> Result<bool> {
    let end = payload.len().checked_add(prefix).ok_or(Error::Overflow)?;
    // A segment that fits one chunk and the remaining work is copied in one
    // pass, with the charge and cancellation check of the chunked copy.
    if *copied == 0 && end != 0 && end <= COPY_CHUNK && end as u64 <= work.remaining() {
        push_start_code(output, prefix)?;
        output.try_extend_from_slice(payload)?;
        work.take(end as u64);
        *copied = end;
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        return Ok(true);
    }
    while *copied < end {
        let remaining = if *copied < prefix {
            &START_CODE[4 - prefix + *copied..]
        } else {
            &payload[*copied - prefix..]
        };
        let count = (work.remaining().min(COPY_CHUNK as u64) as usize).min(remaining.len());
        if count == 0 {
            return Ok(false);
        }
        output.try_extend_from_slice(&remaining[..count])?;
        work.take(count as u64);
        *copied += count;
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
    }
    Ok(true)
}

/// Append the last `prefix` bytes of the four-byte start code. The three- and
/// four-byte codes are fixed-size copies, which compile to stores rather than
/// a call to copy a few bytes.
#[inline(always)]
pub(crate) fn push_start_code(output: &mut BudgetVec<u8>, prefix: usize) -> Result<()> {
    match prefix {
        4 => output.try_extend_from_slice(&START_CODE),
        3 => output.try_extend_from_slice(&START_CODE[1..]),
        _ => output.try_extend_from_slice(&START_CODE[4 - prefix..]),
    }
}
