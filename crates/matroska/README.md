# triergon-matroska

A bounded Matroska and WebM demuxer: EBML parsing, tracks, packets with lacing and
content encoding, seeking, static colour and HDR, block additions and segment metadata
(Info, chapters, tags, attachments). It builds on [triergon-core](../core/README.md) and
[triergon-bitstream](../bitstream/README.md). It does not decode codecs, schedule
playback or render metadata; it returns what the source says, and the `compat` modules
reproduce FFmpeg's choices where a consumer needs them.

## Usage

Blocking `std::io` adapter:

```rust
use std::{fs::File, sync::atomic::AtomicBool};
use triergon_matroska::{BlockingReader, BlockingSource, Limits, Track};

# let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/seek/cues-front.mkv");
let cancel = AtomicBool::new(false);
let mut reader = BlockingReader::open(File::open(path)?.into(), Limits::default())?;
for track in reader.tracks() { /* number, kind, codec, codec_private, colour, languages … */ }
let video = reader.tracks().iter().position(|t| t.kind == Track::VIDEO).ok_or("no video track")?;
let receipt = reader.seek_for_playback(video, 1_000_000_000, &cancel)?; // MatroskaSeekReceipt
while let Some(p) = reader.next_typed_packet(&cancel)? {
    // p.packet: track, pts_ns, duration_ns, keyframe, data, timing
    // p.configuration: active track configuration; p.group: BlockGroup side data
}
# Ok::<(), Box<dyn std::error::Error>>(())
```

`BlockingSource::stream(source)` reads forward only, `source.into()` a seekable source at
random, and `BlockingSource::owned(input)` an `OwnedInputBytes`. `BlockingReader::open`
charges the input's own pool when it owns the bytes and a new one otherwise;
`BlockingReader::open_in` charges the caller's, which must be the input's for owned bytes.
`next_packet` returns the plain `Packet` and refuses packets that carry block additions or
CodecState; use `next_typed_packet` for those. `BlockingReader::seek` takes and returns the
core seek types, and `next_event` gives the configurations, documents and elements met on
the way. `examples/matroska_packets.rs FILE` prints the tracks and packets of a file.

Push / poll reader (no I/O; the caller supplies bytes):

```rust
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Bytes, InputWindow, SourceCapabilities, SourceId, Step, WorkBudget};
use triergon_matroska::{Event, Limits, Reader};

# let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/seek/cues-front.mkv");
let file = std::fs::read(path)?;                     // any transport; the reader does no I/O
let pool = Budget::new(Limits::default().live_storage_bytes)?;
let caps = SourceCapabilities { length: Some(file.len() as u64), random_access: true };
let mut reader = Reader::new(&pool, SourceId(1), caps, Limits::default(), 64 * 1024)?;
let cancel = AtomicBool::new(false);
let mut work = WorkBudget::new(1 << 16);
loop {
    match reader.step(&mut work, &cancel)? {         // Step<Event, Backpressure>
        Step::NeedInput(req) => match file.get(usize::try_from(req.offset)?..) {
            Some(rest) if !rest.is_empty() => {
                let bytes = Bytes::copy_from_slice(&pool, &rest[..rest.len().min(req.maximum)])?;
                reader.provide(&InputWindow::new(req.source, req.token, req.offset, bytes)?)?;
            }
            _ => reader.finish(req.source, req.token)?,
        },
        Step::Yield => work = WorkBudget::new(1 << 16),
        Step::Backpressure(_) => { /* release retained packets, retry */ }
        Step::Ready(Event::Packet(p)) => { /* p.packet: track, pts_ns, keyframe, data */ }
        Step::Ready(_) => {} // Envelope, Configuration, Document, Seek
        Step::End(_) => break, // end of the Segment
    }
}
# Ok::<(), Box<dyn std::error::Error>>(())
```

