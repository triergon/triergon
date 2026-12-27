# triergon-matroska

A bounded Matroska and WebM demuxer: EBML parsing, tracks,
packets with lacing and content encoding, Cues-based seeking, static colour/HDR, block
additions and segment metadata (Info, chapters, tags, attachments). It is a format-layer
crate on top of [triergon-core](../core/README.md) and
[triergon-bitstream](../bitstream/README.md); its push reader implements the core
`ContainerReader`. It does not decode codecs, schedule playback or render metadata; it
returns source facts, and the `compat` modules reproduce FFmpeg's choices where a
consumer needs them.

The neutral track view identifies the nine deprecated AAC CodecIDs alongside
`A_AAC`. `Track::legacy_aac_profile` exposes the profile signalled by a deprecated
tag. The original CodecID and CodecPrivate remain available.
`Track::has_audio_settings` reports whether an Audio element is present. See the
[Matroska audio codec mappings](https://www.ietf.org/archive/id/draft-ietf-cellar-codec-21.html#section-3.4).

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

Pass `BlockingSource::stream(source)` for forward-only input, or convert a
seekable source with `source.into()` to enable random access. Use
`BlockingSource::owned(input)` to read and seek within an `OwnedInputBytes`.
`BlockingReader::open` uses the input's pool when it owns the bytes and creates
a pool otherwise. `BlockingReader::open_in` uses the caller's pool, which must
match the input's pool for owned bytes. The source also selects the payload
ownership policy.
`compat::block_additions::owned_source` selects the WebM compatibility policy
for immutable input.
`next_packet` returns the plain `Packet` and refuses packets that carry block
additions or CodecState; use `next_typed_packet` for those. Typed configurations
expose their allocation accounting through `Configuration::budget()`.
`BlockingReader::seek` accepts a core `SeekRequest` and returns a core seek
receipt. Use `next_event` for configuration, document and structure events
encountered during the seek. The queue is charged to the reader's pool, and
packet-only reads pass those events by.

`examples/matroska_packets.rs FILE` prints the tracks and packets of a file.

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

`Reader::seek_previous` / `seek_for_playback` return the first `InputRequest`;
the seek completes with `Event::Seek(MatroskaSeekReceipt)` before any packet.
After a parse failure, `Reader::step` returns `Error::Closed` until a seek or
reset. Sticky source failures still report their original error.

Use `Reader::with_options` for an explicit payload policy or an immutable
seek index. `ReaderOptions::for_immutable` uses the supplied bytes as the
source, with shared block payloads by default. Every supplied window must refer
to those bytes at its declared offset. The index can replace a covered playback
scan after a complete validated read. A caller can combine either source mode
with `compat::block_additions::reader_options` for implicit WebM VP9 additions.

`Reader` also implements `triergon_core::container::ContainerReader`, so it works in
generic code and inside `triergon::AnyReader`:

| Neutral view | Matroska source |
|---|---|
| `PacketInfo` | `TypedPacket`: time base nanoseconds (TimestampScale applied), `pts`/`duration` from the packet, `dts` `None`, `RandomAccess` from the Block keyframe flag, `Trim::start` for negative DiscardPadding and `Trim::end` for positive DiscardPadding |
| `TrackInfo` | `Track`: `TrackId` = TrackNumber, `codec_tag` = CodecID, `codec` from an exact CodecID match with any other CodecID as `CodecId::Other`, `configuration` = CodecPrivate, effective language, default and forced flags, `colour` as a `ColourDescription` with `Origin::SpecificationDefault` for omitted Colour children |
| `Event::Seek` | `MatroskaSeekReceipt::neutral()`: method `Index` or `BoundedScan`; Cue and preroll detail stay on the Matroska receipt |
| `Event::Other` | `ReaderEvent`: Envelope, Configuration or Document |

`request_seek` maps the `TrackId` to a track index (`Error::Invalid` when absent),
floors the target to nanoseconds and calls `seek_previous` for
`SeekPolicy::PreviousRandomAccess` or `seek_for_playback` for
`SeekPolicy::PlaybackPreroll`.
`Reader::pending_seek` returns the in-progress core `SeekRequest` with its
TrackNumber, nanosecond target and seek policy until the receipt is returned.

## Features

| Feature | Default | Effect |
|---|---|---|
| `reference-trace` | off | Initial trim after a seek, decoding one complete zlib stream (`reference_trace::zlib::decompress`), and the reference colour projection (`Colour::trace_fields`) |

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

Compression entries ignore ContentEncryption children (RFC 9559 §5.1.4.1.31.8).

Refused with `Error::Unsupported`: encrypted tracks, bzip2/lzo compression, preset
zlib dictionaries, ContentEncoding scope 4, `TrackTimestampScale` other than 1.0,
multiple EBML documents or Segments, EBMLReadVersion above 1,
DocTypeReadVersion above 4, EBMLMaxIDLength above 4, EBMLMaxSizeLength above 8,
and seeking on a non-video track.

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

Element admission, header restoration, decoded block capacity, track parsing,
track extensions and HDR10+ payload checks report byte excesses as
`Error::Limit` with the requested and maximum counts. Cumulative metadata,
catalogue storage and attachment payload allowances use the same error.
Zlib restoration also reports `Limit` when output exceeds the byte or
expansion-ratio cap.
Read allowances for open and seek scans report `Limit` for excess bytes.
The decompression work budget, counts and nesting report named
`Error::Policy` bounds. An unrepresentable offset, index or byte length reports
`Error::Overflow`. The pool returns
`Error::Limit` for a storage request it can never grant. The reader also
reports `Limit` when the storage it must retain and the requested allocation
together exceed the pool limit. Both errors are
permanent for the input. Output that
fits once the caller drops retained packets is `Step::Backpressure` from `Reader::step`
(`Error::Backpressure` from `BlockingReader`) and is retryable.
`PayloadOwnership::OwnedExact` (default) gives each block payload storage of exactly its
size; `SharedBounded` lets payloads alias their parent input allocation and reports that
parent's full capacity as retained.

**Opening.** The EBML DocType ends at its first zero byte (RFC 8794 §13).
Sequential input requires metadata before the first Cluster. Seekable
input follows bounded SeekHead chains to load late Tracks, Cues, chapters, tags
and attachments; it never scans media to build an index.
Each SeekID is four bytes of binary element ID (RFC 9559 §5.1.1.1.1).
References to the same visited offset must agree on its element ID,
including visits that read only the header. A SeekHead entry past the end of a
finite Segment is passed over.
Both blocking openers accept a complete Segment with Tracks and no Clusters.
Its metadata is available and packet reads return end of input (RFC 9559 §4.5).
A blocking input that reports the wrong seek position or produces bytes beyond
its declared length returns `Error::Transport`.
A child whose declared body crosses its complete parent's boundary is invalid.
When the source ends before the parent is complete, the error is `Error::Truncated`.
Unknown-size elements are accepted for Segment and Cluster. Lace descriptors
that place a frame beyond its complete block are invalid.
Empty Channels, SamplingFrequency and TrackTimestampScale elements take their
schema defaults of 1, 8000 Hz and 1.0, respectively.
After a source or parse error, `BlockingReader::restart_with` opens a fresh
source under the same limits and in the same pool. Packets already returned
remain valid. When `next_packet` encounters a BlockGroup whose side data needs
the typed packet API, it returns `Error::Unsupported` and advances past that
packet. The next call can continue reading.

**Timing.** `BlockTiming::scale_ns` is a nonzero number of nanoseconds per
Segment tick. An explicit zero TimestampScale rejects the Info document before
it enters the catalogue.
`packet.timing.source()` gives exact rational nanoseconds with
CodecDelay subtracted (RFC 9559 §11.2); fractional lace durations and negative PTS are
kept. A frame's duration is its share of BlockDuration, or DefaultDuration when
BlockDuration is absent. The Block timestamp is the first laced frame's and the later
frames follow one another (§10.3.5), so a later frame gets a PTS only from a nonzero
frame duration: a zero BlockDuration places none of them, DefaultDuration still does.
`pts_ns`/`duration_ns` are that value rounded once to the nearest nanosecond.
Matroska carries no decode time and a packet has none. `compat::clock::packet_timing` is an opt-in view in
Segment ticks that reproduces FFmpeg's packet clock, including its omissions.

**Content encoding.** Encodings apply in descending `ContentEncodingOrder`, and each
laced frame is decoded separately. A zlib value is one complete RFC 1950 stream (stored,
fixed and dynamic blocks); its Adler-32 is checked before any byte is returned and
trailing bytes are refused.

**Seeking.** Requests name a track index and a presentation time in nanoseconds. The
track is a video track or, in a Segment without video, an audio track of any codec;
any other is refused and leaves the reader as it was. `seek_previous` lands on the
latest keyframe Block at or before the target. `seek_for_playback` first subtracts the
largest SeekPreRoll the tracks declare, normally 80 ms for Opus, then replays the
landing Cluster, including interleaved audio before the keyframe. A cue is checked against the real Cluster,
track, timestamp and keyframe. When the source refutes the chosen cue, or no cue
precedes the target, the seek scans from the first Cluster instead, within the same
`scan_bytes` allowance, and reports `used_index` as false; damage in the media itself
still fails the seek. The gap after the last cue is scanned for uncued keyframes. The
`MatroskaSeekReceipt` reports `actual_ns`, `used_index`, `scanned_bytes`,
`preroll_ns`, `discard_until_ns` (decode, but do not present, earlier packets) and
`replays_from_start` (so one-time start trimming is not repeated). After a seek has
failed or been cancelled the caller must seek or `reset` before reading more packets.
A preroll search can retry at zero if the preroll target precedes the first
keyframe. The receipt counts bytes from both scan passes, including bytes read
again, and both passes draw on the same seek scan allowance.
State reconstruction can skip finite Void padding by range when reading its
payload would exceed the allowance. The Void header still counts.
For immutable input, a plain Cluster prefix can be checked in place. Each
inspected header costs one unit of work. The reader uses the resumable scan
when the check reaches its work or element bound.

**Colour.** The neutral `TrackInfo::colour` view reports which values came from
the source and which are schema defaults. `Track::colour` keeps every source
field: bit depth, both chroma and Cb
subsampling axes, siting, optional MaxCLL/MaxFALL and each optional mastering value as
exact `f64`. Zero-length numbers take the schema default. Values are reported as written:
RFC 9559 gives chromaticity the range [0, 1] and luminance a lower bound of 0, but
neither it nor RFC 8794 (§11.1.6.6) tells a reader to refuse a value outside a range,
so a non-finite, negative or out-of-range value is reported, not judged. A number wider
than its type allows fails the track.

**Block addition mappings.** `TrackExtensions` reports MaxBlockAdditionID and each
BlockAdditionMapping as written. A TrackEntry's mappings and their unrecognized
children share one `metadata_nodes` limit. The reader validates the declarations
at open and uses the resulting limit when reading or replaying blocks. A mapping field the reader
does not need to read blocks is not judged: a BlockAddIDValue below 2 (RFC 9559
§5.1.4.1.17.1 allows 2 and above) is
reported and describes no BlockAddID, and BlockAddIDExtraData is the BlockAddIDType's
private data (§5.1.4.1.17.4), however short for that type. Neither RFC 9559 nor
RFC 8794 tells a reader to refuse a value outside its range. What blocks depend on still
fails the input: a BlockAddID above the track's MaxBlockAdditionID and malformed EBML.

**Repeated children.** A child a schema allows once is read at its first occurrence and
passed over after it (RFC 8794 §12): in the EBML header (DocType and the read-version and
width fields), a TrackEntry (its scalar fields, flags, languages, Video, Audio, Colour and
ContentEncodings), a BlockAdditionMapping, MaxBlockAdditionID, a ContentEncoding's
order, scope, type and ContentCompression, a ContentCompression's algorithm and settings,
a Cluster's Timestamp, a BlockGroup (Block, BlockDuration, DiscardPadding, CodecState,
BlockAdditions, and a BlockMore's BlockAddID and BlockAdditional), a CuePoint and its
CueTrackPositions, a Seek entry, and an Info, Chapters, Tags or Attachments document
(TimestampScale and every other single-occurrence field). The document tree
keeps the raw bytes of passed-over leaves, including malformed repeated values.
Repeated cue integers are passed over before their values are decoded.
Distinct tracks must have distinct TrackNumbers
and TrackUIDs. Additions in the same BlockGroup must have distinct BlockAddIDs, and
ContentEncodings must have distinct orders. A leading CRC-32 in Info, Tracks,
Chapters or Cues is checked when copies may compete. A SeekHead that lists a
single position for the element and links no further SeekHead can identify a
singleton. The first verified copy takes precedence over earlier copies with
a failed check. If no verified copy is available by the time metadata is needed,
the first copy is used (RFC 9559 §§5.1.2, 5.1.4, 5.1.7, 6.3 and RFC 8794 §§11.1.17, 12).
An additional Cues that passes admission, including an empty Cues, is refused
as `duplicate Cues`. A second Attachments is refused as `duplicate Attachments`.
Tracks may recur: a TrackEntry identical to one of an earlier Tracks element is passed
over, a new TrackNumber extends the configuration, and a different entry under a known
TrackNumber is refused. Every copy counts toward `metadata_bytes`. Info
and Chapters without a CRC-32 are each available as a separate document.

**Reference compatibility.** The reader follows the specifications. The `compat`
modules reproduce FFmpeg's Matroska demuxer where a consumer needs its result, and
each names the FFmpeg revision it reproduces: `compat::clock` gives FFmpeg's packet
clock, `compat::seek` its block-start audio selection after a subtitle seek, and
`compat::block_additions` configures readers to admit WebM VP9's implicit ITU-T T.35
addition (BlockAddID 4 without a declared MaxBlockAdditionID) and projects block
additions to the packet side data and HDR10+ events FFmpeg attaches to packets.
The compatibility seek uses the integral sample rate for recovery delay and
48 kHz for Opus.

**Segment metadata.** Each `metadata::SharedDocument` owns one source buffer; `Edition`,
`Chapter`, `Tag`, `SimpleTag`, `SegmentInfo` and `Attachment` are borrowed views with no
string or payload copies. Attachments stay valid after the reader is dropped. Chapter
times are exact unsigned nanoseconds; ordered editions are reported, not executed.
Building a document validates its structure and typed fields in resumable,
work-charged steps.
Each Chapter, Edition or AttachedFile uses its first UID child. Repeated UID
children remain visible in the raw document, and distinct parents must have
distinct UIDs within each namespace.
The `ids` module names document kinds, Info's date and duration, attachment
fields, and the legacy tag language for raw element access. It also names
the four tag target IDs accepted by `metadata::Targets::uids`.
An EBML string ends at its first NUL (RFC 8794 §13). Bytes after that NUL remain
part of the source span and work allowance. String validation applies to its value.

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
