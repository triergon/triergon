//! The payload of 14-bit DTS words, the low 14 bits of each 16-bit word (ETSI
//! TS 102 114 V1.2.1 §5.3), in a byte order the caller names. No length is derived
//! from `FSIZE`.
use super::packed::{Tail, UnpackJob};
use super::{DtsPacking, DtsSourceIdentity};
use crate::{BuildStep, check_limit};
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Bytes, Error, Result, WorkBudget};

/// Byte order of the 16-bit words that carry 14-bit DTS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtsWordOrder {
    /// The first byte of a word is its high byte.
    BigEndian,
    /// The first byte of a word is its low byte.
    LittleEndian,
}

impl DtsWordOrder {
    pub(super) fn word(self, pair: [u8; 2]) -> u16 {
        match self {
            Self::BigEndian => u16::from_be_bytes(pair),
            Self::LittleEndian => u16::from_le_bytes(pair),
        }
    }

    pub(super) const fn word_bit_byte(self, bit: usize) -> usize {
        match self {
            Self::BigEndian => 1 - bit / 8,
            Self::LittleEndian => bit / 8,
        }
    }
}

/// The bounds a [`Dts14BitUnpacker`] enforces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtsPackingLimits {
    /// Largest record accepted, in bytes.
    pub maximum_source_bytes: usize,
    /// Largest canonical output accepted, in bytes: 14 bits per source word,
    /// rounded down to whole bytes.
    pub maximum_output_bytes: usize,
}

/// The place in the packed source of one payload bit. `offset` is a byte offset
/// in the source as it was stored, not in the unpacked canonical bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtsPackedBitLocation {
    /// The source the record was read from.
    pub source: triergon_core::SourceId,
    /// The generation of the input the record was read from.
    pub generation: u64,
    /// Offset in the source of the byte that holds the bit.
    pub offset: u64,
    /// Position of the bit in that byte: 0 for the most significant bit to 7 for
    /// the least.
    pub msb0_bit: u8,
}

/// The payload of one record of 14-bit words: the low 14 bits of every word,
/// joined most significant bit first. The record is not necessarily a complete
/// DTS frame. The canonical bytes are whole bytes only; the 0 to 6 payload bits
/// left over are kept apart, right-aligned, so no payload bit is discarded and
/// no partial byte is filled with invented bits.
#[derive(Clone, Debug)]
pub struct Dts14BitPayload {
    source: Bytes,
    canonical: Bytes,
    identity: DtsSourceIdentity,
    order: DtsWordOrder,
    payload_bits: usize,
    residual_bits: u8,
    residual_value: u8,
}

impl Dts14BitPayload {
    /// The packed record exactly as it was given.
    pub fn source_bytes(&self) -> &Bytes {
        &self.source
    }
    /// The whole bytes of the payload in bitstream order: `payload_bits() / 8`
    /// of them.
    pub fn canonical_bytes(&self) -> &Bytes {
        &self.canonical
    }
    /// Where the record came from, as the caller stated it.
    pub const fn identity(&self) -> DtsSourceIdentity {
        self.identity
    }
    /// The byte order the record's words were read in.
    pub const fn word_order(&self) -> DtsWordOrder {
        self.order
    }
    /// Number of payload bits: 14 for every source word.
    pub const fn payload_bits(&self) -> usize {
        self.payload_bits
    }
    /// Number of payload bits after the last whole byte: `payload_bits() % 8`,
    /// which is 0, 2, 4 or 6.
    pub const fn residual_bits(&self) -> u8 {
        self.residual_bits
    }
    /// The last `residual_bits()` payload bits, right-aligned; 0 when there are
    /// none.
    pub const fn residual_value(&self) -> u8 {
        self.residual_value
    }
    /// The two bits above the payload in source word `word`, counted from zero: 0 to 3.
    /// Fails with `Invalid` when the record has no word `word`.
    pub fn unused_high_bits(&self, word: usize) -> Result<u8> {
        let at = word.checked_mul(2).ok_or(Error::Overflow)?;
        let end = at.checked_add(2).ok_or(Error::Overflow)?;
        let pair = self
            .source
            .as_ref()
            .get(at..end)
            .ok_or(Error::Invalid("DTS packed word index"))?;
        u8::try_from(self.order.word([pair[0], pair[1]]) >> 14).map_err(|_| Error::Overflow)
    }
    /// Where payload bit `bit`, counted from zero in bitstream order, lies in the
    /// packed source. Fails with `Invalid` when `bit` is not below `payload_bits()`.
    pub fn payload_bit_source(&self, bit: usize) -> Result<DtsPackedBitLocation> {
        if bit >= self.payload_bits {
            return Err(Error::Invalid("DTS packed payload bit index"));
        }
        let word_bit = 13 - bit % 14;
        let byte = self.order.word_bit_byte(word_bit);
        let index = (bit / 14)
            .checked_mul(2)
            .and_then(|at| at.checked_add(byte))
            .ok_or(Error::Overflow)?;
        let offset = self
            .identity
            .offset
            .checked_add(u64::try_from(index).map_err(|_| Error::Overflow)?)
            .ok_or(Error::Overflow)?;
        Ok(DtsPackedBitLocation {
            source: self.identity.source,
            generation: self.identity.generation,
            offset,
            msb0_bit: u8::try_from(7 - word_bit % 8).map_err(|_| Error::Overflow)?,
        })
    }
}