`Reader::seek_previous` and `seek_for_playback` return the first `InputRequest`; the seek
completes with `Event::Seek(MatroskaSeekReceipt)` before any packet.
`Reader::with_options` takes a payload policy and, through `ReaderOptions::for_immutable`,
the complete source bytes: every window must then refer to those bytes, block payloads
share them by default, and a playback seek over a part already read completely can use an
index built from it instead of a scan. `Reader::doc_type` and `BlockingReader::doc_type`
tell Matroska from WebM.

`Reader` also implements `triergon_core::container::ContainerReader`, so it works in
generic code and inside `triergon::AnyReader`:

| Neutral view | Matroska source |
|---|---|
| `PacketInfo` | `TypedPacket`: time base nanoseconds (TimestampScale applied), `pts`/`duration` from the packet, `dts` `None`, `RandomAccess` from the Block keyframe flag, `Trim::start` for negative DiscardPadding and `Trim::end` for positive DiscardPadding |
| `TrackInfo` | `Track`: `TrackId` = TrackNumber, `codec_tag` = CodecID, `codec` from an exact CodecID match with any other CodecID as `CodecId::Other`, `configuration` = CodecPrivate, effective language, default and forced flags, `colour` as a `ColourDescription` with `Origin::SpecificationDefault` for omitted Colour children |
| `Event::Seek` | `MatroskaSeekReceipt::neutral()`: method `Index` or `BoundedScan`; Cue and preroll detail stay on the Matroska receipt |
| `Event::Other` | `ReaderEvent`: Envelope, Configuration or Document |

`request_seek` floors the target to nanoseconds and calls `seek_previous` for
`SeekPolicy::PreviousRandomAccess` or `seek_for_playback` for `SeekPolicy::PlaybackPreroll`;
an unknown `TrackId` is `Error::Invalid`. `Reader::pending_seek` returns the request in
progress until its receipt.

## Features

| Feature | Default | Effect |
|---|---|---|
| `reference-trace` | off | Initial trim after a seek, decoding one complete zlib stream (`reference_trace::zlib::decompress`), and the reference colour projection |

## Supported

| Area | Coverage |
|---|---|
| EBML | RFC 8794 headers, IDs up to 4 bytes, sizes up to 8 bytes, unknown-size Segment and Cluster; a finite Segment closes its last Cluster before trailing root-level Void elements; DocType `matroska` or `webm` |
| Tracks | Number, UID, type, codec ID/private/name, legacy and BCP 47 language, enabled/default/forced and accessibility flags (absence kept distinct from false), DefaultDuration, CodecDelay, SeekPreRoll, video size, audio rate/channels, raw `TrackEntry` bytes |
| Blocks | SimpleBlock and BlockGroup; Xiph, fixed and EBML lacing (up to 256 frames); BlockDuration, ReferenceBlock, DiscardPadding |
| Side data | BlockAdditions (raw, with mapping evidence from `BlockAdditionMapping`), CodecState with configuration events before affected packets, HDR10+ (ITU-T T.35, Application 4) via `Hdr10Plus::parse_t35` |
| Content encoding | Header stripping and zlib, per frame (scope 1), CodecPrivate (scope 2) or both; ordered chains of up to eight stages |
| Colour | All 13 `Colour` integers and 10 `MasteringMetadata` floats (`colour::Colour`) |
| Segment metadata | Info (title, apps, scale, IEEE duration, DateUTC), editions and nested chapters with displays, tags with nested SimpleTags and all target UIDs, attachments |
| Seeking | SeekHead chains, Cues (incl. CueRelativePosition, CueBlockNumber, CueCodecState), bounded fallback scan, all-track preroll |

Refused with `Error::Unsupported`: encrypted tracks, bzip2/lzo compression, preset
zlib dictionaries, ContentEncoding scope 4, `TrackTimestampScale` other than 1.0,
multiple EBML documents or Segments, EBMLReadVersion above 1, DocTypeReadVersion above 4,
EBMLMaxIDLength above 4, EBMLMaxSizeLength above 8, and a seek on a track that is neither
video nor, in a Segment without video, audio. A ContentEncryption beside a
ContentCompression is ignored (RFC 9559 §5.1.4.1.31.8).

## Behaviour and limits

