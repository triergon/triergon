use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::AtomicBool;
use triergon_core::blocking::Blocking;
use triergon_core::container::{
    ContainerReader, PacketInfo, RandomAccess, ReaderStep, SeekRequest, TrackId, TrackInfo,
};
use triergon_core::source::InputReceiver;
use triergon_core::{
    Budget, Error, InputCursor, InputRequest, InputToken, InputWindow, Result, SourceCapabilities,
    SourceFailure, SourceId, Step, TimeBase, WorkBudget,
};

const CAPABILITIES: SourceCapabilities = SourceCapabilities {
    length: None,
    random_access: true,
};

#[derive(Debug)]
struct NoPacket;

impl PacketInfo for NoPacket {
    fn track(&self) -> TrackId {
        unreachable!()
    }
    fn payload(&self) -> &[u8] {
        unreachable!()
    }
    fn time_base(&self) -> TimeBase {
        unreachable!()
    }
    fn pts(&self) -> Option<i64> {
        unreachable!()
    }
    fn dts(&self) -> Option<i64> {
        unreachable!()
    }
    fn duration(&self) -> Option<i64> {
        unreachable!()
    }
    fn random_access(&self) -> RandomAccess {
        unreachable!()
    }
}

struct NeedsRange(InputRequest);

impl ContainerReader for NeedsRange {
    type Packet = NoPacket;
    type Track = dyn TrackInfo;
    type Other = ();

    fn reset(&mut self) -> Result<InputRequest> {
        unreachable!()
    }

    fn step(&mut self, _: &mut WorkBudget, _: &AtomicBool) -> Result<ReaderStep<Self>> {
        Ok(Step::NeedInput(self.0.clone()))
    }

    fn request_seek(&mut self, _: SeekRequest) -> Result<InputRequest> {
        unreachable!()
    }
    fn track_count(&self) -> usize {
        0
    }
    fn track(&self, _: usize) -> Option<&Self::Track> {
        None
    }
    fn capabilities(&self) -> SourceCapabilities {
        CAPABILITIES
    }
}

impl InputReceiver for NeedsRange {
    fn provide(&mut self, _: &InputWindow) -> Result<()> {
        unreachable!()
    }
    fn finish(&mut self, _: SourceId, _: InputToken) -> Result<()> {
        unreachable!()
    }
    fn fail(&mut self, _: SourceId, _: InputToken, _: SourceFailure) -> Result<()> {
        unreachable!()
    }
}

struct OneByte;

impl Read for OneByte {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        bytes[0] = 1;
        Ok(1)
    }
}

impl Seek for OneByte {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        assert_eq!(position, SeekFrom::Start(u64::MAX));
        Ok(u64::MAX)
    }
}

#[test]
fn blocking_rejects_an_unrepresentable_window_end() {
    let pool = Budget::new(4096).unwrap();
    let cursor = InputCursor::new(&pool, SourceId(1), CAPABILITIES, 1).unwrap();
    let request = InputRequest {
        offset: u64::MAX,
        ..cursor.request()
    };
    let mut blocking = Blocking::seekable(NeedsRange(request), OneByte, &pool);
    assert_eq!(blocking.next_event().unwrap_err(), Error::Overflow);
}
