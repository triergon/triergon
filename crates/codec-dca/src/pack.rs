//! DTS core stream packings (ETSI TS 102 114 clause 5.3 sync word; 14-bit and
//! little-endian word orders as carried by raw `.dts`/`.cpt`/DTS-WAV payloads).
//!
//! Every packing is normalized to the canonical 16-bit big-endian bitstream before
//! parsing. Normalization reuses a caller-owned scratch buffer.

use triergon_codec::{BudgetVec, Error};

/// Word packing of a DTS core frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Packing {
    /// 16-bit words, big endian: sync `7F FE 80 01`.
    Be16,
    /// 16-bit words, little endian: sync `FE 7F 01 80`.
    Le16,
    /// 14 payload bits in 16-bit big-endian words: sync `1F FF E8 00 07 Fx`.
    Be14,
    /// 14 payload bits in 16-bit little-endian words: sync `FF 1F 00 E8 Fx 07`.
    Le14,
}

impl Packing {
    /// Detects the packing from the first bytes of a frame.
    pub fn detect(au: &[u8]) -> Option<Self> {
        if au.len() < 6 {
            return None;
        }
        match (au[0], au[1], au[2], au[3]) {
            (0x7F, 0xFE, 0x80, 0x01) => Some(Packing::Be16),
            (0xFE, 0x7F, 0x01, 0x80) => Some(Packing::Le16),
            (0x1F, 0xFF, 0xE8, 0x00) if au[4] == 0x07 && (au[5] & 0xF0) == 0xF0 => {
                Some(Packing::Be14)
            }
            (0xFF, 0x1F, 0x00, 0xE8) if (au[4] & 0xF0) == 0xF0 && au[5] == 0x07 => {
                Some(Packing::Le14)
            }
            _ => None,
        }
    }

    /// True for the 14-bit packings.
    pub fn is_14bit(self) -> bool {
        matches!(self, Packing::Be14 | Packing::Le14)
    }
}

/// Borrows canonical input directly. Other DTS packings reuse budgeted scratch.
pub(crate) fn normalize<'a>(
    au: &'a [u8],
    packing: Packing,
    scratch: &'a mut BudgetVec<u8>,
) -> Result<&'a [u8], Error> {
    if packing == Packing::Be16 {
        return Ok(au);
    }
    let words = au.as_chunks::<2>().0;
    let packed = packing.is_14bit();
    // Four words lose one byte of padding; partial output bytes are discarded.
    let len = if packed {
        2 * words.len() - words.len().div_ceil(4)
    } else {
        2 * words.len()
    };
    if scratch.len() < len {
        scratch.try_resize(len, 0)?;
    }
    let out = &mut scratch[..len];
    if !packed {
        for (dst, &[lo, hi]) in out.as_chunks_mut::<2>().0.iter_mut().zip(words) {
            *dst = [hi, lo];
        }
    } else {
        let little_endian = packing == Packing::Le14;
        let mut acc = 0u32;
        let mut nbits = 0u32;
        let mut n = 0;
        for &word in words {
            let word = if little_endian {
                u16::from_le_bytes(word)
            } else {
                u16::from_be_bytes(word)
            };
            acc = (acc << 14) | u32::from(word & 0x3fff);
            nbits += 14;
            while nbits >= 8 {
                nbits -= 8;
                out[n] = (acc >> nbits) as u8;
                n += 1;
            }
            acc &= (1 << nbits) - 1;
        }
    }
    Ok(out)
}
