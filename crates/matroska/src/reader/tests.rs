//! Tests of the reader that need its private state.
mod compact_controller;
mod demux_slot;
mod header_refill;
mod health_check;
mod lazy_pressure;
mod shared_bounded;
mod simple_direct;
mod storage;
mod subtitle_recovery;

use super::{AtomicBool, Reader, WorkBudget};

/// Supply and admit the header of a three-byte EBML leaf, leaving its body pending.
fn admit_inline_ebml(reader: &mut Reader) {
    use crate::element::control::CompactEnvelopeProgress;

    let request = reader.request();
    let envelope = &mut reader.stream.envelope;
    envelope
        .range_input()
        .provide_inline(
            request.source,
            request.token,
            0,
            &[0x1a, 0x45, 0xdf, 0xa3, 0x83],
        )
        .unwrap();
    let result = envelope
        .step_typed_compact(&mut WorkBudget::new(64), &AtomicBool::new(false))
        .unwrap();
    let CompactEnvelopeProgress::Header(header) = result else {
        panic!("missing EBML body admission {result:?}")
    };
    envelope.admit_typed_leaf(header, None, false).unwrap();
}
