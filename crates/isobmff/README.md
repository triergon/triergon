# triergon-isobmff

Bounded, incremental reader for ISO base media files: MP4, QuickTime MOV and
fragmented MP4. It is a format-layer crate built on `triergon-core` (input
cursor, budgets, exact time) and uses `triergon-framing` for the AAC, AC-3 and
Opus configuration parsers its FFmpeg-compatible encoded views read. It parses
boxes, sample tables, fragments, edit lists and seek indexes, and reads sample
payloads by byte range. It does no I/O of its own, decodes no codec, and does not
apply edits to presentation.

`Reader` implements the core `ContainerReader` over the source view, so the crate
works in generic code and inside `triergon::AnyReader`. The parts below stay
available for finer control. The crate exposes two views of the same file:

- **Source view** (`BoxReader`, `SampleTable`, `FragmentIndex`, `SampleReader`,
  seek planners). Every value is a wire fact: original sample ordinals, byte
  ranges, raw composition-offset bits and exact clocks. Unknown clocks stay
  `None`.
- **FFmpeg-compatible view** (`compat::mov`). It reproduces the packet order,
  timestamps, flags and seek behaviour of FFmpeg's MOV demuxer run with
  `+noparse+nofillin`. The `compat::mov` documentation names the FFmpeg
  revision it reproduces.

## Features

- `reference-trace` (off by default): values that only make sense when comparing
  traces with FFmpeg, such as its return codes, log lines and models of its input
  layer, under `reference_trace::mov`. `examples/isobmff_consumer_worker/main.rs` needs it.

## Usage

All parsers are polled. Each `poll` takes a `WorkBudget` (and usually a cancel
flag) and returns `Yield`, a result, or `Step::NeedInput` for the shared
`InputCursor` to satisfy.

Read every packet through the neutral container reader:

```rust
use std::sync::atomic::AtomicBool;
use triergon_core::container::{ContainerReader, Event, PacketInfo};
use triergon_core::source::InputReceiver;
use triergon_core::{Budget, Bytes, InputWindow, SourceCapabilities, SourceId, Step, WorkBudget};
use triergon_isobmff::{Reader, ReaderLimits};

# let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/r-multitrack.mov");
let file = std::fs::read(path)?; // any transport; the reader does no I/O
let pool = Budget::new(64 << 20)?;
let caps = SourceCapabilities { length: Some(file.len() as u64), random_access: true };
let mut reader = Reader::new(&pool, SourceId(1), caps, ReaderLimits::default(), 64 * 1024)?;
let cancel = AtomicBool::new(false);
let mut bytes_read = 0;
loop {
    match reader.step(&mut WorkBudget::new(1 << 16), &cancel)? {
        // packet.track(), packet.pts(), packet.dts(), packet.random_access(), packet.sample()
        Step::Ready(Event::Packet(packet)) => bytes_read += packet.payload().len(),
        Step::Ready(_) => {} // root boxes, tracks becoming available, seek receipts
        Step::NeedInput(req) => match file.get(usize::try_from(req.offset)?..) {
            Some(rest) if !rest.is_empty() => {
                let bytes = Bytes::copy_from_slice(&pool, &rest[..rest.len().min(req.maximum)])?;
                reader.provide(&InputWindow::new(req.source, req.token, req.offset, bytes)?)?;
            }
            _ => reader.finish(req.source, req.token)?,
        },
        Step::Yield => {} // step budget spent
        Step::Backpressure(_) => {} // drop retained packets, then step again
        Step::End(_) => break,
    }
}
assert!(bytes_read > 0 && !reader.tracks().is_empty());
# Ok::<(), Box<dyn std::error::Error>>(())
```

Read one sample through the box and sample readers:

```rust
use std::sync::atomic::AtomicBool;
use triergon_core::{
    Budget, Bytes, Error, InputCursor, InputRequest, InputWindow, SourceCapabilities, SourceId,
    Step, WorkBudget,
};
use triergon_isobmff::{
    BuildStatus, Limits, Next,
    boxes::{BoxEvent, BoxReader, BoxView},
    payload::SampleReader,
    table::SampleTableBuilder,
};

# let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/r-multitrack.mov");
let file = std::fs::read(path)?; // any transport; the parsers do no I/O
let pool = Budget::new(64 << 20)?;
let caps = SourceCapabilities { length: Some(file.len() as u64), random_access: true };
let mut input = InputCursor::new(&pool, SourceId(1), caps, 64 * 1024)?;
let cancel = AtomicBool::new(false);
let mut work = WorkBudget::new(1 << 16);
let supply = |input: &mut InputCursor, req: InputRequest| -> triergon_core::Result<()> {
    match file.get(usize::try_from(req.offset).map_err(|_| Error::Overflow)?..) {
        Some(rest) if !rest.is_empty() => {
            let bytes = Bytes::copy_from_slice(&pool, &rest[..rest.len().min(req.maximum)])?;
            input.provide_owned(InputWindow::new(req.source, req.token, req.offset, bytes)?)
        }
        _ => input.finish(req.source, req.token),
    }
};

// Top-level boxes: retain `moov`, note where `mdat` holds the media.
let mut boxes = BoxReader::new(&input, 16 << 20)?;
let (mut moov, mut mdat) = (None, None);
loop {
    match boxes.poll(&mut input, &mut work, &cancel)? {
        Step::Ready(BoxEvent::Header(h)) if &h.kind == b"moov" => boxes.read_metadata(&input)?,
        Step::Ready(BoxEvent::Header(_)) => boxes.skip(&mut input)?,
        Step::Ready(BoxEvent::Metadata(raw)) => moov = Some(raw),
        Step::Ready(BoxEvent::Skipped(h)) if &h.kind == b"mdat" => mdat = Some(h.payload_range()?),
        Step::Ready(BoxEvent::Skipped(_)) => {}
        Step::NeedInput(req) => supply(&mut input, req)?,
        Step::Yield => work = WorkBudget::new(1 << 16),
        Step::End(_) => break,
    }
}

// The first track's `stbl`, indexed without reading any media.
let child = |parent: &BoxView, kind: &[u8; 4]| -> triergon_core::Result<BoxView> {
    let mut children = parent.children(0, Limits::default())?;
    loop {
        match children.poll(&mut WorkBudget::new(1 << 16))? {
            Next::Item(b) if &b.header().kind == kind => return Ok(b),
            Next::Item(_) | Next::Yield => {}
            Next::End => return Err(Error::Invalid("missing box")),
        }
    }
};
let trak = child(&moov.ok_or("no moov")?, b"trak")?;
let stbl = child(&child(&child(&trak, b"mdia")?, b"minf")?, b"stbl")?;
let mut builder = SampleTableBuilder::new(stbl, pool.clone(), Limits::default())?;
while builder.poll(&mut work)? == BuildStatus::Yield {
    work = WorkBudget::new(1 << 16);
}
let table = builder.finish()?;

// Every sample: timing from the table, payload read by byte range.
let mdat = mdat.ok_or("no mdat")?;
let mut samples = table.cursor();
loop {
    let sample = match samples.poll(&mut work)? {
        Next::Item(sample) => sample,
        Next::Yield => { work = WorkBudget::new(1 << 16); continue }
        Next::End => break,
    };
    let mut read = SampleReader::new(&mut input, sample, mdat.clone(), 1 << 20)?;
    let packet = loop {
        match read.poll(&mut input, &mut work, &cancel)? {
            Step::Ready(packet) => break packet,
            Step::NeedInput(req) => supply(&mut input, req)?,
            Step::Yield => work = WorkBudget::new(1 << 16),
            Step::End(_) => return Err("source ended inside a sample".into()),
        }
    };
    // packet.sample: ordinal, dts_ticks, cts_ticks, is_container_sync(); packet.payload
}
# Ok::<(), Box<dyn std::error::Error>>(())
```

`examples/isobmff_packets.rs FILE` does this for every track and prints the samples
of all tracks in file order through `PhysicalSampleCursor`.