/// Unpacks one complete record of 14-bit DTS words that the caller owns
/// (ETSI TS 102 114 V1.2.1 §5.3) into canonical bytes, step by step, in either
/// byte order. The unpacker does not look for a sync word or a frame boundary.
///
/// The output is allocated once, at its final size, before the first bit is
/// written. Every payload bit and every output byte costs one unit of work;
/// allocating, completing and returning the output cost a few more. After
/// `Backpressure` or `Allocation` the unpacker keeps its record and progress
/// and may be stepped again; any other error is returned again by every later
/// step.
pub struct Dts14BitUnpacker {
    identity: DtsSourceIdentity,
    order: DtsWordOrder,
    payload_bits: usize,
    unpack: UnpackJob,
}

impl std::fmt::Debug for Dts14BitUnpacker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dts14BitUnpacker")
            .field("identity", &self.identity)
            .field("order", &self.order)
            .field("payload_bits", &self.payload_bits)
            .field("position", &self.unpack.position())
            .field("failure", &self.unpack.failure())
            .finish_non_exhaustive()
    }
}

impl Dts14BitUnpacker {
    /// An unpacker of `source`, a record of whole 16-bit words in byte order
    /// `order` that `identity` locates. `source` must be charged to `pool`, and
    /// the output is charged to it.
    ///
    /// Fails with `ForeignPool` when `source` is charged to another pool; `Truncated`
    /// for an odd number of bytes; `Limit` when the record or its output exceeds
    /// `limits`, and when the pool's limit cannot hold the record and the output
    /// together; `Overflow` when the record ends beyond offset `u64::MAX`.
    pub fn new(
        pool: &Budget,
        identity: DtsSourceIdentity,
        source: Bytes,
        order: DtsWordOrder,
        limits: DtsPackingLimits,
    ) -> Result<Self> {
        if !source.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        check_limit(source.len(), limits.maximum_source_bytes)?;
        let packing = DtsPacking::Words14(order);
        let payload_bits = packing.payload_bits(source.len())?;
        let output_bytes = payload_bits / 8;
        check_limit(output_bytes, limits.maximum_output_bytes)?;
        let unpack = UnpackJob::new(
            pool,
            source,
            identity.offset,
            packing,
            payload_bits,
            output_bytes,
            Tail::Residual,
        )?;
        Ok(Self {
            identity,
            order,
            payload_bits,
            unpack,
        })
    }

    /// Advances the unpacking by at most the work left in `work`. `Ready`
    /// carries the payload once; subsequent steps report `Complete`.
    ///
    /// Fails with `Cancelled` when `cancel` is set; `Backpressure` or `Allocation` when
    /// the output cannot be allocated: after these two, and only these, `step` may be
    /// called again.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<Dts14BitPayload>> {
        let complete = self.unpack.complete();
        Ok(match self.poll(work, cancel)? {
            Some(payload) => BuildStep::Ready(payload),
            None if complete => BuildStep::Complete,
            None => BuildStep::Yield,
        })
    }

    /// The payload once it is complete, `None` while the work runs out; the unpacker is
    /// not polled again after it returned the payload. Fails as [`step`](Self::step)
    /// does.
    pub(super) fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<Dts14BitPayload>> {
        Ok(self
            .unpack
            .poll(work, cancel)?
            .map(|output| Dts14BitPayload {
                source: output.source,
                canonical: output.storage,
                identity: self.identity,
                order: self.order,
                payload_bits: self.payload_bits,
                residual_bits: output.residual_bits,
                residual_value: output.residual_value,
            }))
    }
}
