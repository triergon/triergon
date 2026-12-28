# triergon-hls

Access units from complete HLS TS188 media segments and forward-only TS188
input, read through the [`triergon-playback`](../playback/README.md) PES feeds.

| Area | Entry points |
|---|---|
| HLS media segments | `segment::HlsSegmentReader` (AVC/HEVC + AAC/AC-3/E-AC-3) |
| Progressive TS188 | `progressive::TsProgressiveReader` (AVC + ADTS AAC) |
| Access-unit readers | `avc::AvcTsReader`, `aac::HlsAac` |
| Segment clocks | `clock::resolve_hls_aac_clocks`, `HlsAacClock`, `compat::clock::HlsAacDemuxClock90` |
| Packet views | `TsProgressiveReader::packet` and `HlsSegment::packet` borrow AVC and AAC units as `PacketInfo`. AVC uses 90 kHz ticks and AAC uses a clock that represents PES times and sample durations exactly |

## Usage

Both segment readers deliver an `HlsSegment` of video pictures and
`HlsSegmentAudioUnit` frames. `HlsSegmentAudioClock` exposes the exact AAC
projection for explicit AVC/AAC track selection and nanoseconds for codec
selection. Use `take_with_ns_clocks` to choose nanoseconds for either opener.

Each reader takes a source and its input cursor. These examples use finite,
in-memory bytes. With a source that may return `Pending`, wait for the source
before advancing again after `NeedInput`.

The AVC and AAC access-unit readers use `triergon_mpegts::AssemblyStep`.
A standalone assembler's admitted carriage names its nonzero program and a PID
from 1 through 8,190.
Supply another PES after `NeedPayload`, take the unit on `Output`, and poll
until `Finished` after signalling the end of input.

`resolve_hls_aac_clocks` reports `Error::Policy` when a segment exceeds its
configured AAC frame count.

```rust
use std::sync::atomic::AtomicBool;
use triergon_core::source::ByteSource;
use triergon_core::{Budget, Bytes, Error, InputCursor, Result,
    SourceCapabilities, SourceId, WorkBudget};
use triergon_hls::progressive::{TsProgressiveReader, TsProgressiveStep, TsProgressiveUnit};
use triergon_hls::segment::{
    HlsMediaProfile, HlsSegment,
    HlsSegmentProgress, HlsSegmentReader,
};

fn input(pool: &Budget, bytes: Bytes) -> Result<(InputCursor, ByteSource)> {
    let id = SourceId(1);
    let window = 4096;
    let caps = SourceCapabilities { length: Some(bytes.len() as u64), random_access: false };
    Ok((InputCursor::new(pool, id, caps, window)?, ByteSource::new(id, bytes, window)?))
}

fn segment(pool: &Budget, bytes: Bytes) -> Result<Option<HlsSegment>> {
    let (cursor, source) = input(pool, bytes)?;
    let mut reader = HlsSegmentReader::new(cursor, source, Default::default(), Default::default())?;
    let cancel = AtomicBool::new(false);
    loop {
        match reader.advance(&mut WorkBudget::new(16_384), &cancel)? {
            HlsSegmentProgress::Ready(()) => return reader.take(&cancel),
            HlsSegmentProgress::Yield | HlsSegmentProgress::NeedInput(_) => continue,
            HlsSegmentProgress::Backpressure(pressure) => return Err(Error::Backpressure(pressure)),
        }
    }
}

fn media_segment(
    pool: &Budget, bytes: Bytes, profile: HlsMediaProfile,
) -> Result<Option<HlsSegment>> {
    let (cursor, source) = input(pool, bytes)?;
    let mut reader = HlsSegmentReader::new_media(cursor, source, profile, Default::default())?;
    let cancel = AtomicBool::new(false);
    loop {
        match reader.advance(&mut WorkBudget::new(16_384), &cancel)? {
            HlsSegmentProgress::Ready(()) => return reader.take(&cancel),
            HlsSegmentProgress::Yield | HlsSegmentProgress::NeedInput(_) => continue,
            HlsSegmentProgress::Backpressure(pressure) => return Err(Error::Backpressure(pressure)),
        }
    }
}

fn progressive(
    pool: &Budget, bytes: Bytes, mut consume: impl FnMut(&TsProgressiveUnit),
) -> Result<()> {
    let (cursor, source) = input(pool, bytes)?;
    let mut reader = TsProgressiveReader::new(cursor, source, Default::default())?;
    let cancel = AtomicBool::new(false);
    loop {
        match reader.advance(&mut WorkBudget::new(16_384), &cancel)? {
            TsProgressiveStep::Ready(unit) => {
                consume(&unit);
                reader.reuse_unit(unit);
            }
            TsProgressiveStep::End(()) => return Ok(()),
            TsProgressiveStep::Yield | TsProgressiveStep::NeedInput(_) => continue,
            TsProgressiveStep::Backpressure(pressure) => return Err(Error::Backpressure(pressure)),
        }
    }
}
```