| Task | Entry points |
| --- | --- |
| Box framing | `boxes::{BoxReader, BoxView, BoxChildren}` |
| Movie/track headers | `movie::{MovieHeader, TrackHeader, SampleDescription}` |
| Regular sample tables | `table::SampleTableBuilder` → `table::SampleTable::{cursor, locate, previous_sync}` |
| Fragments (`moof`/`traf`) | `fragment::{tfhd_track_id, Trex, FragmentBuilder}` → `fragment::{FragmentIndex, OwnedFragmentCursor}` |
| One track, regular + fragments | `interleave::{SourceTrack, TrackSampleCursor}` |
| All tracks in file order | `interleave::PhysicalSampleCursor::new_with_media_extents` |
| Payload bytes | `payload::SampleReader::{new, new_with_shared_window, new_terminal_mdat}` |
| Edit lists | `movie::{EditList, EditEntry}`, `seek::MovieEditLocator` |
| Seek | `seek::{SourceSeekPlanner, MovieSourceSeekPlanner, SourceCompositionLookup}` |
| Segment/fragment indexes | `index::{SegmentIndex, TrackFragmentRandomAccess, MovieFragmentRandomAccessTail}` (`sidx`, `tfra`, `mfro`) |
| Recovery groups | `sample_groups::{RecoveryDescriptions, RecoveryMappings, RecoveryLookup}` (`sgpd`, `sbgp`) |
| Codec configuration | `SampleDescription::extensions`, `config::{AacConfigurationJob, ObjectTypeScan, check_dts_core_description}` |
| QuickTime sound | `quicktime::{SoundDescriptionV0, PcmDescription, PcmSampleReader}` |
| Whole movie | `open::MovieOpen` → `open::Movie`, under `open::OpenLimits`; `new_progressive` stops at the first media after a front movie, `compat::mov::recovery::open_movie` admits terminal media declarations. On a source without random access `new` keeps up to 32 KiB of media that precedes `moov` (`Movie::media_cache`, `open::CachedMedia`); `open::box_reader` and `open::PendingMedia` read the later root boxes and such media for a caller that continues after the open |
| Neutral reader | `Reader`, `ReaderLimits`, `Track`, `Packet`, `ReaderEvent` |
| FFmpeg-compatible packets | `compat::mov::packets::{PacketCursor, StreamView}`, `compat::mov::edits::EditCursor` |
| FFmpeg-compatible seek | `compat::mov::seek::{IndexCursor, SeekJob, GlobalSeekJob}` |
| FFmpeg-compatible recovery | `compat::mov::recovery::{RecoveryTrackHeader, RunRecoveryBuilder, PartialSampleReader}` |
| Encoded tracks | `compat::mov::encoded::EncodedStreamJob`, `compat::mov::edits::EncodedEditJob`; `compat::mov::edits::DemuxEditsJob` plans every edited audio and video track of a movie once and the movie keeps the plans |

Description recovery's read-window setting and modeled initial EOF are available
with `reference-trace`, along with the zero-timescale source clock diagnostic.

`SampleReader::new_with_shared_window` returns a view of a complete sample in an
existing shared input window and retains the window's budget charge; samples split
across windows use a bounded packet buffer.

## Container reader

`Reader::new` runs `open::MovieOpen` over the source and then delivers samples in
ascending byte order across tracks, each track in decode order. It reads under
`ReaderLimits` (largest sample 64 MiB by default) and shares a sample's window where
the whole sample fits in one. How it reads is chosen once, from the source's
capabilities:

| Source | The open reads | Samples are read |
|---|---|---|
| With random access | every root box, wherever `moov` lies; `moov` and each `moof` are retained | by a range request each |
| Without (a pipe) | through the header of the first `mdat`, which `moov` must precede | as their bytes arrive; the bytes between two samples are passed over, and each later `moof` is indexed when the cursor reaches it |

Without random access:

- An `mdat` before `moov` is refused at its header
  (`Error::Unsupported("progressive MP4 needs front metadata")`): its samples would
  lie behind the cursor once `moov` named them. So is a `moof` before `moov`.
- A sample that starts before the read position is
  `Error::Unsupported("sample before the read position needs random access")`: a
  track whose chunks go back in the file, two samples that share bytes, a fragment
  whose samples precede its `moof`. A sample without bytes is delivered wherever the
  cursor is.
- A `moof` and its index are held until their samples are delivered.
  `OpenLimits::fragments` bounds undelivered fragments per track and reports
  `Error::Policy("undelivered fragments per track")` when another would exceed
  the bound. `Reader::media_extents` is the first `mdat`.
- `ReaderEvent::Box` for an `mdat` follows its samples; one of size zero is passed at
  the end of the source, which the reader reads to. Fragment runs can be read
  with a one-unit work grant.
- A confirmed end before a pending sample's bytes arrive is `Error::Truncated`,
  including when the source ends after a complete `moof` and before its media.
- `request_seek` fails with the cursor's `Error::Unsupported("random-access input")`
  and delivery goes on. `reset` restarts at offset zero.