**Bounds.** Every reader takes `Limits`; nothing buffers a whole file. Defaults:

| Field | Default | Bounds |
|---|---:|---|
| `live_storage_bytes` | 128 MiB | storage in a pool created by a blocking opener, including allocations retained by the caller; a supplied or owned-input pool provides its own limit |
| `metadata_bytes` | 1 MiB | cumulative structural metadata since open or reset, excluding attachment payloads; also each TrackEntry and decoded CodecPrivate |
| `block_bytes` | 16 MiB | one block, and all decoded frames of one lace together |
| `tracks` | 64 | tracks per Segment |
| `metadata_storage_bytes` | 16 MiB | all segment-metadata documents incl. validation workspace |
| `metadata_nodes` / `metadata_depth` | 4096 / 32 | document nodes, nesting (hard ceiling 64) |
| `attachment_bytes` | 8 MiB | attachment payload |
| `elements` | 1,000,000 | elements visited |
| `scan_bytes` | 64 MiB | bytes consumed in one open/seek scan phase |
| `index_entries` | 16,384 | Cues entries |
| `decompression_ratio` / `decompression_work` | 1024 / 128 Mi | expansion vs. input; work units per encoding |

| Error | Meaning |
|---|---|
| `Invalid`, `Truncated` | the input breaks the format or ends early, or a call broke its precondition |
| `Limit` | more bytes than a byte limit, the expansion ratio or the pool allows; carries both counts and is permanent for the input |
| `Policy` | a named bound on a count, on nesting or on decompression work |
| `Overflow` | an offset, index or time that its type cannot hold |
| `Closed` | the reader or job failed before; a seek or `reset` opens a reader again |
| `Transport`, `Cancelled` | the source or the caller stopped the read |
| `Internal` | a defect in this crate, never the input's fault |

Storage that fits once the caller drops retained packets is `Step::Backpressure` from
`Reader::step`, `Error::Backpressure` from `BlockingReader`, and can be retried.
`PayloadOwnership::OwnedExact` (default) gives each block payload storage of exactly its
size; `SharedBounded` lets payloads alias their input allocation and reports that
allocation's full capacity as retained.

**Opening.** Sequential input needs its metadata before the first Cluster. Seekable input
follows SeekHead chains to late Tracks, Cues, chapters, tags and attachments; it never scans
media to build an index. A SeekHead entry past the end of a finite Segment is passed over;
one that names another element than the source holds there is refused, as is a SeekID that is
not four bytes long. A complete Segment with Tracks and no Cluster opens, and reading it
returns the end of the input (RFC 9559 §4.5). A child that crosses the end of its parent is
invalid, and `Truncated` when the source ends first; only Segment and Cluster may have an
unknown size. After a source or parse error `BlockingReader::restart_with` opens a new
source under the same limits and in the same pool; packets already returned stay valid.

**Timing.** `packet.timing.source()` gives exact rational nanoseconds with CodecDelay
subtracted (RFC 9559 §11.2); fractional lace durations and negative times are kept.
`pts_ns` and `duration_ns` are that value rounded once. A frame's duration is its share of
BlockDuration, or DefaultDuration when BlockDuration is absent. The Block timestamp is the
first laced frame's (§10.3.5), so a later frame has a time only when the frame duration is
not zero. A zero TimestampScale refuses the Info document. Matroska carries no decode time
and a packet has none.

**Content encoding.** Encodings apply in descending `ContentEncodingOrder`, and each
laced frame is decoded separately. A zlib value is one complete RFC 1950 stream (stored,
fixed and dynamic blocks); its Adler-32 is checked before any byte is returned and
trailing bytes are refused.

