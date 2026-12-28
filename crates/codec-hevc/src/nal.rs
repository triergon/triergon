//! NAL unit handling: Annex B byte stream splitting (Annex B.2), NAL unit header
//! (clause 7.3.1.2) and emulation prevention removal (clause 7.3.1.1).

use triergon_bitstream::runs;
use triergon_codec::{BudgetVec, Error};
use triergon_framing::nal as framing;

/// The decoder's view of a NAL unit header (clause 7.3.1.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NalHeader {
    pub(crate) nal_unit_type: u8,
    pub(crate) nuh_layer_id: u8,
    pub(crate) temporal_id: u8,
}

impl NalHeader {
    /// `None` for a truncated header, a set forbidden_zero_bit or a zero
    /// temporal_id_plus1.
    pub(crate) fn parse(b: &[u8]) -> Option<NalHeader> {
        match framing::NalHeader::parse(framing::Codec::Hevc, b).ok()? {
            framing::NalHeader::Hevc {
                nal_unit_type,
                layer_id,
                temporal_id_plus_one,
            } => Some(NalHeader {
                nal_unit_type,
                nuh_layer_id: layer_id,
                temporal_id: temporal_id_plus_one - 1,
            }),
            framing::NalHeader::Avc { .. } => None,
        }
    }
}

/// Remove emulation prevention bytes (clause 7.3.1.1) from `src` (a NAL unit including its
/// two header bytes) into `dst` (header bytes are dropped). `dst` is cleared first and
/// charged for the whole payload before it grows.
pub(crate) fn unescape_rbsp(src: &[u8], dst: &mut BudgetVec<u8>) -> Result<(), Error> {
    let ebsp = src.get(2..).unwrap_or(&[]);
    dst.clear();
    dst.try_reserve_exact(ebsp.len())?;
    for run in runs(ebsp) {
        dst.try_extend_from_slice(run)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rbsp_unescaping_removes_prevention_bytes() {
        let budget = triergon_codec::Budget::new(1 << 12).unwrap();
        let src = [0x40, 0x01, 0x00, 0x00, 0x03, 0x01, 0x00, 0x00, 0x03];
        let mut d = BudgetVec::new(&budget);
        unescape_rbsp(&src, &mut d).unwrap();
        assert_eq!(&d[..], &[0, 0, 1, 0, 0]);
    }
}
