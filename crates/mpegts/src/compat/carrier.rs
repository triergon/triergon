//! Carriers kept with the context the source reported them in, and the checks that a packet or
//! a section says what its carriers' bytes say.
use super::check_cancel;
use super::pes::SourceContext;
use crate::psi::Section;
use crate::transport::{TransportInspection, TransportInspector, TransportPacket};
use crate::{AssemblyStep, PacketFormat};
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Bytes, Error, Result, SourceId, SourceLocation, WorkBudget};

/// One transport packet of the source and the context it was reported in.
#[derive(Clone, Debug)]
pub(crate) struct ObservedCarrier {
    pub(crate) packet: TransportPacket,
    pub(crate) context: SourceContext,
}

/// Decodes `packet`'s own bytes again and returns the result when `packet` agrees with it.
///
/// Fails with `ForeignPool` when the bytes are not charged to `budget`, with `Invalid` when
/// they are not a carrier of `format` or say something else, and with `Unsupported` when the
/// payload is damaged or scrambled.
pub(crate) fn confirm_packet(
    packet: &TransportPacket,
    source: SourceId,
    format: PacketFormat,
    budget: &Budget,
    work: &mut WorkBudget,
    cancel: &AtomicBool,
) -> Result<TransportPacket> {
    let location = SourceLocation {
        source,
        offset: packet.source_offset,
    };
    let mut inspector = TransportInspector::new(packet.source.clone(), format, location, budget)
        .map_err(|refused| refused.error)?;
    let actual = match inspector.poll(work, cancel)? {
        AssemblyStep::Output(TransportInspection::Accepted(actual)) => actual,
        AssemblyStep::Output(TransportInspection::Rejected(_)) => {
            return Err(Error::Invalid("accepted carrier is malformed"));
        }
        _ => return Err(Error::Internal("carrier check outran its reserved work")),
    };
    if packet.source_id != Some(source)
        || packet.pid != actual.pid
        || packet.payload_unit_start != actual.payload_unit_start
        || packet.continuity_counter != actual.continuity_counter
        || packet.scrambling != actual.scrambling
        || packet.transport_error != actual.transport_error
        || packet.payload_source_offset != actual.payload_source_offset
        || packet.prefix.as_deref() != actual.prefix.as_deref()
        || packet.payload.as_deref() != actual.payload.as_deref()
    {
        return Err(Error::Invalid("carrier differs from its own bytes"));
    }
    if actual.transport_error || actual.scrambling != 0 {
        return Err(Error::Unsupported("damaged or scrambled carrier"));
    }
    Ok(actual)
}

/// Checks that `section` is the payload bytes its source ranges name in `carriers`, in source
/// order. `holds` sees each carrier that holds a part of it once.
pub(crate) fn confirm_section(
    section: &Section,
    carriers: &[ObservedCarrier],
    cancel: &AtomicBool,
    mut holds: impl FnMut(&ObservedCarrier) -> Result<()>,
) -> Result<()> {
    let bytes = section.bytes().as_ref();
    let mut index = 0;
    let mut held = None;
    let mut covered = 0;
    let mut end = 0;
    for range in section.source_ranges() {
        if range.bytes == 0 || range.offset < end {
            return Err(Error::Invalid("section source ranges are out of order"));
        }
        end = range.end()?;
        let carrier = loop {
            check_cancel(cancel)?;
            let carrier = carriers
                .get(index)
                .ok_or(Error::Invalid("section source range has no carrier"))?;
            let packet = &carrier.packet;
            if packet.source_offset + packet.source.len() as u64 > range.offset {
                break carrier;
            }
            index += 1;
        };
        let packet = &carrier.packet;
        let payload = packet.payload.as_ref().map_or(&[][..], Bytes::as_ref);
        let part = range
            .offset
            .checked_sub(packet.payload_source_offset)
            .and_then(|start| usize::try_from(start).ok())
            .and_then(|start| payload.get(start..start.checked_add(range.bytes)?))
            .filter(|_| packet.pid == section.pid() && packet.source_id == Some(range.entity))
            .filter(|part| bytes[covered..].starts_with(part))
            .ok_or(Error::Invalid("section differs from its carrier's payload"))?;
        covered += part.len();
        if held != Some(index) {
            holds(carrier)?;
            held = Some(index);
        }
    }
    if covered == 0 || covered != bytes.len() {
        return Err(Error::Invalid("section source ranges do not cover it"));
    }
    Ok(())
}
