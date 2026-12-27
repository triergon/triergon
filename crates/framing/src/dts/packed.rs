//! The payload of a DTS record stored in a known packing. Every source bit is kept;
//! the zero bits that pad the payload to whole bytes are marked as not coming from the
//! source.
use super::{DtsPackedBitLocation, DtsPacking, DtsSourceIdentity};
use crate::{BuildStep, check_limit, freeze_whole, retryable};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, BudgetVec, Bytes, Error, Result, WorkBudget};

/// The bounds a [`DtsPackedPayloadJob`] enforces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtsPackedLimits {
    /// Largest record accepted, in bytes.
    pub maximum_source_bytes: usize,
    /// Largest unpacked payload accepted, in bytes: its bits rounded up to
    /// whole bytes.
    pub maximum_storage_bytes: usize,
}

/// The payload bits of one record, unpacked into bytes in bitstream order, with
/// the record as it was stored. Every source bit is kept. When the payload is
/// not a whole number of bytes, the last storage byte ends in zero bits that are
/// not source bits; `valid_bits()` counts the bits that are.
#[derive(Clone, Debug)]
pub struct DtsPackedPayload {
    raw: Bytes,
    storage: Bytes,
    identity: DtsSourceIdentity,
    packing: DtsPacking,
    valid_bits: usize,
}
impl DtsPackedPayload {
    /// The record exactly as it was given, in its packing.
    pub fn source_bytes(&self) -> &Bytes {
        &self.raw
    }
    /// The payload in bitstream order, most significant bit first:
    /// `valid_bits()` rounded up to whole bytes. For
    /// [`DtsPacking::CanonicalBe`] these are the source bytes themselves,
    /// shared.
    pub fn storage_bytes(&self) -> &Bytes {
        &self.storage
    }
    /// Where the record came from, as the caller stated it.
    pub const fn identity(&self) -> DtsSourceIdentity {
        self.identity
    }
    /// The packing the record is stored in.
    pub const fn packing(&self) -> DtsPacking {
        self.packing
    }
    /// The payload's whole bytes, without a last byte that padding completes.
    pub(crate) fn whole_bytes(&self) -> &[u8] {
        &self.storage.as_ref()[..self.valid_bits / 8]
    }
    /// Number of payload bits in `storage_bytes()`, counted from its first bit.
    pub const fn valid_bits(&self) -> usize {
        self.valid_bits
    }
    /// Number of zero bits after the payload in the last storage byte: 0, 2, 4
    /// or 6. They are not source bits.
    pub fn alignment_zero_bits(&self) -> u8 {
        ((8 - self.valid_bits % 8) % 8) as u8
    }
    /// Where payload bit `position`, counted from zero in bitstream order, lies in the
    /// source. Fails with `Invalid` when `position` is not below `valid_bits()`.
    pub fn source_bit(&self, position: usize) -> Result<DtsPackedBitLocation> {
        if position >= self.valid_bits {
            return Err(Error::Invalid("DTS non-source alignment bit"));
        }
        self.packing.locate_bit(self.identity, position)
    }
    /// Payload bit `position`, counted from zero in bitstream order: 0 or 1. Fails with
    /// `Invalid` when `position` is not below `valid_bits()`.
    pub fn bit(&self, position: usize) -> Result<u8> {
        if position >= self.valid_bits {
            return Err(Error::Invalid("DTS non-source alignment bit"));
        }
        Ok((self.storage.as_ref()[position / 8] >> (7 - position % 8)) & 1)
    }
    /// The two bits above the payload in source word `index`, counted from zero, for
    /// the 14-bit packings: 0 to 3. `None` for [`DtsPacking::Words16Le`], whose words
    /// are all payload. Fails with `Invalid` for [`DtsPacking::CanonicalBe`], which has
    /// no words, and when the record has no word `index`.
    pub fn unused_word_high_bits(&self, index: usize) -> Result<Option<u8>> {
        if self.packing == DtsPacking::CanonicalBe {
            return Err(Error::Invalid("canonical byte stream has no storage words"));
        }
        let at = index.checked_mul(2).ok_or(Error::Overflow)?;
        let end = at.checked_add(2).ok_or(Error::Overflow)?;
        let pair = self
            .raw
            .get(at..end)
            .ok_or(Error::Invalid("DTS source word index"))?;
        let word = self.packing.word_order().word([pair[0], pair[1]]);
        Ok(match self.packing {
            DtsPacking::Words14(_) => Some((word >> 14) as u8),
            DtsPacking::Words16Le | DtsPacking::CanonicalBe => None,
        })
    }
}

