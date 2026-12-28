//! The configuration of a packet session as Annex B extradata, in a bounded output.
use super::NalPacketConfiguration;
use crate::compat::nal::packet::{
    NalConfigurationRefusal, copy_annex_b_whole, start_annex_b_output,
};
use crate::nal::annexb::copy_annex_b_segment;
use crate::retryable;
use crate::{BuildStep, avc::AvcConfigArrayKind, check_limit};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, BudgetVec, Bytes, Error, Result, WorkBudget};

/// A session configuration as Annex B extradata, written by
/// [`NalPacketConfigWriter`].
pub struct NalPacketConfigOutput {
    bytes: Bytes,
    source: Bytes,
    source_refusal: NalConfigurationRefusal,
}
impl std::fmt::Debug for NalPacketConfigOutput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NalPacketConfigOutput")
            .field("output_bytes", &self.bytes.len())
            .field("source_bytes", &self.source.len())
            .field("strict_source_refusal", &self.strict_source_refusal())
            .finish_non_exhaustive()
    }
}
impl NalPacketConfigOutput {
    /// The Annex B extradata: every SPS and PPS of an AVC record, or every NAL
    /// unit of an HEVC record, in record order and each behind `00 00 00 01`.
    /// For a passthrough configuration, its bytes as they are.
    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }
    /// The configuration's source bytes: the record the output was written
    /// from, or the passthrough bytes.
    pub fn source_bytes(&self) -> &Bytes {
        &self.source
    }
    /// The error with which the strict record parser refuses the record, when
    /// it was accepted through [`crate::compat::nal`]; `None` for a record that
    /// parser accepts.
    pub fn strict_source_refusal(&self) -> Option<Error> {
        self.source_refusal.error()
    }
}

/// The record and error of an HEVC configuration that declares an array of a
/// NAL unit type the filter does not write: any type but 32 to 34, 39 and 40.
/// No output exists for it.
pub struct NalPacketConfigRejection {
    source: Bytes,
    error: Error,
    declared_array_type: u8,
    source_refusal: NalConfigurationRefusal,
}
impl std::fmt::Debug for NalPacketConfigRejection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NalPacketConfigRejection")
            .field("source_bytes", &self.source.len())
            .field("source_error", &self.error)
            .field("declared_array_type", &self.declared_array_type)
            .field("strict_source_refusal", &self.strict_source_refusal())
            .finish_non_exhaustive()
    }
}
impl NalPacketConfigRejection {
    /// The whole record as it was given.
    pub fn source_bytes(&self) -> &Bytes {
        &self.source
    }
    /// The NAL unit type the first such array declares, 0 to 63.
    pub fn declared_array_type(&self) -> u8 {
        self.declared_array_type
    }
    /// The error with which the strict record parser refuses the record, when
    /// it was accepted through [`crate::compat::nal`]; `None` for a record that
    /// parser accepts.
    pub fn strict_source_refusal(&self) -> Option<Error> {
        self.source_refusal.error()
    }
    /// FFmpeg's return code for initialising `hevc_mp4toannexb` with this
    /// record: `AVERROR_INVALIDDATA`. It is a constant for comparison, compiled
    /// with the `reference-trace` feature; FFmpeg is not called.
    #[cfg(feature = "reference-trace")]
    pub fn native_initialize_result(&self) -> i32 {
        -1_094_995_529
    }
}
// A byte tag: a niche tag in the output would be decoded on every round.
#[repr(u8)]
enum Phase {
    /// Admit the HEVC decoder arrays, `admitted` of them so far.
    Arrays { admitted: usize },
    /// Size the output, NAL by NAL or from the record's validated extent: the NAL
    /// units before `index` take `total` bytes.
    Size { index: usize, total: usize },
    /// Charge and allocate the output of `total` bytes.
    Reserve { total: usize },
    /// Copy the start codes and NAL payloads into the output, then publish it once
    /// it is `filled`.
    Write {
        output: BudgetVec<u8>,
        /// The bytes the output holds when it is filled.
        total: usize,
        /// The NAL unit being copied.
        index: usize,
        /// The bytes of that unit's start code and payload copied so far.
        copied: usize,
        filled: bool,
    },
    /// Published: every later step reports completion.
    Complete,
    /// Failed: every later step returns the error.
    Failed(Error),
}

