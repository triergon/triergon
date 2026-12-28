//! HEVC parameter-set helpers over the prefix readers of `triergon_framing::hevc`.

use super::Sps;
use triergon_core::Result;
use triergon_framing::hevc::read_sps_prefix;
pub(super) use triergon_framing::hevc::{PPS, SPS, VPS};
pub(super) use triergon_framing::hevc::{
    read_pps_ids, read_slice_prefix, read_sps_timing, read_vps_id,
};

pub(super) fn sps(payload: &[u8]) -> Result<(u8, Sps)> {
    let sps = read_sps_prefix(payload)?;
    Ok((
        sps.id,
        Sps {
            vps: Some(sps.vps_id),
            width: sps.width,
            height: sps.height,
            avc_timing: None,
        },
    ))
}