**Seeking.** Requests name a track index and a presentation time in nanoseconds. The track
is a video track or, in a Segment without video, an audio track of any codec; any other is
refused and leaves the reader as it was. `seek_previous` lands on the latest keyframe Block
at or before the target. `seek_for_playback` first subtracts the largest SeekPreRoll the
tracks declare, normally 80 ms for Opus, then replays the landing Cluster, including
interleaved audio before the keyframe. A cue is checked against the real Cluster, track,
timestamp and keyframe. When the source refutes the chosen cue, or no cue precedes the
target, the seek scans from the first Cluster instead, within the same `scan_bytes`
allowance, and reports `used_index` as false; damage in the media itself still fails the
seek. The gap after the last cue is scanned for uncued keyframes. The `MatroskaSeekReceipt`
reports `actual_ns`, `used_index`, `scanned_bytes`, `preroll_ns`, `discard_until_ns`
(decode, but do not present, earlier packets) and `replays_from_start` (so one-time start
trimming is not repeated). After a seek has failed or been cancelled the caller must seek or
`reset` before reading more packets. A preroll search can retry at zero if the preroll
target precedes the first keyframe. The receipt counts bytes from both scan passes,
including bytes read again, and both passes draw on the same seek scan allowance.

**Colour.** `TrackInfo::colour` says which values came from the source and which are schema
defaults. `Track::colour` keeps every source field, each mastering value as an exact `f64`.
A value outside the range RFC 9559 gives it is reported, not judged; a number wider than its
type allows fails the track.

**Block addition mappings.** `TrackExtensions` reports MaxBlockAdditionID and each
BlockAdditionMapping as written: a BlockAddIDValue below 2 is reported, and
BlockAddIDExtraData is the type's private data (§5.1.4.1.17.4), however short for that type.
What reading blocks depends on still fails the input: a BlockAddID above the track's
MaxBlockAdditionID and malformed EBML.

**Repeated elements.** A child that a schema allows once is read at its first occurrence and
passed over after it (RFC 8794 §12), before its value is decoded; documents keep the raw
bytes of passed-over children. Distinct tracks need distinct TrackNumbers and TrackUIDs,
additions of one BlockGroup distinct BlockAddIDs, and ContentEncodings distinct orders.

Tracks may recur: a TrackEntry identical to one of an earlier Tracks element is passed over,
a new TrackNumber extends the configuration, and a different entry under a known TrackNumber
is refused. Every copy counts toward `metadata_bytes`. When Info, Tracks, Chapters or Cues
may have copies, a leading CRC-32 is checked and the first copy that passes wins; without
one, the first copy does. Info and Chapters without a CRC-32 are each a document of their
own. A second Cues or Attachments is refused.

**Reference compatibility.** The reader follows the specifications. Each `compat` module
names the FFmpeg revision it reproduces: `compat::clock` gives FFmpeg's packet clock in
Segment ticks, `compat::seek` its audio selection after a subtitle seek, and
`compat::block_additions` the side data and HDR10+ events it attaches to packets, with
readers that admit WebM VP9's implicit ITU-T T.35 addition (BlockAddID 4 without a declared
MaxBlockAdditionID).

**Segment metadata.** Each `metadata::SharedDocument` owns one source buffer; `Edition`,
`Chapter`, `Tag`, `SimpleTag`, `SegmentInfo` and `Attachment` are views of it without
copies, and `element()` with the IDs in `ids` reaches the children they have no method for.
Attachments stay valid after the reader is dropped. Chapter times are exact unsigned
nanoseconds; ordered editions are reported, not executed. UIDs must be distinct within each
namespace. An EBML string ends at its first NUL (RFC 8794 §13).

## Conformance

Authored from RFC 8794 §§4–7, 11 (EBML) and RFC 9559 §§5, 10–11, 22 (Matroska:
§5.1.3.5 block side data, §5.1.4.1.16–17 block addition mappings,
§5.1.4.1.28 Colour, §5.1.4.1.31 ContentEncoding, §5.1.5 Cues, §§5.1.6–8
chapters/tags/attachments), RFC 1950/1951 (zlib/DEFLATE) and ITU-T T.35
HDR10+ Application 4 carriage.

The reader is compared with FFmpeg's Matroska demuxer by the `harness/features/matroska-*`
features, through [media-worker](../media-worker/README.md) and, for the playback clocks
and startup seeks, [playback-worker](../playback-worker/README.md); results are in
[docs/status.md](../../docs/status.md).
