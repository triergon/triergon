# Architecture

Triergon is a set of small safe-Rust crates with no third-party dependencies. The design
favours incremental input, explicit resource bounds and exact timing over convenience.

## Layers

The layers from the bottom up. A crate depends only on crates in its own row or in rows
above it. The [README](../README.md#crates) says what each crate gives you.

| Layer | Crates |
|---|---|
| Foundation | [`core`](../crates/core), [`bitstream`](../crates/bitstream) |
| Pixels | [`pixel`](../crates/pixel) |
| Framing: packet boundaries, codec headers and configuration records | [`framing`](../crates/framing) |
| Container readers | [`matroska`](../crates/matroska), [`isobmff`](../crates/isobmff), [`mpegts`](../crates/mpegts), [`ogg`](../crates/ogg), [`elementary`](../crates/elementary) |
| Subtitle decoding | [`subtitles`](../crates/subtitles) |
| Text, each on the one before | [`font`](../crates/font), [`shape`](../crates/shape) and [`raster`](../crates/raster), [`ass`](../crates/ass) |
| Codecs | [`codec`](../crates/codec) (decoder traits, audio vocabulary, inverse MDCT); decoders [`codec-aac`](../crates/codec-aac), [`-ac3`](../crates/codec-ac3), [`-dca`](../crates/codec-dca), [`-flac`](../crates/codec-flac), [`-mp3`](../crates/codec-mp3), [`-opus`](../crates/codec-opus), [`-vorbis`](../crates/codec-vorbis), [`-h264`](../crates/codec-h264), [`-hevc`](../crates/codec-hevc); encoder [`-mpeg1`](../crates/codec-mpeg1) |
| Packet feeds | [`playback`](../crates/playback) (Matroska, MP4, MPEG-TS), [`raw-video`](../crates/raw-video) (Annex B), [`hls`](../crates/hls) (TS188 segments) |
| Adapters | [`bridge`](../crates/bridge): AAC and AV1 access units, Matroska startup and clocks, subtitle receivers over playback packets |
| Sessions | [`session`](../crates/session): decoding with queues, clocks and output |
| Capture | [`capture`](../crates/capture): RGBA to MPEG-1 video in MPEG-TS, used directly; the facade does not export it |
| Facade | [`triergon`](../crates/triergon), with `AnyReader` over every container |

The packages are named `triergon-` and the name above. The `*-worker` and `harness-*`
packages, [`worker-entry`](../crates/worker-entry), [`harness/`](../harness),
[`tools/`](../tools) and `xtask` compare and measure the library and are not part of it.
The references run as separate processes and are never linked into a library crate.

## Input and work model

Parsers never perform I/O. The caller owns the transport and feeds bounded windows:

- `InputWindow` carries bytes at a known source offset. A parser answers with a
  `Step`: an event (`Ready`), a request for more bytes or a specific byte range
  (`NeedInput`), a pause because the work budget is spent (`Yield`), backpressure
  (`Backpressure`), or the end of a source entity (`End`). The backpressure payload
  is a type parameter: steps that retain no output use an uninhabited type and
  cannot report it. A missing length is not end of file.
- Each step runs under a `WorkBudget` and a cancellation flag, so a slow or hostile
  input cannot stall the caller.
- Parser state survives across windows.
- Transport failure, temporary starvation, malformed data and a known end of file are
  distinct outcomes. A parser never invents a valid-looking packet from incomplete data.

Whatever consumes input over time is meant to share one set of verbs: `provide` hands it
input, `step(work, cancel)` advances it, `finish` says no more input comes, `reset`
discards what is held for a seek, and a builder that gives up its result ends in
`into_…`. Names still differ today. Container readers seek with `request_seek`, and their
`reset` restarts from the beginning. Many framers, feeds and receivers advance with
`poll` or `advance`, take input with `push`, and end builders in `finish(self)`. Decoders
`flush` at the end of a stream; a session's `flush` is the discard for a seek, and
`end_of_stream` its end.

## Resources

Every allocation that depends on input is charged to a `Budget` before it happens,
using checked arithmetic. Shared buffers (`Bytes`, `BudgetVec`) carry their charge
through clones and caller retention. Work, decompression ratio, nesting depth, index
size and scan distance have separate limits. Each format and codec takes its limits as a
plain struct (`Limits`, `ReaderLimits`) with conservative defaults; there is no unlimited
mode. Fixed-size state and short lists the specification caps are not charged.

A `Limit` reports requested and maximum bytes for a permanent byte bound. A
`Policy` names a configured bound in another unit, such as count, depth or work.
`Backpressure` reports a current pool shortfall. The operation may succeed after
enough charges are released, including charges for retained packets.

## Container contract

All readers follow the same semantic rules, and the harness checks them:

1. Never fabricate a value the source does not carry. A missing DTS stays missing.
   Derived durations or random-access flags record how they were derived.
2. Unknown is never a sentinel. Timestamps are signed; negative values are kept.
3. Specification defaults are distinguishable from explicit values.
4. No container fact is silently dropped: tracks, colour, timing, configuration,
   attachments and chapters either surface as typed data or as bounded opaque data.
5. Packets keep per-track decode order. Decode and presentation order are never
   conflated.
6. A seek returns a receipt with the actual landing point, the time before which
   output is decoded but not presented, and the method used (index, bounded scan or
   restart). A timestamp alone is not proof that the next packet is decodable.
7. A track reports its container's own codec tag unchanged and one neutral `CodecId`.
   Each reader owns one mapping from its native identifier. A codec the source does
   not identify is `CodecId::Other` with that tag, never a guess.

## Reference-compatible behaviour

Each module's reference is its behavioural reference, not its specification. Where the
specification leaves room and consumers depend on the reference's choice (FFmpeg's
malformed-MOV recovery, edit-list clocks, transport-stream PES completion and subtitle
timing; libass's face metrics, shaping and composition), the crates implement that
choice deliberately and document it. A crate keeps three kinds of API apart:

- **Specification behaviour** lives at the crate root.
- **Compatibility policies** reproduce the reference where a consumer may choose its
  result. They live in `compat::<family>` (for example `triergon_framing::compat::nal`)
  and are named for what they do. The module documentation, never an identifier, names
  the reference revision they reproduce.
- **Comparison-only projections** are of no use outside a comparison with the reference,
  such as FFmpeg return codes or parser byte positions. They are compiled only with the
  crate's non-default `reference-trace` feature.

The text stack exposes each layer’s reference-compatible operations at its crate root.
Its `compat` modules hold the choices a caller makes when composing the layers, such as
the face metrics used to request a size.

The DVB, PGS and DVD bitmap subtitles are decoded only by their receivers in
`triergon_subtitles::compat`, because their consumers need FFmpeg's result. The crate
root keeps the segment, packet and configuration types.

## Dispatch and errors

Readers are concrete types implementing `ContainerReader`, used through generics. A
consumer that accepts several formats uses the closed enum `triergon::AnyReader`.
There is no global registry and no dynamic dispatch on the per-packet path.

Readers, framers, subtitle decoders, the text crates and the crates that compose them
report `triergon_core::Error`: a small `Copy` enum whose variant is the class of the
failure (malformed input, a byte limit, a resource policy, backpressure, truncation, a
transport failure, cancellation, an unsupported feature) with its detail, such as the
requested and maximum size or a `&'static str` naming the failed check. Decoders report
`triergon_codec::DecodeError`, or an enum of their own that names the same classes, and
convert into `Error`. The capture pipeline's `CaptureError` wraps the pixel, encoder and
multiplex errors it meets.
