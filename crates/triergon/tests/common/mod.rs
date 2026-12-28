//! Reading a whole in-memory file through `AnyReader`.
#![allow(dead_code, reason = "each test crate uses the helpers it needs")]
use std::sync::atomic::AtomicBool;
use triergon::source::{ByteSource, SourceReader};
use triergon::{
    AnyPacket, AnyReader, Budget, Bytes, Event, SourceCapabilities, SourceId, Step, WorkBudget,
};

/// Open `file` from its first bytes and read every packet.
pub fn read(file: &[u8]) -> (AnyReader, Vec<AnyPacket>) {
    let pool = Budget::new(16 << 20).unwrap();
    let capabilities = SourceCapabilities {
        length: Some(file.len() as u64),
        random_access: true,
    };
    let prefix = &file[..file.len().min(4096)];
    let reader = AnyReader::open(prefix, &pool, SourceId(1), capabilities).unwrap();
    let source = byte_source(&pool, SourceId(1), file, 4096);
    let mut source = SourceReader::new(reader, source);
    let cancel = AtomicBool::new(false);
    let mut packets = Vec::new();
    loop {
        match source.step(&mut WorkBudget::new(4096), &cancel).unwrap() {
            Step::Ready(Event::Packet(packet)) => packets.push(packet),
            Step::Ready(_) | Step::Yield => {}
            Step::NeedInput(request) => panic!("unexpected pending input: {request:?}"),
            Step::Backpressure(pressure) => panic!("{pressure:?}"),
            Step::End(_) => break,
        }
    }
    // The caller inspects the reader's final track metadata.
    (source.into_reader(), packets)
}

/// Serve `file` in windows of at most `quantum` bytes.
pub fn byte_source(pool: &Budget, id: SourceId, file: &[u8], quantum: usize) -> ByteSource {
    ByteSource::new(id, Bytes::copy_from_slice(pool, file).unwrap(), quantum).unwrap()
}