/// Payload bits of a record of words, moved one at a time from the current source word
/// into the current output byte.
#[derive(Default)]
struct Bits {
    /// Payload bits taken so far.
    position: usize,
    next_word: usize,
    word: u16,
    word_bits: u8,
    partial: u8,
    partial_bits: u8,
}

enum Phase {
    Reserve,
    Bits,
    Byte,
    Freeze,
}

enum State {
    Unpacking {
        output: BudgetVec<u8>,
        bits: Bits,
        phase: Phase,
        raw: Bytes,
    },
    Ready(DtsPackedPayload),
    Complete,
    Failed(Error),
}

/// Unpacks one complete record the caller owns, stored in a known
/// [`DtsPacking`], into a [`DtsPackedPayload`], step by step. A canonical record
/// is returned as it is, sharing its bytes. A record of words is unpacked bit by
/// bit into storage allocated once, at its final size, before the first bit is
/// written.
///
/// Every payload bit and every storage byte costs one unit of work; allocating,
/// completing and returning the storage cost a few more. After `Backpressure`
/// or `Allocation` the job keeps its record and progress and may be stepped
/// again; any other error is returned again by every later step.
pub struct DtsPackedPayloadJob {
    identity: DtsSourceIdentity,
    packing: DtsPacking,
    valid_bits: usize,
    state: State,
}
impl std::fmt::Debug for DtsPackedPayloadJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (position, failure) = match &self.state {
            State::Unpacking { bits, .. } => (bits.position, None),
            State::Ready(_) | State::Complete => (self.valid_bits, None),
            State::Failed(error) => (0, Some(*error)),
        };
        f.debug_struct("DtsPackedPayloadJob")
            .field("identity", &self.identity)
            .field("packing", &self.packing)
            .field("valid_bits", &self.valid_bits)
            .field("position", &position)
            .field("failure", &failure)
            .finish_non_exhaustive()
    }
}
impl DtsPackedPayloadJob {
    /// A job for `raw`, a record of whole storage units of `packing` that
    /// `identity` locates. `raw` must be charged to `pool`, and the unpacked
    /// storage is charged to it.
    ///
    /// Fails with `ForeignPool` when `raw` is charged to another pool; `Truncated` when
    /// a record of words has an odd number of bytes; `Limit` when the record or its
    /// unpacked storage exceeds `limits`, and, for a record of words, when the pool's
    /// limit cannot hold the record and the storage together; `Overflow` when the
    /// record ends beyond offset `u64::MAX`.
    pub fn new(
        pool: &Budget,
        identity: DtsSourceIdentity,
        raw: Bytes,
        packing: DtsPacking,
        limits: DtsPackedLimits,
    ) -> Result<Self> {
        if !raw.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        check_limit(raw.len(), limits.maximum_source_bytes)?;
        let valid_bits = packing.payload_bits(raw.len())?;
        let storage_bytes = valid_bits.div_ceil(8);
        check_limit(storage_bytes, limits.maximum_storage_bytes)?;
        identity
            .offset
            .checked_add(u64::try_from(raw.len()).map_err(|_| Error::Overflow)?)
            .ok_or(Error::Overflow)?;
        let state = if packing == DtsPacking::CanonicalBe {
            State::Ready(DtsPackedPayload {
                storage: raw.clone(),
                raw,
                identity,
                packing,
                valid_bits,
            })
        } else {
            let minimum = raw
                .retained_storage_bytes()
                .checked_add(storage_bytes)
                .and_then(|v| v.checked_add(Bytes::owner_overhead_bytes()))
                .and_then(|v| v.checked_add(Budget::control_storage_bytes()))
                .ok_or(Error::Overflow)?;
            check_limit(minimum, pool.limit())?;
            State::Unpacking {
                output: BudgetVec::new(pool),
                bits: Bits::default(),
                phase: Phase::Reserve,
                raw,
            }
        };
        Ok(Self {
            identity,
            packing,
            valid_bits,
            state,
        })
    }
    /// Advances the job by at most the work left in `work`. `Ready` carries the
    /// payload once; subsequent steps report `Complete`.
    ///
    /// Fails with `Cancelled` when `cancel` is set; `Backpressure` or `Allocation` when
    /// the storage cannot be allocated: after these two, and only these, `step` may be
    /// called again.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<DtsPackedPayload>> {
        if let State::Failed(error) = self.state {
            return Err(error);
        }
        let result = self.advance(work, cancel);
        if let Err(error) = result
            && !retryable(error)
        {
            self.state = State::Failed(error);
        }
        result
    }

    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<DtsPackedPayload>> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let (output, bits, phase, raw) = match &mut self.state {
                State::Unpacking {
                    output,
                    bits,
                    phase,
                    raw,
                } => (output, bits, phase, raw),
                State::Ready(payload) => {
                    if !work.try_charge(1) {
                        return Ok(BuildStep::Yield);
                    }
                    let payload = payload.clone();
                    self.state = State::Complete;
                    return Ok(BuildStep::Ready(payload));
                }
                State::Complete => return Ok(BuildStep::Complete),
                &mut State::Failed(error) => return Err(error),
            };
            if !work.try_charge(1) {
                return Ok(BuildStep::Yield);
            }
            match phase {
                Phase::Reserve => {
                    output.try_reserve_exact(self.valid_bits.div_ceil(8))?;
                    *phase = Phase::Bits;
                }
                Phase::Bits if bits.position == self.valid_bits => {
                    *phase = if bits.partial_bits == 0 {
                        Phase::Freeze
                    } else {
                        bits.partial <<= 8 - bits.partial_bits;
                        Phase::Byte
                    };
                }
                Phase::Bits => {
                    if bits.word_bits == 0 {
                        let end = bits.next_word + 2;
                        let pair = raw.get(bits.next_word..end).ok_or(Error::Truncated)?;
                        bits.word_bits = self.packing.word_payload_bits() as u8;
                        bits.word = self.packing.word_order().word([pair[0], pair[1]])
                            << (16 - bits.word_bits);
                        bits.next_word = end;
                    }
                    bits.partial = (bits.partial << 1) | (bits.word >> 15) as u8;
                    bits.word <<= 1;
                    bits.word_bits -= 1;
                    bits.partial_bits += 1;
                    bits.position += 1;
                    if bits.partial_bits == 8 {
                        *phase = Phase::Byte;
                    }
                }
                Phase::Byte => {
                    output.extend_reserved(std::slice::from_ref(&bits.partial))?;
                    bits.partial = 0;
                    bits.partial_bits = 0;
                    *phase = Phase::Bits;
                }
                Phase::Freeze => {
                    debug_assert_eq!(output.len(), self.valid_bits.div_ceil(8));
                    let storage = freeze_whole(output)?;
                    self.state = State::Ready(DtsPackedPayload {
                        raw: raw.clone(),
                        storage,
                        identity: self.identity,
                        packing: self.packing,
                        valid_bits: self.valid_bits,
                    });
                }
            }
        }
    }
}
