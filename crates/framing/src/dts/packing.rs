//! How a DTS stream stores its bits (ETSI TS 102 114 V1.2.1 §5.3, V1.6.1 §3.4, §5.3).
use super::DtsSourceIdentity;
use super::core_frame::CORE_SYNC;
use triergon_core::{Error, Result};

/// Byte order of the 16-bit words that carry 14-bit DTS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtsWordOrder {
    /// The first byte of a word is its high byte.
    BigEndian,
    /// The first byte of a word is its low byte.
    LittleEndian,
}

impl DtsWordOrder {
    pub(crate) fn word(self, pair: [u8; 2]) -> u16 {
        match self {
            Self::BigEndian => u16::from_be_bytes(pair),
            Self::LittleEndian => u16::from_le_bytes(pair),
        }
    }

    /// The byte of a stored word that holds its bit `bit`, counted from the lowest.
    const fn word_bit_byte(self, bit: usize) -> usize {
        match self {
            Self::BigEndian => 1 - bit / 8,
            Self::LittleEndian => bit / 8,
        }
    }
}

/// How the bits of a DTS stream are stored in its bytes (ETSI TS 102 114 §3.4/5.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtsPacking {
    /// The bitstream as specified: bytes in order, most significant bit first.
    CanonicalBe,
    /// 16-bit words stored low byte first: the canonical bytes swapped in pairs.
    Words16Le,
    /// 14 payload bits in the low bits of each 16-bit word.
    Words14(DtsWordOrder),
}
impl DtsPacking {
    pub(super) const fn source_unit_bytes(self) -> usize {
        if matches!(self, Self::CanonicalBe) {
            1
        } else {
            2
        }
    }
    pub(super) const fn word_payload_bits(self) -> usize {
        match self {
            Self::CanonicalBe => 8,
            Self::Words16Le => 16,
            Self::Words14(_) => 14,
        }
    }
    pub(super) const fn word_order(self) -> DtsWordOrder {
        match self {
            Self::Words14(order) => order,
            Self::Words16Le => DtsWordOrder::LittleEndian,
            Self::CanonicalBe => DtsWordOrder::BigEndian,
        }
    }
    /// Number of payload bits in `source_bytes` bytes stored this way. Fails with
    /// `Truncated` when `source_bytes` is not a whole number of storage units,
    /// `Overflow` when the count does not fit `usize`.
    pub fn payload_bits(self, source_bytes: usize) -> Result<usize> {
        if !source_bytes.is_multiple_of(self.source_unit_bytes()) {
            return Err(Error::Truncated);
        }
        (source_bytes / self.source_unit_bytes())
            .checked_mul(self.word_payload_bits())
            .ok_or(Error::Overflow)
    }
    pub(crate) fn bit(self, source: &[u8], position: usize) -> Result<u8> {
        if matches!(self, Self::CanonicalBe) {
            let byte = *source.get(position / 8).ok_or(Error::Truncated)?;
            return Ok((byte >> (7 - position % 8)) & 1);
        }
        let width = self.word_payload_bits();
        let at = (position / width).checked_mul(2).ok_or(Error::Overflow)?;
        let pair = source
            .get(at..at.checked_add(2).ok_or(Error::Overflow)?)
            .ok_or(Error::Truncated)?;
        let value = self.word_order().word([pair[0], pair[1]]);
        Ok(((value >> (width - 1 - position % width)) & 1) as u8)
    }
    /// The packing in which `prefix` begins with the core sync word
    /// `0x7FFE8001`. The probe allocates nothing and reads at most four bytes,
    /// six for the 14-bit packings. The two unused high bits of a 14-bit word are
    /// not examined and stay in the source.
    ///
    /// Fails with `Truncated` when `prefix` has fewer than four bytes, or matches the
    /// start of a 14-bit sync word and ends before its sixth byte; `Invalid` when it
    /// begins with the sync word in no packing.
    pub fn detect(prefix: &[u8]) -> Result<Self> {
        if prefix.len() < 4 {
            return Err(Error::Truncated);
        }
        for packing in [
            Self::CanonicalBe,
            Self::Words16Le,
            Self::Words14(DtsWordOrder::BigEndian),
            Self::Words14(DtsWordOrder::LittleEndian),
        ] {
            let need = if matches!(packing, Self::Words14(_)) {
                6
            } else {
                4
            };
            let available = prefix.len().min(need);
            let complete = available / packing.source_unit_bytes() * packing.source_unit_bytes();
            let bits = packing.payload_bits(complete)?.min(32);
            let mut value = 0_u32;
            for bit in 0..bits {
                value = (value << 1) | u32::from(packing.bit(prefix, bit)?);
            }
            if bits == 32 && value == CORE_SYNC {
                return Ok(packing);
            }
            if bits < 32 && value == (CORE_SYNC >> (32 - bits)) {
                return Err(Error::Truncated);
            }
        }
        Err(Error::Invalid("DTS source sync packing"))
    }
    pub(super) fn locate_bit(
        self,
        identity: DtsSourceIdentity,
        position: usize,
    ) -> Result<DtsPackedBitLocation> {
        let (index, msb0) = if matches!(self, Self::CanonicalBe) {
            (position / 8, (position % 8) as u8)
        } else {
            let width = self.word_payload_bits();
            let word_bit = width - 1 - position % width;
            let byte = self.word_order().word_bit_byte(word_bit);
            (
                (position / width)
                    .checked_mul(2)
                    .and_then(|at| at.checked_add(byte))
                    .ok_or(Error::Overflow)?,
                (7 - word_bit % 8) as u8,
            )
        };
        Ok(DtsPackedBitLocation {
            source: identity.source,
            generation: identity.generation,
            offset: identity
                .offset
                .checked_add(u64::try_from(index).map_err(|_| Error::Overflow)?)
                .ok_or(Error::Overflow)?,
            msb0_bit: msb0,
        })
    }
    /// The core sync of a frame that starts at `source`: 38 payload bits, `SYNC`, `FTYPE`
    /// and `SHORT`.
    pub(super) fn frame_sync(self, source: [u8; 6]) -> Option<FrameSync> {
        let width = if matches!(self, Self::Words14(_)) {
            14
        } else {
            16
        };
        let [a, b, c, d, e, f] = source;
        let bits = [[a, b], [c, d], [e, f]].into_iter().fold(0, |bits, pair| {
            (bits << width) | (u64::from(self.word_order().word(pair)) & ((1 << width) - 1))
        }) >> (3 * width - 38);
        if bits >> 6 != u64::from(CORE_SYNC) {
            return None;
        }
        match bits & 63 {
            63 => Some(FrameSync::Normal),
            0..=30 => Some(FrameSync::Termination),
            _ => None,
        }
    }
    /// The first payload bits of `source` as canonical bytes, at most the 120 of the
    /// longest core header, and how many there are.
    pub(crate) fn header_bits(self, source: &[u8]) -> Result<([u8; 15], usize)> {
        let available = self.payload_bits(source.len())?.min(120);
        let mut header = [0_u8; 15];
        for bit in 0..available {
            header[bit / 8] |= self.bit(source, bit)? << (7 - bit % 8);
        }
        Ok((header, available))
    }
}

/// The two frame types a core sync can start.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FrameSync {
    /// `FTYPE` 1 with `SHORT` 31.
    Normal,
    /// `FTYPE` 0 with `SHORT` 0 to 30.
    Termination,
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
