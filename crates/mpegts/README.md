# triergon-mpegts

Bounded, incremental MPEG-2 transport stream reader for 188-byte TS and
192-byte M2TS. It is a format-layer crate on top of `triergon-core` (input cursor,
budgets, exact time), `triergon-bitstream` (the section CRC) and
`triergon-framing` (access-unit framing). It frames packets, checks
continuity, assembles PSI sections and PAT/PMT tables, and assembles PES
packets with their raw timestamps. `Reader` composes those source facts with
the existing framers to implement `ContainerReader` over complete access units.
A PES is a byte run, never an access-unit packet. Decoding belongs to the codec
crates. The crate does no I/O. The `mux` module writes a
single-program stream for one video elementary stream ([Writing TS](#writing-ts)).

The crate exposes two views:

- **Source view** (`Reader`, `TransportStream` and its parts). Every value is a wire
  fact: raw 33-bit PTS/DTS, raw PCR, descriptor bytes, source byte ranges.
  Unknown DTS stays unknown.
- **FFmpeg-compatible view** (`compat::pes`, `compat::stream`, `compat::input` and
  the opt-in policies in `ReaderConfig`). It reproduces the packets, positions,
  flags and timestamps of FFmpeg's MPEG-TS demuxer, including its handling of
  damaged and headerless PES. It is fed from the same transport packets and never
  rewrites source facts.

The non-default `reference-trace` feature adds `reference_trace`: comparison-only
projections (`recovery`, `catalogue`, `dvb`).

The `compat::pes` packet types expose feed ownership and admission facts for
owned spans and compact carrier runs. Use `is_corrupt()` to identify damage or
an incomplete payload.

Complete PAT collection checks program numbers in section order. Versions with
more than 64 program entries use a pool-charged, resumable uniqueness check.

The compatible program reader retains a complete PAT or PMT after a retryable
storage refusal. Poll it again after freeing space to resume the same section.

## Usage

```rust
use std::sync::atomic::AtomicBool;
use triergon_core::{
    Budget, Bytes, InputCursor, InputWindow, SourceCapabilities, SourceId, Step, WorkBudget,
};
use triergon_mpegts::{PacketFormat, ParseLimits};
use triergon_mpegts::stream::{TraceEvent, TransportStream};

# let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../playback/tests/fixtures/hls/media-00.ts");
let stream = std::fs::read(path)?; // any transport; the parser does no I/O
let pool = Budget::new(64 << 20)?;
let caps = SourceCapabilities { length: Some(stream.len() as u64), random_access: false };
let mut input = InputCursor::new(&pool, SourceId(1), caps, 64 * 1024)?;
let program = 1;
let mut ts = TransportStream::new(pool.clone(), PacketFormat::Ts188, ParseLimits::default(), program)?;
let cancel = AtomicBool::new(false);
let mut pes_count = 0;
loop {
    match ts.poll(&mut input, &mut WorkBudget::new(1 << 16), &cancel)? {
        Step::Ready(TraceEvent::ProgramMap { map, active: true, .. }) => { /* map.streams */ }
        Step::Ready(TraceEvent::Pes(pes)) => {
            // pes.pid, pes.header.pts_raw33, pes.header.dts_raw33, pes.payload()
            pes_count += 1;
        }
        Step::Ready(TraceEvent::Diagnostic(fault)) => { /* kind, pid, location, error */ }
        Step::Ready(TraceEvent::Finished) => break,
        Step::Ready(_) => {} // transport packets, sections, PAT, timeline
        Step::NeedInput(req) => match stream.get(usize::try_from(req.offset)?..) {
            Some(rest) if !rest.is_empty() => {
                let bytes = Bytes::copy_from_slice(&pool, &rest[..rest.len().min(req.maximum)])?;
                input.provide_owned(InputWindow::new(req.source, req.token, req.offset, bytes)?)?;
            }
            _ => input.finish(req.source, req.token)?,
        },
        Step::Yield => {}
        Step::End(_) => ts.end_of_source()?, // only at logical end of media
    }
}
assert!(pes_count > 0);
# Ok::<(), Box<dyn std::error::Error>>(())
```

`examples/mpegts_packets.rs FILE [PROGRAM]` prints the streams and PES packets of a
file. It retains at most three transport access hints per PID.

| Task | Entry points |
| --- | --- |
| Complete source access units | `Reader`, `ReaderConfig`, `ContainerReader` |
| Whole stream, one program | `TransportStream::{new, new_with_namespace}` |
| One HLS segment (TS188, in-band PAT/PMT) | `TransportStream::new_single_program_segment`, `compat::pes::TransportFeed::segment` |
| Sequential TS188 playback input | `compat::pes::TransportFeed::progressive` |
| Packets only | `transport::{parse_transport, TransportFramer, SliceTransportFramer, TransportInspector}` |
| Continuity | `transport::Continuity::observe` → `ContinuityOutcome` |
| PSI | `psi::{SectionAssembler, PatReader, PmtReader, PatCollector}` |
| Track classification | `psi::ElementaryStream` implements `triergon_core::container::TrackInfo` |
| Descriptors | `psi::Descriptor::{registration, languages, avc_video, hevc_video, dvb_ac3, dvb_eac3, dvb_subtitling, dvb_dts_hd}` |
| Stream codec | `psi::ElementaryStream::{codec, dvb_descriptor_codec}` → `triergon_core::CodecId` |
| PES | `pes::PesAssembler` → `Pes`, `PesHeader::{raw_pts_time, raw_dts_time}` |
| Timestamps | `clock::source_timestamp` with `clock::SourceTimePolicy`, or `transport::Pcr::raw_time` for raw PCR time |
| FFmpeg-compatible PES | `compat::pes::DemuxObserver::{new_registered, new_private_audio, new_hls_private_audio, new_dvb_subtitles}`; `compat::pes::PesCutter` → `CutPes` for one PID of any stream type |
| One selected program with source-confirmed PES faults | `compat::pes::SelectedProgramRecovery`, with physical entity and logical EOF confirmations |
| FFmpeg-compatible streams | `compat::stream::{ProgramReader, codec, configuration, is_video}`: programs, stream codecs (adds 0x81, 0x87, 0x90 and DVB tags outside a DVB namespace) and subtitle configuration |
| FFmpeg-compatible clock | `compat::pes::DemuxClock::{project_header, place}`, `compat::pes::pcr_bounded_pts` (teletext PTS) |
| FFmpeg-compatible start position | `compat::input::InputBootstrap` → `InputContext::basis` (`PositionBasis`) |

`TransportStream::selected_program()` returns the selected program number.
When the stream discovers its program, the value is `None` until a complete
PAT establishes the selection.

`DemuxObserver::for_program_map` binds a requested carriage against an active PMT.
`ProgramAudio` chooses the descriptor rules for private audio.

A PMT track reports the codec named by its stream type. For private PES data in a
transport identified as `DescriptorNamespace::Dvb`, the first descriptor that names
a codec identifies the track. Unidentified tracks retain their tag in `CodecId::Other`.
`poll_compact` coalesces null-packet runs; the feed
polls on `TransportFeed` hand PES
continuations directly to a `compat::pes::DemuxObserver`.
The owned `DemuxPacket` and
`CompactDemuxPacket` share the same PES boundaries, timestamps and source facts.
`spans` holds the owned span table or the compact payload in the respective form.
`DemuxClock::project_feed` places either feed packet on the same program clock.

The PAT collector publishes only after accounting for every numbered section.

In the active program, `ProgramStream::language` returns the first well-formed
ISO 639 code from the PMT in source order. The descriptor iterator preserves
every coded language and its role.

`psi::PrivateAudioCarriage` identifies AC-3 and E-AC-3 from the supplied PMT
descriptor loops. `transport::PcrPolicy` selects how the transport checks
PCR reserved bits. Its default checks the wire syntax.

`TransportFramer` reads an `InputCursor`. `SliceTransportFramer` accepts
successive slices and checks the final packet boundary at logical EOF.

## Access units

`Reader::new(&pool, source, capabilities, ReaderConfig::default(), input_window)`
opens a sequential TS188 source. Set `ReaderConfig::format` for M2TS192, and
`program` to select a program explicitly. Without a selection, the PAT must
contain exactly one media program. `ContainerReader` supplies the normal
input-window, work, cancellation, backpressure and reset protocol.
`Reader::new_with_packet_tracks` restricts framing and packet events to chosen
elementary PIDs; track metadata, PES and transport diagnostics remain visible for
every stream.

| Carriage | Signalling | Access unit |
| --- | --- | --- |
| AVC, HEVC | stream types `0x1b`, `0x24` | Annex B access unit |
| MPEG-1/2 video | stream type `0x01` or `0x02`, aligned finite PES, up to 175 payload bytes | `reader::MpegVideoPicture` |
| MPEG-1/2 audio Layer I–III | stream types `0x03`, `0x04`, PES IDs `0xc0`–`0xdf` | `MpegAudioFrame` |
| AAC-LC in ADTS | stream type `0x0f` | single-block ADTS frame |
| LATM in LOAS | stream type `0x11`, PES IDs `0xc0`–`0xdf` | `LoasFrame` (multiplex element opaque) |
| AC-3, E-AC-3 (DVB) | `0x06` with descriptor `0x6a` / `0x7a` | `Ac3AccessUnit` |
| AC-3, E-AC-3 (ATSC) | `0x81` / `0x87` under `DescriptorNamespace::Atsc`, PES ID `0xbd` | `Ac3AccessUnit` |
| DTS core | `0x06` with DVB descriptor `0x7b`, or `ReaderConfig::unlabelled_dts_core` | `DtsAudioFrame` |
| DTS-HD | `0x06` with DVB DTS-HD descriptor | `DtsAudioFrame` or `DtsExtensionFrame` |
| DVB subtitles | `0x06` with descriptor `0x59`, PES ID `0xbd` | `AccessUnit::DvbSubtitle` |

- **MPEG audio** frames may span PES; free-format frames are confirmed by two
  consecutive frame spacings.
- **E-AC-3** (DVB) groups one independent substream with up to eight dependent
  syncframes, at most 36,864 bytes by default. ATSC assembles six blocks from
  one or more independent syncframes and their dependents within one finite PES.
- **DTS** frames normal core frames, a core-bearing DTS-HD unit per aligned finite
  PES, or one to four extension substreams without a core, checking substream
  order, extents and header CRC; asset payloads stay opaque.
- **DVB subtitles**: one finite, aligned PES with PTS is one unit; the wrapper and
  end marker are validated, segments are not decoded.

Other streams emit `ReaderEvent::Unsupported`; their PMTs and PES remain source events.

Set `ReaderConfig::probe_unlabelled_dts_core` to admit one descriptor-free
private-data route in a program with empty program descriptors. The first
`private_stream_1` PES must start with two complete canonical big-endian DTS
core frames whose sample-rate, channel-mode and block-count fields agree.
The probe charges bounded work, preserves the original table and PES facts
and applies again at framing resets. A failed initial probe reports the
route as unsupported and later PES cannot rescue it.

Select MPEG video to read one complete MPEG-1 I or MPEG-2 I, P or B picture
from an aligned finite PES of at most 175 payload bytes. A picture may span
multiple carriers. The packet retains the original clocks and source ranges.

### Packets, events and timing

`Packet` implements `PacketInfo` and retains its PMT, source configuration epoch,
framer syntax and the PES events it intersects (`sources()`, with all physical
source and header ranges). Cloning a packet shares its charged storage.
`Packet::sample_duration` gives the exact audio sample span; the neutral 90 kHz
duration stays absent when it cannot represent that span exactly.

Framed observations carry a `FramedSource` with the bytes, track, source ranges
and clock. Its `ObservationKind` identifies what the reader found. Complete
access units expose the same provenance through `Packet`. An Annex B
`AccessUnit::Video` carries the original NAL facts and the complete source
envelope through `VideoAccessUnit::bytes()`.

The raw PTS and DTS accessors return exact times in the 90 kHz clock when
the fields are present. The raw PCR accessor returns exact time in the 27 MHz
clock. Raw time accessors do not unwrap the source clock.

A PES time anchor applies once, to the first access unit whose start code or sync
byte is at or after that PES start. `PacketClock` retains raw timestamps, the
source clock key and lifting status. `SourceTimestamp::exact()` exposes the
resolved time. The default `time_policy` lifts timestamps in period zero
(`RelativeEpochZero`). `Unanchored` and bounded policies are available.
Missing DTS and unanchored per-frame timestamps stay absent; quarantined source
clocks keep their raw fields with lifted values unresolved.

Source events arrive in order: `ReaderEvent::Transport` (each complete carrier),
`Continuity`, `Source` (other trace events) and track catalogue changes with the
PMT event that publishes them. Other events a caller handles:

| Event | Meaning |
| --- | --- |
| `Interrupted` | a table, clock or byte-run boundary cut unpublished elementary bytes |
| `InterruptedPes` | a completed PES whose header predates a program boundary |
| `FramedObservation` with `ObservationKind::VideoHeaders` | an Annex B group without an admitted picture |
| `Unsupported` | no framer for this stream |
| `FramedObservation` with `ObservationKind::IncompleteAudio`, `DvbSubtitlePrefix` | EOF reports, only under the opt-in policies below |
| `UnframedVideo`, `UnframedAudio` | an unframed byte run that the source ended, only under the opt-in policies below |
| `FramedObservation` with `ObservationKind::AdtsFragment`, `RecoveredAdts`, `LatmPes` | FFmpeg-compatible packet boundaries, only under the opt-in policies below |

Logical EOF drains the framers before the original `Finished` event and the final
`Step::End`. Closing the reader releases its storage and packet selection
permanently. Packets and events remain usable after close or reset.

`Reader::step_with_carriers` additionally passes each transport and continuity
observation to a borrowed callback in source order. `TransportObservation::to_packet`
retains a carrier.

### Entities

For an ordered stream (for example HLS segments), call `Reader::finish_entity`
with the final input token and the next entity's source ID and capabilities.
`EntityTransition::Contiguous` carries tables, continuity, partial PES and
access-unit state forward; `Discontinuity` reports unfinished access units and
waits for the next PAT and PMT. Source ranges keep each entity's physical
coordinates. Call `finish` on the last entity.

### Seeking

`Reader::request_seek` scans one seekable, length-known entity for the last
eligible access unit with the greatest presentation time at or before the target:
an AVC or HEVC random-access picture with resolved timing; a timestamped AAC-LC
frame in ADTS or LOAS (with a complete in-band configuration), AC-3, E-AC-3 or MPEG
audio frame (Layer III with an empty bit reservoir); a DTS core frame needing no
decoder history; or a DTS-HD XLL entry (construction 17, or 14 with a separate
core) with one extension-zero asset, its own static setup, sync at offset zero, no
decoding delay or smoothing buffer and a valid common-header CRC.

An `Event::Seek` precedes the landing and carries the discard time for
`PlaybackPreroll`; dependent frames follow as preroll with their original bytes,
clocks and source ranges. The caller supplies decoder setup. The scan is bounded by
`ReaderConfig::maximum_seek_scan_bytes` (64 MiB by default). Set it to
`None` to disable seeking.
Seeks across selected-track source epochs and ambiguous clock wraps are refused.
An unindexed LOAS seek checks the envelope layout for potential landings through
the target time. The scan still observes later clocks and preserves later
packets in the output suffix.

Use `request_seek_with_options` to set the scope of a seek.

| Option | Effect |
| --- | --- |
| `epochs` | Select one clock and configuration pair from `Packet::epochs()`. |
| `entities` | Scan an ordered `SeekEntity` plan. The byte bound covers all entities. |
| `index_entries` | Cache a nonzero, bounded number of distinct landing times. |

Explicit-epoch seeks replay from the start, publishing the original tables, clock
transitions and selected-epoch video header observations before the landing. An index is reused
only for the same track, epoch pair and ordered source IDs and lengths; otherwise,
or when its limits are exhausted, the reader scans. Reset or close discards it.
Sources must remain stable between requests. For one clear entity with a single
Layer I/II, AVC or HEVC stream, the index can also hold restart checkpoints at
in-band PAT/PMT carriers; a later seek compares those carriers byte for byte and
reads no earlier bytes. Other landings replay the entity prefix.
`SeekReceipt::replays_from_start` is true when delivery skips no packets before
the landing.

A LOAS envelope with an in-band version-zero AAC-LC configuration can
be a seek entry. The reader accepts one program and layer with 1–64 nonempty
subframes and preserves the complete envelope and its source ranges.

Construction-14 DTS-HD seeking also accepts a complete core and aligned XLL
asset with static mode-zero navigation and component mask `0x201`. The core
must have clear predictor history and the XLL recovery header must validate.

The picture seek corpus includes an AVC to HEVC change on one TS188 PID.
Playback preroll retains the in-band HEVC parameter sets and emits all
twelve pictures through EOF. The [case](../../harness/features/mpegts-previous-picture/corpus.json)
records its clocks, source positions and packet digest.

### Opt-in policies

| `ReaderConfig` field | Non-default choice |
| --- | --- |
| `audio_eof_policy` | `Report`: unfinished audio at logical EOF is reported as `ObservationKind::IncompleteAudio` |
| `unframed_video_policy` | `Report`: an AVC/HEVC byte run without an Annex B start code becomes `UnframedVideo` when the source ends it, at logical EOF or at a fault, signalled discontinuity, clock epoch or table change (`UnframedVideo::ended_by`) |
| `dvb_subtitle_tail_policy` | `Report`: a PES with an unfinished final segment yields its complete segments as `ObservationKind::DvbSubtitlePrefix` |
| `unframed_audio_policy` | `Report`: one opaque private-audio PES without a syncword becomes `UnframedAudio` when the source ends its byte run |
| `adts_packet_policy` | `ReportFragments`: FFmpeg's parser framing, with opaque bytes as `ObservationKind::AdtsFragment` |
| `adts_pes_policy` | `ReportUnbounded`: assemble zero-length ADTS PES (a H.222.0 §2.4.3.7 violation) |
| `latm_packet_policy` | `PreservePes`: one `LatmPes` per validated PES |
| `pcr_policy` | `IgnoreReservedBits`: accept PCRs with incorrect reserved bits |
| `descriptor_namespace` | `Dvb` or `Atsc`: interpret private descriptors and stream types |

## FFmpeg-compatible view

`compat::pes::DemuxObserver` cuts the transport packets of one selected PID
(`DemuxScope`: program, PID, stream type and stream ID) into the packets FFmpeg's
demuxer emits, beside the strict source view. A `DemuxPacket` may be partial and
says why it ended. Convert a fresh registered observer with
`into_compact()` to poll `CompactDemuxPacket` carrier runs. A feed that
admits either representation uses `FeedObserver` and receives `FeedPacket`.
Carriages: `RegisteredCarriage` (AVC, HEVC, AAC ADTS and LATM),
`PrivateAudioCarriage` (AC-3, E-AC-3; `is_signalled_by_dvb_descriptor` tells the PES
private data entries a DVB AC-3 or enhanced AC-3 descriptor signals) and
`DvbSubtitlesDescriptors`. `PesCutter`
cuts any stream type, including PGS (`0x90`), teletext and caption-carrying video.
A refused publication at a new unit start or during `PesCutter::finish` leaves
the pending PES available after storage is released. Finite PES charge the shared payload owner
with their declared payload capacity before the first payload bytes. A body
reservation refusal leaves a split-header carrier available for retry.
`pcr_bounded_pts` saturates its upper tick at `u64::MAX`.
`DemuxClock` places timestamps in the demuxer's 33-bit interval beside the raw
values. Contexts outside the observed profile return `Error::Unsupported`.

A finite input binding requires a unique packet grid. A bound observer can
continue into an entity whose declared byte length exceeds the target's
pointer width. The declared length bounds byte positions without retaining
the entity in memory.

Opt-in fault handling, each requiring the actual source diagnostic before output
and never reconstructing source clocks or validated PES:

- `TransportFaultRecovery` (with `PesFaultPolicy`) extracts complete finite AVC PES
  from TS188 carriers with one TEI or scrambling fault, isolated timing-header
  faults, checked PCR/OPCR rejections, a signalled PCR discontinuity
  (`confirm_source_timeline`) or a final partial carrier (`TransportTailConfirmation`).
  `RecoveredPes::Faulted` carries the source fault, original carrier, encoded PES
  header and charged payload ranges. `DemuxClock::project_pes_fault` places its encoded PTS.
  `TransportFaultRecovery::for_selected_program` binds a drained observer
  to the only supported stream in an active PMT and enables these isolated
  recoveries. A PMT outside that scope returns `PROGRAM_LEVEL_READER_REQUIRED`.
- With `reference-trace`, `RecoveryObserver` also reports `PesFaultPacket` for a
  checked AVC carrier rejected solely for an OPCR without a PCR.
- `MalformedInputCompletion` reports AVC carriers with reserved adaptation control,
  an adaptation overrun, an invalid PES start code or an overlong PES header.
- `PacketCompletion` confirms that an input held only control traffic: PAT, PMT,
  null and no-payload carriers (`NoMediaConfirmation`: the entity, its length, its
  carrier count and the source context at its end). Configured counts of carriers,
  PAT facts, PMT routes and diagnostics return `Policy` at their bounds.
- `compat::annex_b::ContinuityReader` and `compat::opaque_video::OpaqueRecovery`
  report unframed video runs through continuity changes or a replayed fault.

`SelectedProgramRecovery` routes ordered source events into the bound recovery
and owns the independent PES clock across source discontinuities. It also
classifies issued malformed-input events through its own bound observer.

## Writing TS

`mux::Muxer` writes 188-byte packets for one video elementary stream, one PES per
picture:

```rust
use triergon_mpegts::mux::{MuxConfig, Muxer};

let picture: &[u8] = &[0, 0, 1, 0xb3, 1, 2, 3]; // one coded picture
let mut muxer = Muxer::new(&MuxConfig::default())?;
let mut out = Vec::new();
muxer.write_picture(picture, 3000, 0, true, &mut out)?; // 90 kHz PTS and DTS.
assert_eq!(out.len() % 188, 0);
# Ok::<(), triergon_core::Error>(())
```

- Tables: PAT, PMT and a DVB SDT with one service descriptor (ETSI EN 300 468),
  version 0, serialised once at `Muxer::new`. An SDT longer than one packet continues
  in the next packets of its PID. The SDT is repeated every 500 ms and
  PAT/PMT every 100 ms of PCR time; PAT/PMT also precede a key picture that follows
  a non-key picture.
- PES: stream_id 0xE0, unbounded length, PTS and DTS. The first packet's
  adaptation field carries PCR = DTS·300 and, on key pictures, the
  random_access_indicator. Stuffing goes into the final packet's adaptation field.
  `TransportStream` reads the output back: the source view accepts unbounded PES
  on video stream types (0x01, 0x02, 0x1b, 0x24).
- `MuxConfig::default()`: transport_stream_id 1, original_network_id 0xFF01,
  program 1, PMT PID 0x1000, video PID 0x0100, stream type 0x01, provider
  "Triergon", service "Service01".
- Names: printable ASCII is written as it is; other text as UTF-8 behind the 0x15
  selector of EN 300 468 Annex A.
- `Muxer::new` returns `Error::Invalid` for names with control characters,
  encoded names longer than 252 bytes together (one service descriptor), program
  number 0, a PMT or video PID outside 0x0020–0x1FFE, equal PMT and video PIDs, and
  stream types other than 0x01, 0x02 and 0x1b.
- `write_picture` accepts signed 90 kHz timestamps and wraps them to 33 bits
  on the wire. DTS must be within `i64::MIN / 300..=i64::MAX / 300`. A DTS
  outside that range returns `Invalid` before the muxer or output advances.
  The tables and output allocate outside a `Budget`.

| Item | FFmpeg 9.0.2 | `mux` | Reason |
|---|---|---|---|
| PMT stream type | 0x02 | 0x01 by default, 0x02 selectable | H.222.0 Table 2-34 reserves 0x02 for constrained-parameter 11172-2 video |
| SDT provider | "FFmpeg" | "Triergon" by default, selectable | do not claim another implementation's identity |

## Limits

`ParseLimits` (transport) defaults: section bytes 4096 (3–4096), PES bytes 16 MiB,
source spans 4096, programs 64, streams 64, descriptors 256.
The PAT collector retains at most two current versions at once. A third
reaches the concurrent PAT version policy. Configured count bounds return
`Error::Policy`. Byte bounds return `Error::Limit`, with the requested and maximum byte counts.
A section length beyond H.222.0's own bound (1021 bytes for PAT and PMT, 4093 for other
sections) is `Error::Invalid`; `section_bytes` set below that bound returns `Limit`.

`ReaderConfig` adds: audio syncframe 8192 bytes, DTS-HD PES 65,535 bytes, video NAL
4 MiB and access unit 8 MiB (1024 NALs), 4096 PES per access unit, a
64 KiB elementary input window and the 64 MiB seek scan. The reader has no
default track-wide access unit count. Set `ReaderConfig::maximum_access_units` to
cap individual track lanes. Codec-specific framing limits remain in effect.

`compat::input::InputBootstrap` inspects at most 16 KiB of a finite input's initial
window (`MAX_BORROWED_BYTES`) and exactly 8192 bytes for an M2TS prefix
(`M2TS_PREFIX_BYTES`); a larger window fails with `Limit`.

All storage is charged to one shared `Budget`; an emitted `Bytes` charges its
whole backing allocation.

## Recovery from nonconforming input

The source view never repairs input. Every fault is one `TraceEvent::Diagnostic`
(kind, PID when known, location, error) and the stream keeps going; what it drops
and where it resumes is fixed per fault:

| Input | Diagnostic | Dropped | Resumes at |
|---|---|---|---|
| A packet position without a sync byte (`0x47`) | `Transport`, `TS sync byte` | that carrier, every partial section and PES | the next position of the original 188/192-byte grid; the reader never searches for a new sync position |
| A final partial carrier | `Transport`, `Truncated` | the partial carrier | — |
| Reserved `adaptation_field_control`, an adaptation field longer than the packet, invalid PCR reserved bits or extension (unless `ReaderConfig::pcr_policy` ignores the reserved bits), an OPCR without a PCR | `Transport` | that carrier, every partial section and PES | the next carrier |
| A set transport error indicator, a scrambled payload | `Transport` on the PID | that carrier and the PID's partial PES or section | the next payload unit start of the PID |
| A continuity counter gap, or a repeated counter on a packet that is not a copy of the one before it (H.222.0 §2.4.3.3: byte for byte, its PCR apart; a changed OPCR is a change) | `Continuity` on the PID | the PID's partial PES or section | that packet when it starts a payload unit, else the next payload unit start |
| A third copy of a packet | `Continuity` on the PID | the copy and the PID's partial PES or section | the next payload unit start |
| A second copy of a packet (H.222.0 §2.4.3.3) | none | the copy | — |
| A counter break that `discontinuity_indicator` announces (§2.4.3.5) | none; `Continuity` `SignalledDiscontinuity` | the PID's partial PES or section | that packet |
| A PES without the start code, with forbidden `PTS_DTS_flags`, zero marker bits, a header beyond its declared length, or zero length on a non-video stream | `Pes` on the PID | the whole PES | the next payload unit start |
| A finite PES whose last carrier holds bytes past its declared length (H.222.0 §2.4.3.7) | `Pes` on the PID, after the PES itself | the bytes past the declared length | the next payload unit start |
| A PES or section cut off at the end of the source | `Pes` or `Psi`, `Truncated` | the partial PES or section | — |
| A PSI section with a bad CRC, length, pointer or stuffing, a malformed PAT or PMT, a descriptor overrunning its loop, a PMT section other than 0 of 0 | `Psi` | the section | the next section |
| A signalled PCR discontinuity | `TraceEvent::Timeline` (new clock epoch) | partial PES of the program | the carrier that brought the new PCR |

PAT and PMT sections and the AVC and HEVC video descriptors in them are read whatever
their reserved bits hold (H.222.0 §2.1 leaves those bits to the encoder): a malformed PAT
or PMT is one whose lengths, section numbers or PIDs are out of range.

The access-unit `Reader` adds one rule: it publishes complete access units only,
and a PES is not one. Bytes of a track's elementary run that a fault, a clock
epoch or a table change cuts before they complete an access unit are reported as
`ReaderEvent::Interrupted` with their extent in the track's concatenated payload;
the PES that carried them are still delivered as source events. Without the
opt-in policies above, a PES whose payload is not the track's framing syntax
(for example AVC bytes before the first start code) fails the reader with
`Invalid`.

With `UnframedVideoPolicy::Report`, a run of complete PES that holds no start
code at all is not a cut access unit. The reader reports it whole as
`UnframedVideo` before the event that ends the run, which `ended_by` names: a
fault on the PID or on the carrier grid, a signalled discontinuity, a new clock
epoch, a table change, or the first PES of another byte run. Only what the
source view delivered as complete PES is in it; the faulted carrier and a
partial PES are not. A discontinuity the caller declares
(`EntityTransition::Discontinuity`) is a flush: it reports what the reader held
as `Interrupted`. A run that ends inside the stream is copied at once; when
the pool refuses the copy, the reader counts what it holds itself, the open
stream included, and reports `Limit` when the run can never fit beside that and
`Backpressure` when output the caller holds is in the way.

The FFmpeg-compatible `DemuxObserver` cuts what the demuxer cuts and refuses what
its profile does not cover: a carrier with a transport error or scrambling returns
`Unsupported` unless `TransportFaultRecovery` confirms the source fault first; a PES
whose header fails its start code or length is dropped with its continuations up to
the next payload unit start. A PCR discontinuity on its PID in a carrier that starts
a PES begins a new time base: the packet before it ends there, and the observer
follows the source to the next clock epoch at the first carrier of that epoch, so
packets emitted from then on carry it. One in a carrier that continues a PES returns
`Unsupported` (a PES does not span a change of time base); inside a
`TransportFaultRecovery` every clock boundary waits for `confirm_source_timeline`.

A shared source event lends a `SourceEventView`, preserving its PAT, program map,
validated PES or reported length-zero ADTS classification. Packet payload and
clock provenance use `PesSource` and borrow their original packet with `pes()`.
This shares the original charged storage even after reset.

## Errors

An `Internal` error identifies an inconsistent parser state. Source syntax
faults retain their input error classes.

- **Assemblers.** The standalone section and PES assemblers keep a fault sticky until
  `discard`.
- **Backpressure and limits.** A rejected push returns the original bytes.
  `Backpressure` means caller-held output must be released; retry after releasing,
  not in a loop. A request that cannot fit the pool by itself returns `Limit`. The
  reader also counts what it holds itself when a PES of the stream grows, at the end
  of the source, for an unframed run and when an Annex B access unit cannot be
  copied. The audit returns `Limit` when the request can never fit beside those
  owners. It also includes the full charged capacity of the retained PES tables when
  materializing a PES-backed MPEG video or DVB subtitle unit. Shared source event
  allocations report the pool's current backpressure.
- **Cancellation.** Cancellation and backpressure preserve pending input.
- **Clocks.** Invalid PCR signalling sets `clock_is_quarantined()` until an
  explicit `discontinuity()`. A signalled PCR discontinuity with a new PCR starts a
  new clock epoch (`TraceEvent::Timeline`) and drops partial PES.
- **Entities.** `media_entity_end` does not flush a PES; only `end_of_source()` at
  logical end of media does. A caller `discontinuity()` (for example an HLS
  discontinuity tag) advances clock and configuration epochs and resets PSI.
- **Truncation.** Unfinished audio at EOF and an overlong final DVB subtitle
  segment return `Truncated` unless the matching policy is selected.

## Scope limits

- Resynchronisation and packet-size auto-detection in the source view.
- PES output for more than one program; SI tables beyond PAT/PMT (packets are
  still reported); descrambling; Blu-ray signalling; other ATSC signalling.
- MPEG-1/2 pictures outside the aligned short-PES profile, MPEG-2.5 audio,
  other DTS-HD seek layouts.

## Conformance

- ITU-T H.222.0 (08/2023): §2.4.3 (transport packet, adaptation field, PES), §2.4.4
  and §2.6 (PSI and descriptors), Annex A (CRC-32); epochs per §2.4.3.5, §2.4.4.9–10.
- ETSI EN 300 468 §6.2.41, Annexes D and G; ETSI TS 101 154; ETSI EN 300 743 §§6.2,
  7.2; ATSC A/53 Part 3 §5.5.2, §5.7; A/52 Annex E §2.3.1, Annex G §3.3.
- ETSI TS 102 114 V1.6.1 (DTS, DTS-HD; seek recovery per §7.5.3.4, §8.3.1, §8.5 and
  Annex G.3.1); ISO/IEC 14496-3 §1.7.2 (LOAS); RFC 8216 (entity boundaries).

`Pcr::ticks_27mhz` gives the exact raw clock count in a `u128`.
The full public range of base and extension fields fits in that count.

The comparison catalogue reports configured counts of programs, streams,
descriptors and retained source records as `Policy`.

## Verification

The [original-input controls](../../harness/fate/README.md) check source
program discovery events, PMT replacement, encoded clocks, PES payload ranges
and diagnostics for unaligned input.

Integration tests use independently authored streams in `tests/data/` (listed in
`tests/data/manifest.json`). The DTS seek inputs are authored with
`cargo xtask fixture transport-dts-seek --record REFERENCE`. The comparison
contracts are `harness/features/mpegts-*/contract.json`; results are in
[docs/status.md](../../docs/status.md).

- The [PSI comparison](../../harness/features/ts-psi-readers/contract.json) checks
  current table versions, program membership, language flags and DVB services on
  TS188 and M2TS192.
- The [PES assembler comparison](../../harness/features/ts-pes-assembler/contract.json)
  checks retained partial headers against transport payload bytes and compares
  the assembled packets, timestamps and payload with the demux reference.
- The [observer comparison](../../harness/features/ts-observer-forms/contract.json)
  checks each owned and borrowed span against its input carrier and checks the
  source context and ordering returned by the compact cursor.
- The [catalogue comparison](../../harness/features/ts-catalogue/contract.json)
  checks retained section and carrier bytes and the source evidence for each
  PSI compatibility policy alongside the strict program and stream rows.
- The [recovery comparison](../../harness/features/ts-recovery-trace/contract.json)
  checks selected PAT associations and PMT bindings, encoded and diagnostic header
  fields, timestamp intervals and the recovered packet clocks.
- The [continuity reader comparison](../../harness/features/ts-reader-container/contract.json)
  checks the pending request, closure, physical source end and residue evidence
  alongside the packet result.
- The [source polling comparison](../../harness/features/ts-source-poll/contract.json)
  checks the five poll forms against original PSI, continuity counters, null
  carriers, selected PCR clock boundaries and physical entity ends.
- The [reader view comparison](../../harness/features/ts-reader-views/contract.json)
  checks track signalling against PMT carrier bytes and reconstructs the reported
  opaque or incomplete elementary ranges from the retained PES payload.
- The [fault and completion comparison](../../harness/features/ts-fault-facts/contract.json)
  checks physical ends, discarded carrier syntax and recovered source spans
  alongside the paired packet and terminal results.
- The [mux read-back comparison](../../harness/features/ts-mux-readback/contract.json)
  checks the table cadence, continuity, PCR and PES headers, stuffing and coded
  picture bytes on the original transport stream before the reference demuxes it.

The [six-block ATSC E-AC-3 contract](../../harness/eac3-proof.md) describes the
comparison of grouped packets, their source clocks and their payloads.