/// One NAL unit of the configuration, or the whole of one that is already Annex B.
struct OutputNal<'a> {
    payload: &'a [u8],
    /// Bytes of the start code written before the payload.
    prefix: usize,
    /// Whether the output holds the unit: it leaves out AVC sequence parameter set
    /// extensions.
    written: bool,
}

/// Writes the configuration of a [`NalPacketSession`](crate::compat::nal::NalPacketSession)
/// as Annex B extradata, as FFmpeg's `h264_mp4toannexb` and `hevc_mp4toannexb`
/// bitstream filters publish it when they are initialised.
pub struct NalPacketConfigWriter<'a> {
    config: &'a NalPacketConfiguration,
    length_prefixed: bool,
    maximum: usize,
    phase: Phase,
    rejected_array: Option<u8>,
}
impl std::fmt::Debug for NalPacketConfigWriter<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NalPacketConfigWriter")
            .field("codec", &self.config.codec())
            .field("source_bytes", &self.config.bytes().len())
            .field("maximum_output_bytes", &self.maximum)
            .field("failure", &self.failure())
            .field("rejected_array_type", &self.rejected_array)
            .finish_non_exhaustive()
    }
}
impl<'a> NalPacketConfigWriter<'a> {
    /// A writer for `configuration`, whose bytes are charged to `pool`; the output is
    /// charged to it too and holds at most `maximum_output_bytes`. Fails with
    /// [`Error::ForeignPool`] when `configuration` is charged to another pool.
    pub fn new(
        pool: &Budget,
        configuration: &'a NalPacketConfiguration,
        maximum_output_bytes: usize,
    ) -> Result<Self> {
        if !configuration.bytes().belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        Ok(Self {
            config: configuration,
            length_prefixed: configuration.width().is_some(),
            maximum: maximum_output_bytes,
            phase: Phase::Arrays { admitted: 0 },
            rejected_array: None,
        })
    }
    // Sizing and copying use the same checked view of the config record.
    #[inline(never)]
    fn nal(
        config: &NalPacketConfiguration,
        length_prefixed: bool,
        index: usize,
    ) -> Option<OutputNal<'_>> {
        if length_prefixed {
            config.config_nal(index).map(|n| OutputNal {
                payload: n.payload(),
                prefix: 4,
                written: n.kind != Some(AvcConfigArrayKind::SequenceExtension),
            })
        } else {
            (index == 0).then(|| OutputNal {
                payload: config.bytes().as_ref(),
                prefix: 0,
                written: true,
            })
        }
    }
    /// After [`step`](Self::step) refused an HEVC record for the type of one of
    /// its arrays: the record and the error, once. `None` for every other
    /// failure, before a failure and on later calls.
    pub fn take_rejection(&mut self) -> Option<NalPacketConfigRejection> {
        let error = self.failure()?;
        let declared_array_type = self.rejected_array.take()?;
        Some(NalPacketConfigRejection {
            source: self.config.bytes().clone(),
            error,
            declared_array_type,
            source_refusal: self.config.refusal(),
        })
    }
    /// Sizes the extradata, then copies it. Work is charged per array checked,
    /// NAL unit sized and byte copied.
    ///
    /// Fails with [`Error::Unsupported`] for an HEVC record that declares an array of a
    /// NAL unit type other than 32 to 34, 39 and 40, which
    /// [`take_rejection`](Self::take_rejection) then reports;
    /// [`Error::Limit`] when the extradata exceeds `maximum_output_bytes` or the pool's
    /// limit; [`Error::Cancelled`] when `cancel` is set. [`Error::Backpressure`] and
    /// [`Error::Allocation`] are retryable: the writer keeps its progress. Every other
    /// error is final and returned again by each later call.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<NalPacketConfigOutput>> {
        if let Phase::Failed(e) = self.phase {
            return Err(e);
        }
        let r = self.advance(work, cancel);
        if let Err(e) = r
            && !retryable(e)
        {
            self.phase = Phase::Failed(e);
        }
        r
    }
    fn failure(&self) -> Option<Error> {
        match self.phase {
            Phase::Failed(error) => Some(error),
            _ => None,
        }
    }
    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<NalPacketConfigOutput>> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            match &mut self.phase {
                Phase::Arrays { admitted } => match self.config.admit_hevc_arrays(admitted, work) {
                    Ok(true) => self.phase = Phase::Size { index: 0, total: 0 },
                    Ok(false) => return Ok(BuildStep::Yield),
                    Err(declared) => {
                        self.rejected_array = Some(declared);
                        return Err(Error::Unsupported(
                            "HEVC array type outside the decoder set",
                        ));
                    }
                },
                Phase::Size { index, total } => {
                    // A successful full sizing pass can use the validated extent.
                    // Keep the incremental walk for short work budgets and to
                    // report the first NAL that crosses the output limit.
                    if *index == 0
                        && let Some((len, charge)) = self.config.annex_b_configuration_extent()
                        && len <= self.maximum
                        && work.try_charge(charge)
                    {
                        self.phase = Phase::Reserve { total: len };
                        continue;
                    }
                    if !work.try_charge(1) {
                        return Ok(BuildStep::Yield);
                    }
                    if let Some(nal) = Self::nal(self.config, self.length_prefixed, *index) {
                        if nal.written {
                            let sum = total
                                .checked_add(nal.prefix)
                                .and_then(|v| v.checked_add(nal.payload.len()))
                                .ok_or(Error::Overflow)?;
                            check_limit(sum, self.maximum)?;
                            *total = sum;
                        }
                        *index += 1;
                    } else {
                        self.phase = Phase::Reserve { total: *total };
                    }
                }
                &mut Phase::Reserve { total } => {
                    if !work.try_charge(1) {
                        return Ok(BuildStep::Yield);
                    }
                    self.phase = Phase::Write {
                        output: start_annex_b_output(self.config.bytes().budget(), total)?,
                        total,
                        index: 0,
                        copied: 0,
                        filled: false,
                    };
                }
                Phase::Write {
                    output,
                    total,
                    index,
                    copied,
                    filled,
                } => {
                    if !*filled {
                        let (config, length_prefixed) = (self.config, self.length_prefixed);
                        if *index == 0 && *copied == 0 {
                            let entries = if length_prefixed {
                                config.config_nal_count()
                            } else {
                                1
                            };
                            let copies = (0..)
                                .map_while(|index| Self::nal(config, length_prefixed, index))
                                .filter(|nal| nal.written)
                                .map(|nal| Ok((nal.prefix, nal.payload)));
                            if copy_annex_b_whole(output, *total, entries, copies, work, cancel)? {
                                *filled = true;
                                continue;
                            }
                        }
                        let Some(nal) = Self::nal(config, length_prefixed, *index) else {
                            *filled = true;
                            continue;
                        };
                        if nal.written
                            && !copy_annex_b_segment(
                                nal.prefix,
                                nal.payload,
                                output,
                                copied,
                                work,
                                cancel,
                            )?
                        {
                            return Ok(BuildStep::Yield);
                        }
                        if !work.try_charge(1) {
                            return Ok(BuildStep::Yield);
                        }
                        *index += 1;
                        *copied = 0;
                        continue;
                    }
                    if !work.try_charge(1) {
                        return Ok(BuildStep::Yield);
                    }
                    // Freezing in place added 2,845 instructions with an empty vector and 2,446 with an optional slot on unconfigured AVC.
                    let (total, index) = (*total, *index);
                    let Phase::Write { output, .. } =
                        std::mem::replace(&mut self.phase, Phase::Complete)
                    else {
                        return Err(Error::Internal("packet configuration publication phase"));
                    };
                    return match output.freeze() {
                        Ok(bytes) => Ok(BuildStep::Ready(NalPacketConfigOutput {
                            bytes,
                            source: self.config.bytes().clone(),
                            source_refusal: self.config.refusal(),
                        })),
                        Err(refused) => {
                            self.phase = Phase::Write {
                                output: refused.value,
                                total,
                                index,
                                copied: 0,
                                filled: true,
                            };
                            Err(refused.error)
                        }
                    };
                }
                Phase::Complete => return Ok(BuildStep::Complete),
                &mut Phase::Failed(error) => return Err(error),
            }
        }
    }
}