| Neutral item | ISO BMFF source |
|---|---|
| `TrackId` | `track_ID` |
| `MediaKind` | `hdlr` handler; an unlisted handler is `MediaKind::Unknown` |
| `codec_tag` | The first sample entry code |
| `codec` | One mapping from handler and entry code, plus the object type `esds` states for `mp4a`. An unknown entry has `CodecId::Other` and retains its code in `codec_tag` |
| `configuration` | The payload of `avcC`, `hvcC`, `av1C`, `vpcC`, `dac3`, `dec3` or `ddts`; AudioSpecificConfig for AAC; empty if the record is absent; the whole sample entry payload for any other entry |
| `language` | The ISO 639-2/T code in `mdhd`; `None` for a QuickTime language code |
| `pts`, `dts`, `duration` | Ticks of the media timescale, from the sample tables or `trun` and `tfdt`; the duration is the decode delta |
| `random_access` | `stss` or fragment sample flags |
| `Event::Other` | `ReaderEvent::Box` for each root box, `ReaderEvent::Movie` once tracks are available |

Dolby Vision sample entries `dvh1` and `dvhe` report HEVC and `dav1` reports AV1,
with the base `hvcC` or `av1C` configuration; the Dolby Vision boxes remain
available through `SampleDescription::extensions`. See the
[registered sample entries](https://mp4ra.org/registered-types/codecs).

`request_seek` finds the latest stated sync sample presented at or before the target
on the track's media clock, or the first one if none is, without reading media. It
reports `SeekMethod::Index`. Other tracks resume at their first sample at or after
that time, which may not be a sync sample. Fragment seeks keep each track’s
own decode and presentation clocks.

Limits of the reader:

- Edit lists are not applied: times are media times and the list is on
  `Track::edits`. `compat::mov` gives FFmpeg's edited packets.
- `TrackInfo` describes the first sample entry; `Packet::sample` names each
  sample's entry and `Track::descriptions` keeps them all.
- `Track::colour` reports the `colr` (`nclx`, `nclc`), `mdcv` and `clli` boxes of the
  first sample entry; `config::EntryConfiguration::colour` does so for any `vide`
  entry. ICC profiles are not read. Chapters and other metadata have no typed field
  (`default_track` and `forced` are `None`); read them through
  `Track::descriptions` and `Reader::movie_box`.
- External data references and media outside an `mdat` are refused; only a `url `
  entry flagged self-contained counts as this file. An empty `traf` fails the open.
- A fragment without `tfdt` starts where its track's preceding samples end: the
  preceding fragment, or the `moov` table (zero when it is empty). After a fragment
  whose times are unknown its times are unknown too, and it cannot be a seek landing.
  Times beyond `i64` fail with `Error::Overflow`.
- Encrypted entries (`encv`, `enca`), unwalkable QuickTime `mp4a` layouts and object
  types other than AAC or DTS with a core report `CodecId::Other`.

## Supported

| Area | Coverage |
| --- | --- |
| Box framing | 32-bit and 64-bit sizes, size-zero final box, u64 endpoints, bounded child walks |
| Sample tables | `stts`, `ctts` v0/v1 (signed), `stsc`, `stsz`, `stz2` (4/8/16-bit), `stco`, `co64`, `stss`, `stps`, `sdtp` |
| Sample entries | Visual, QuickTime sound v0, `tx3g` extension walks; raw entry bytes always retained. `extensions` refuses sound v1/v2 layouts. |
| Fragments | `trex`, `tfhd` defaults and flags, `trun` v0/v1 (signed CTO), `tfdt` v0/v1, moof-relative base |
| Edit lists | `elst` v0/v1; empty edits; rate-one point mapping |
| Seek and indexes | sync/preroll plans, movie-time and composition targets, `sidx`, `tfra`/`mfro`, `roll`/`prol` groups |
| Codec configuration | AAC `AudioSpecificConfig` (incl. QuickTime `wave`), DTS core signalling, AC-3/E-AC-3, opaque `avcC`/`hvcC`/`av1C`/`vpcC` |
| QuickTime PCM | Unsigned 8-bit, signed 8-bit and signed 16-bit big-endian. `quicktime::PcmSampleReader` reads version 0. `compat::mov::pcm::PcmCursor` also accepts uncompressed version 1 and packed, interleaved version 2 `lpcm` in these encodings. `PcmDescription` gives the frame size, channel count, source sample rate and original entry. |
| FFmpeg-compatible view | AVC, HEVC, AV1, VP9, AAC, AC-3, E-AC-3, DTS (`compat::mov::encoded::EncodedEntryKind`), raw video, `tx3g`, PCM |

`AacConfigurationJob` returns the AudioSpecificConfig bytes of an `mp4a` entry
(including QuickTime v1/v2 `wave`) unvalidated; callers determine the object type.
The configuration reader and MOV metadata view accept a QuickTime MPEG-4 audio
`wave` with its `esds` and an optional `frma` format atom.
Empty `sbgp` runs associate no samples. Samples beyond the last run use the group
default when present. The recovery view retains the version-1 grouping type
parameter with its mapping. It skips unknown grouping types and refuses groups
that can change the demux view's key-frame flags. A version-1 `sgpd` can state
the length of each recovery description individually. The dependency view can report
`sdtp` flags for tracks with their own roll groups. `EncodedCreationSource` gives the
media header time and the creation tag the metadata view reports.

The MOV edit planner borrows a `compat::mov::edits::DemuxMovie` that owns the
source movie, cached streams and edit plans. `DemuxMovie::into_source` returns
the movie and releases the cache.

## Behaviour and limits

`BoxReader::next_event` requires a positive work grant per poll when driven
through a blocking source.

- **Input.** `BoxReader` retains only boxes the caller asks for with
  `read_metadata`; `mdat` is never retained. A reader is bound to one input
  transaction: after a reset, build a new reader. `BoxReader::new` rejects boxes
  extending past the source; `with_media_data_policy` can keep a terminal `mdat`'s
  declared extent when the media ends early.
- **Bounds.** `Limits` caps boxes, table records and sample descriptions
  (defaults 1,000,000 / 1,000,000 / 256). All storage is charged to the shared
  `Budget`; tables stay as compact wire runs and nothing allocates per sample.
  Long opening indexes grow geometrically when the pool can hold the spare
  capacity. A configured count bound reports `Error::Policy` with the name of the
  bound. A permanent byte bound reports `Error::Limit`. Every operation can yield
  and be cancelled. `MovieOpen::finish` takes the cursor the
  movie was read from and refuses one of another source or pool.
- **Clocks.** `Sample` carries exact source ticks; `Sample::source_times`
  converts to core `Time`. A fragment with no `tfdt` and no caller-supplied
  `FragmentContext::decode_origin` has unknown DTS/CTS, not zero.
  `CompositionOffset` keeps version, raw bits and the signed reading separate;
  an absent offset differs from an explicit zero.
  Compatibility packet occurrences report their decode clock and duration
  origins through `PredecessorClock` and `DurationBasis`. A fragment clock
  continued from a predecessor names the sample and duration it used.
- **Table policies.** A sample's times come from the `stts` and `ctts` runs that
  cover it. The reader defaults to the bounded-prefix policy, matching the MOV
  reference on nonempty tables with surplus timing runs. It stops at the last sample,
  and `SampleTable::timing_run_surplus` reports the surplus. Runs that leave a sample
  uncovered are refused. `TimingRunPolicy::Strict` refuses surplus runs too, for a
  caller that checks a file's consistency. By default an out-of-range `stss` entry
  is refused; `SyncSamplePolicy::BoundedPrefix` counts such entries in
  `SampleTable::unused_sync_entries` and never seeks to them.
  Both `stsz` and `stz2` reject trailing bytes as `Error::Invalid`.
- **Recovery groups.** A zero `sbgp` index explicitly assigns no group. A default
  `sgpd` entry applies when the mapping is absent or ends before the sample.
  A fragment inherits the track's default unless the fragment declares a default.
- **Payload ranges.** `SampleReader::poll_recovery` reports complete or short
  source payloads as `payload::RecoverySampleRead`. `SampleReader::new` requires
  the sample inside the caller's
  `mdat` payload extent; `PhysicalSampleCursor::new_with_media_extents` checks every
  track first and returns `Unsupported` for valid backward-ordered layouts. Physical
  order and per-track decode order cannot both be maintained in such a track. After
  this refusal, `resume_in_decode_order` continues the merge with every track in
  decode order, taking the track whose next sample starts first, and
  `resume_in_track_order` traverses the validated samples track by track; payload
  access may require backward range requests. Neither can resume when media validation
  was deferred.
- **PCM descriptions.** `PcmSampleReader` reads version 0. Its raw PCM layout
  requires one or two channels and supported sample encodings. The MOV packet
  view requires revision and vendor zero and data reference one for this layout.
- **Edits.** Source edit lists are parsed and mapped at rate one only; non-unit
  rates and dwell edits are refused. The source view never repeats or shifts
  packets; the FFmpeg-compatible view does, including AAC and Opus trim for range
  playback and, for fragmented files, one open-ended rate-one media edit after an
  optional leading empty edit.
- **Seek.** Seek planners select a preceding container sync sample and record
  available and missing preroll. Source plans validate the ranges they decode.
  A sync sample is a container fact, not proof of decoder recovery. `sidx`
  and `tfra` entries are hints, not verified against the media. The
  FFmpeg-compatible `SeekJob` and checkpointed `RangeSeekJob` land on the last key
  entry at or before the target in index order, including when repeated edits put
  earlier times after later ones. For an unedited track they lower the target by
  the composition shift, the largest amount by which a considered composition
  time precedes its decode time. The index times use signed 64-bit values, so a
  decode time from 2^63 on (an unsigned version-1 `tfdt`) compares as negative.
  `IndexEntry` reports the MOV index flag bits in their signed and unsigned
  forms and the distance from the last key entry. Global seeks validate every
  media range before publishing a plan.
  `SeekLanding::scanned_entries` reports the index entries accounted for by the
  seek. The global seek applies its entry limit across the selected tracks.
  A plain edited seek advances with one work unit per poll.
  For an unedited regular track admitted by `SeekJob`, the sample-size,
  sample-to-chunk and chunk-offset tables establish the selected sample's byte
  range independently of damage in other chunks (ISO/IEC 14496-12:2015
  §§8.7.3–8.7.5). The selected range must lie in a media extent. Replay from
  a recovered landing checks each subsequent sample before yielding it.
- **Completion.** Call a builder's `finish` or a cursor's `take` after the
  matching poll announces that its result is available. A premature call
  returns `Error::Invalid`.
- **Refusals.** Unknown box versions, unknown flags, `stz2` widths other than 4, 8
  and 16, non-unit edits and inputs the FFmpeg-compatible views do not reproduce
  return `Error::Unsupported`. Structural damage returns `Invalid` or `Truncated`.
  A child that crosses a complete parent's boundary is `Invalid`. A root box
  that crosses the source boundary is `Truncated` under the strict media policy.
  Descriptor fields that cross a complete descriptor's boundary and recovery
  descriptions shorter than their distance field are `Invalid`.
  Readers keep a failure sticky; build a new reader to continue.
- **Not handled.** External data references (`dref` URLs), encryption,
  metadata (`udta`/`meta`) interpretation, decoder recovery and muxing.

## Conformance

Specification basis:

- Apple QuickTime File Format; Adobe F4V 10.1 §§1.3, 2.4–2.16 (boxes, tables,
  fragments, `tfra`/`mfro`).
- ETSI TS 126 244 V18.0.0 §13.4 (`sidx`) and §13.5 (`tfdt`).
- ISO/IEC 14496-14:2020 §6.7 (sample entries and elementary stream descriptors).
- ISO/IEC 14496-12:2008/Amd1:2009 §§8.6.1.3.1–.3 (signed `ctts`);
  14496-12:2008/FDAmd2 §8.8.7.1 (moof-relative base).
- ISO/IEC 14496-12:2015 §§8.7.3.3, 8.8.8, 8.9.2–8.9.4 and 10.1
  (`stz2`, signed version-1 `trun` offsets, fragment-local group indexes
  and `roll`/`prol`). `RecoverySyntax::Versions0To2` also reads the version-2
  `sgpd` layout in 14496-12:2012/Amd.3:2015, with the default entry length first.
- ETSI TS 102 366 Annex F (AC-3/E-AC-3 in ISO media).

Fixture hashes and provenance are in `tests/fixtures/PROVENANCE.json`;
FFmpeg-generated fixtures document their commands (for example
[range-encoded-edits](tests/fixtures/range-encoded-edits/README.md)).
Verification: the FFmpeg comparisons are defined in
[harness/features/isobmff-reader](../../harness/features/isobmff-reader),
[isobmff-open-index](../../harness/features/isobmff-open-index) and
[isobmff-seek](../../harness/features/isobmff-seek); results are in
[docs/status.md](../../docs/status.md).
