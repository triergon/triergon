//! The two 16-bit field shapes of PAT and PMT sections (H.222.0 §2.4.4): a PID below three
//! reserved bits, and a 12-bit length below four. The reserved bits are ignored.
use crate::transport::pid::MASK;

pub(crate) const PAT_TABLE_ID: u8 = 0;
pub(crate) const PMT_TABLE_ID: u8 = 2;

/// The 13-bit PID of a two-byte field.
#[inline]
pub(crate) fn pid(field: [u8; 2]) -> u16 {
    u16::from_be_bytes(field) & MASK
}

/// The 12-bit length of a two-byte field, in bytes.
#[inline]
pub(crate) fn length(field: [u8; 2]) -> usize {
    usize::from(u16::from_be_bytes(field) & 0x0fff)
}

/// Decode the fixed facts of a PAT or PMT after its prefix and section numbers are checked.
#[inline]
pub(crate) fn section_header(data: &[u8], id: u8) -> super::SectionHeader {
    super::SectionHeader {
        table_id: id,
        extension: u16::from_be_bytes([data[3], data[4]]),
        version: (data[5] >> 1) & 31,
        current_next: data[5] & 1 != 0,
        section_number: data[6],
        last_section_number: data[7],
    }
}