## Behaviour and limits

**HLS segments.** One independent TS188 segment with in-band PAT and PMT.
The segment reader drives the owned PES feed directly and preserves its event
positions. `HlsMediaVideoUnit::feed_spans`
borrows the complete AVC or HEVC Annex B feed, including inserted parameter sets,
for the lifetime of the unit. The reader releases units after EOF and after both
assemblers drain. Defaults are 64 MiB source, 64 MiB feed, 8,192 access units and
10,000,000 source events.
Exceeding the access unit count or the source event count returns
`Error::Policy`. Source events include the transport carriers and tables the
feed consumes without publishing. E-AC-3 audio is one independent substream:
a dependent or additional substream, as 7.1 programmes carry, returns
`Error::Unsupported`. A failed reader
releases its source. Retry with a new reader.

**Progressive TS188.** One sequential input with a stable PAT, PMT and clock,
one AVC track and one ADTS AAC track. AVC starts on a timed IDR with an
access-unit delimiter. Use `compat::progressive` to accept one leading SEI
in the delimiter's PES. AAC needs an initial PES timestamp, then advances
by the exact ADTS duration when an anchor is absent. Source timestamps stay
available alongside the playback clocks. Completed units can be delivered
before the end of input. The AVC reader transfers its assembly buffer to each
completed unit. `TsProgressiveReader::reuse_unit` takes it back when the caller
has finished with it. The reader reuses just-published, unshared video storage
with capacity up to twice the last unit's length. Reuse preserves output and
work counts. A request stays pending if the source runs out of work before it
can reply. Start a new reader to begin at another offset.
Input requests prefer a TS188 boundary within the cursor's window limit. Short
replies continue through the ordinary packet carry path.
On 64-bit targets, several carriers in a progressive PES packet can share an
allocation. An AAC frame that borrows those bytes keeps the full allocation
charged while you hold it. The standalone AVC and AAC `push` methods take a
mailbox holding either `DemuxPacket` or `CompactDemuxPacket` and borrow its
clock. Both representations use the same track, configuration and clock checks.
Drain to `NeedPayload` before retrying a mailbox that was left occupied.

**ADTS AAC.** Complete frames contained in one source span can share its charged
backing storage when its capacity fits the configured maximum frame size. After
header validation, a fragmented frame can use one copy of the remaining PES tail
when that tail fits the frame size limit (at most 8,191 bytes) and the work budget
covers validation, copying, allocation and span retirement. Every remaining span
must use the same pool and their lengths must exactly match the declared extent.
Frames then share the joined storage and keep its full capacity charged while
retained. Insufficient work, invalid tail metadata or allocation pressure keeps
ordered span assembly, so a later invalid span still follows earlier valid frames.

The transport accepts one copy of an exact adjacent duplicate carrier. The
standalone AVC reader requires an access-unit delimiter before the first video
unit. `HlsAacClock::demux90` can mirror PTS into DTS. The source timestamps
remain available on the input frames.

Comparisons cover [progressive TS188](../../harness/features/progressive-ts188/contract.json),
[packet views](../../harness/features/hls-unit-packets/contract.json),
[AAC clocks](../../harness/features/hls-aac-clocks/contract.json),
[compact PES](../../harness/features/hls-compact-push/contract.json), and
[segment input](../../harness/features/hls-push-input/contract.json).

## Conformance

- MPEG-TS: ITU-T H.222.0 (§2.14.1 AVC delimiters).
- AVC/HEVC parameter sets: ITU-T H.264 §7.3 and Annex B, ITU-T H.265.

The integration tests (`tests/it`) read the fixtures of
`crates/playback/tests/fixtures/hls`. Gates and measurement policy:
[docs/quality.md](../../docs/quality.md).
