//! Helpers the test modules share.

use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Bytes, Result, SourceId, WorkBudget};
use triergon_mpegts::compat::pes::{DemuxObserver, RegisteredCarriage};
use triergon_mpegts::transport::{TransportPacket, parse_transport};
use triergon_mpegts::{AssemblyStep, PacketFormat, ParseLimits, SourceEpochs};

/// The CRC-32 of H.222.0 Annex A over `data`, by polynomial long division rather than the
/// production CRC's table update.
pub fn crc(data: &[u8]) -> u32 {
    let mut value = 0xffff_ffff_u64;
    for byte in data {
        value = (value << 8) ^ (u64::from(*byte) << 32);
        for shift in (0..8).rev() {
            if value & (1_u64 << (32 + shift)) != 0 {
                value ^= 0x1_04c1_1db7_u64 << shift;
            }
        }
    }
    value as u32
}

/// Context for an ordered carrier in a fixture with a fixed source epoch.
pub fn context(ordinal: u64, epochs: SourceEpochs) -> triergon_mpegts::compat::pes::SourceContext {
    triergon_mpegts::compat::pes::SourceContext {
        source_event_ordinal: ordinal,
        epochs,
        byte_run_epoch: None,
    }
}

/// Scope used by the AVC fixture's ordinary and fault-aware observers.
pub fn avc_scope(epochs: SourceEpochs) -> triergon_mpegts::compat::pes::DemuxScope {
    triergon_mpegts::compat::pes::DemuxScope {
        program: 1,
        pid: 256,
        stream_type: triergon_mpegts::psi::stream_type::H264,
        stream_id: triergon_mpegts::pes::stream_id::VIDEO_FIRST,
        entity: SourceId(1),
        epochs,
    }
}

/// The scope used by a fixture's seek.
pub fn seek_options(
    epochs: Option<SourceEpochs>,
    entities: Option<&[triergon_mpegts::reader::SeekEntity]>,
    index_entries: Option<std::num::NonZeroUsize>,
) -> triergon_mpegts::reader::SeekOptions<'_> {
    triergon_mpegts::reader::SeekOptions {
        epochs,
        entities,
        index_entries,
    }
}

/// Register a test observer for the AVC fixture's fixed program and PID.
pub fn avc_observer(pool: &Budget, epochs: SourceEpochs, limits: ParseLimits) -> DemuxObserver {
    DemuxObserver::new_registered(
        avc_scope(epochs),
        RegisteredCarriage::Avc,
        pool.clone(),
        limits,
    )
    .unwrap()
}

/// Copy the fixture carrier into the test pool and bind it to source 1.
pub fn carrier(raw: &[u8], pool: &Budget, format: PacketFormat, offset: u64) -> TransportPacket {
    let mut packet =
        parse_transport(Bytes::copy_from_slice(pool, raw).unwrap(), format, offset).unwrap();
    packet.source_id = Some(SourceId(1));
    packet
}

/// Encode independently authored PTS and DTS fields, including their marker bits.
pub fn timestamp(prefix: u8, value: u64) -> [u8; 5] {
    [
        prefix << 4 | ((value >> 29) & 0x0e) as u8 | 1,
        (value >> 22) as u8,
        ((value >> 14) & 0xfe) as u8 | 1,
        (value >> 7) as u8,
        ((value << 1) & 0xfe) as u8 | 1,
    ]
}

/// A PES of stream 0xE0 with a PTS and `body`; `bounded` declares its length.
pub fn video_pes(pts: u64, body: &[u8], bounded: bool) -> Vec<u8> {
    let length = if bounded { body.len() + 8 } else { 0 };
    let mut pes = vec![
        0,
        0,
        1,
        0xe0,
        (length >> 8) as u8,
        length as u8,
        0x80,
        0x80,
        5,
    ];
    pes.extend_from_slice(&timestamp(2, pts));
    pes.extend_from_slice(body);
    pes
}

/// Drain one-unit grants to the expected input or end checkpoint.
/// `None` accepts either checkpoint.
pub fn drain<T>(
    rounds: usize,
    finished: Option<bool>,
    mut poll: impl FnMut(&mut WorkBudget, &AtomicBool) -> Result<AssemblyStep<T>>,
) -> Result<Vec<T>> {
    let cancel = AtomicBool::new(false);
    let mut outputs = Vec::new();
    for _ in 0..rounds {
        let mut work = WorkBudget::new(1);
        let step = poll(&mut work, &cancel)?;
        assert!(work.spent() <= 1);
        match step {
            AssemblyStep::Output(packet) => outputs.push(packet),
            AssemblyStep::Yield => (),
            AssemblyStep::Finished | AssemblyStep::NeedPayload => {
                if let Some(finished) = finished {
                    assert_eq!(matches!(step, AssemblyStep::Finished), finished);
                }
                return Ok(outputs);
            }
        }
    }
    panic!("assembly did not drain within the fixture's work limit");
}

/// Whether two source views borrow the same original event allocation.
pub fn same_event(
    left: triergon_mpegts::reader::SourceEventView<'_>,
    right: triergon_mpegts::reader::SourceEventView<'_>,
) -> bool {
    use triergon_mpegts::reader::SourceEventView::*;
    match (left, right) {
        (Pat(left), Pat(right)) => std::ptr::eq(left, right),
        (ProgramMap { map: left, .. }, ProgramMap { map: right, .. }) => std::ptr::eq(left, right),
        (Pes(left), Pes(right)) => std::ptr::eq(left, right),
        (UnboundedAdtsPes(left), UnboundedAdtsPes(right)) => std::ptr::eq(left.pes(), right.pes()),
        (Other(left), Other(right)) => std::ptr::eq(left, right),
        _ => false,
    }
}
