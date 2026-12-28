//! DTS-HD program signalling required for a seek entry.
mod xll;
pub(super) use xll::XllEntryProbe;

use super::Packet;
use triergon_core::{Error, Result};

const UNSUPPORTED: Error = Error::Unsupported("MPEG-TS DTS-HD seek recovery layout");

/// The framer already checked the extension header CRC and complete extent.
/// Refuse other layouts rather than treating a core HFLAG as extension proof.
pub(super) fn entry(packet: &Packet) -> Result<Option<XllEntryProbe>> {
    let descriptor = packet
        .track_info()
        .stream()
        .dvb_dts_hd()?
        .ok_or(UNSUPPORTED)?;
    if descriptor.extensions[1..].iter().any(Option::is_some) {
        return Err(UNSUPPORTED);
    }
    let mut assets = descriptor.extensions[0].ok_or(UNSUPPORTED)?.assets();
    // Annex G.3.1 maps DVB asset_construction to Table E-2: 17 is XLL
    // without a core; 14 is a separate core plus XLL. Other constructions
    // require different component recovery proofs.
    let core = descriptor.core.is_some();
    let construction = if core { 14 } else { 17 };
    if assets
        .next()
        .is_none_or(|asset| asset.construction != construction)
        || assets.next().is_some()
    {
        return Err(UNSUPPORTED);
    }
    let bytes = packet.bytes().as_ref();
    if core {
        let mut core_assets = descriptor.core.ok_or(UNSUPPORTED)?.assets();
        if core_assets
            .next()
            .is_none_or(|asset| asset.construction != 1)
            || core_assets.next().is_some()
        {
            return Err(UNSUPPORTED);
        }
    }
    XllEntryProbe::new(bytes, core).map_err(|error| {
        if error == xll::UNSUPPORTED {
            UNSUPPORTED
        } else {
            error
        }
    })
}
