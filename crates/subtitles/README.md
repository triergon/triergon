# triergon-subtitles

Subtitle ingestion and decoding for demuxed packets: text cue extraction with explicit
charset conversion; bitmap decoding of DVB, PGS and DVD subpictures into indexed planes
with their palettes; CEA-608 closed captions taken from MPEG-2, H.264 and HEVC video and
decoded to timed text; and DVB teletext pages. It is a codec-layer crate that depends
only on [`triergon-core`](../core) for budgets, `Bytes`, work accounting and exact time,
[`triergon-bitstream`](../bitstream) for RBSP reading, [`triergon-framing`](../framing)
for H.264 and HEVC parameter sets and picture output, and [`triergon-pixel`](../pixel)
for the Y'CbCr → RGB of palette entries. It does not demux containers (apart from the
VobSub `.idx`/`.sub` pair and DVD program streams, which only carry subtitles), render
glyphs, scale or composite bitmaps, or schedule presentation; those belong to the caller.

## Usage

Decoders charge storage to a shared `Budget` and spend a caller `WorkBudget` as
they advance. Cooperative text, DVB and PGS calls take a cancellation flag. Owned
`Bytes` stay valid after the decoder is reset or dropped. Borrowed views stay
tied to the decoder. `NeedInput` requests input and `Yield` requests more
work. A core `Backpressure` carries the requested and available bytes when
the pool is short of room. `Ready` reports a completed result and `End` reports
that the operation has finished.

```rust
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Bytes, WorkBudget};
use triergon_subtitles::compat::document::{Limits, Reader, Status, Syntax};

let pool = Budget::new(1 << 20)?;
let cancel = AtomicBool::new(false);
let srt = Bytes::copy_from_slice(&pool, b"1\n00:00:01,000 --> 00:00:02,500\nHello\n\n")?;
let mut reader = Reader::new(&pool, srt, Syntax::SubRip, Limits::default())?;
let mut cues = Vec::new();
loop {
    match reader.poll(&mut WorkBudget::new(4096), &cancel)? {
        Status::Ready(cue) => cues.push(cue),
        Status::Yield => {}
        Status::End => break,
    }
}
assert_eq!(cues.len(), 1);
assert_eq!((cues[0].start_ms, cues[0].duration_ms), (1000, 1500));
assert_eq!(cues[0].text.as_ref(), b"Hello");
# Ok::<(), Box<dyn std::error::Error>>(())
```

The FFmpeg-compatible receivers in `compat` take one codec packet per call and
return the subtitle FFmpeg's decoder returns for it, if any:
`compat::dvb::Decoder::decode`, `compat::dvd::Decoder`,
`compat::pgs::Decoder`, `compat::cc::Decoder::decode` (fed by
`compat::cc::CaptionExtractor` from video access units) and
`compat::teletext::Decoder::decode`. The DVB and DVD receivers charge their work
before doing it and return `Status::Yield` when the budget runs out. Call
`resume` to continue the retained packet with its accumulated work credit, or
`abandon` to discard it before submitting a new packet. A DVD bitmap above
its configured pixel count gives `Error::Policy`. An extended field offset
outside its unit drops the subpicture. DVB reports pool pressure as
`Status::Backpressure` with the requested and available bytes. Once the pool has room, use
`has_kept_packet()` to decide whether to resume or submit the packet again.
DVB admission counts every page placement, including repeated region IDs.
DVB and teletext accept `PacketClock` and round its presentation timestamp
to microseconds before decoding. Teletext returns `Decoded::Yield` with less
than `Decoder::MAX_PACKET_WORK`, and captions yield with less than
`Decoder::packet_work(len)`. Both leave the input unapplied. For real-time
captions, `ReportLatency::new` accepts intervals from 0 to 500 milliseconds
between reports of new characters.
Teletext resolves page lists once into a set of decimal page numbers.
The caption extractor takes the video stream's `TimeBase` at construction.
When its work budget cannot cover every input byte, it returns
`InputProgress::Yield` and leaves the input unapplied. MPEG-2 captions keep
stream-wide byte positions in 64 bits, including on 32-bit targets.
The SCC reader returns `None` when the work budget cannot pay for the
document and consumes no work in that case.
A DVB receiver rectangle carries its region depth's `palette`, as
FFmpeg reports it, and `colours`, the colour of every pixel value. With
`AutomaticPalette::WithoutClutOnce` (FFmpeg's `compute_clut` −2) a region's automatic
palette is computed when the region is first presented and kept until a new epoch. The
PGS receiver takes ownership with `push(packet, &clock, &cancel)`. A refusal
returns the original bytes in `Refused<Bytes>`. After admission, call `poll`
until `Ready`, then `take_output`. Exceeded PGS count and cumulative work
bounds give `Error::Policy`. Exceeded byte bounds give `Error::Limit`.

| Module | Entry points |
| --- | --- |
| `text` | `Extractor` (packets), `charset::CharsetJob`, `tx3g_config::ConfigJob`, `tx3g_semantics::SemanticJob` |
| `dvb` | `SourceConfiguration`, `DvbPacket`: a service's configuration and its packets with their original clocks |
| `pgs` | `SegmentIter`: segments of a packet or SUP stream; `Clock`: packet PTS and DTS with a known base, using `PacketClock` |
| `dvd` | `vobsub` (`.idx` text), `program_stream` (MPEG-2 program streams) |
| `cc` | `video::nal::Framing` describes how a video stream carries its NAL units. The re-exported `triergon_framing::nal::Codec` identifies AVC or HEVC. |
| `context` | `Builder`: track header, metadata and attachment bytes handed to a renderer |
| `compat::dvb` | `Decoder`, `Status`, `Options`, `AutomaticPalette`; `PesParser` (PES data field to codec packets) |
| `compat::pgs` | `Decoder`, `Status`, `DecodedPacket`, `Subtitle`, `Rect`, `Refusal`, `Limits`, `Options` |
| `compat::dvd` | `Decoder`, `Options`, `ifo_palette`, `VobSubIndex`, `SubpictureParser`, `mp4_configuration` |
| `compat::cc` | `Decoder`, `Options`, `CaptionExtractor`, `SccPackets` |
| `compat::teletext` | `Decoder`, `Options`, `Format`, `PageSelection` |
| `compat::charset` | `AssPacketJob`, `receiver_charset` |
| `compat::ass` | `Decoder`: ASS packet to the subtitle the decode call returns, with `sub_charenc` conversion |
| `compat::mov_text` | `Decoder`: tx3g sample to ASS event |
| `compat::document` | `Reader`: SubRip or WebVTT document to the cues FFmpeg's `srt` and `webvtt` demuxers read |

`dvd::vobsub::Lines` returns the original bytes after `delay:`. The
compatibility index applies the delay using signed 32-bit fields, treating
missing fields as zero.

## Supported

**Receivers.** One receiver per format in `compat` reproduces the output of the
pinned FFmpeg build (9.0 branch; teletext with libzvbi 0.2.46), including its
tolerances of malformed input. Text packets also have operations
that follow the specification and keep every original byte.

`compat::document::Reader` reads a SubRip or WebVTT document as FFmpeg's demuxers do,
which is not what the specifications say: SubRip cue numbers are optional and recognised
by position, cue text runs to the next timing line with its empty lines left out, time
fields have no range and the fraction counts milliseconds, the duration is kept in 32
bits; WebVTT blocks end at FFmpeg's line-break runs, a cue's `-->` may be on a later
line, a cue that does not read ends the document. Cues are sorted by start time, one that
ends before it starts lasts until the next, and one whose start, duration and text repeat
the cue before it is dropped. `Reader::new` reads out-of-range time fields as FFmpeg on
32-bit ARMv7 does, on every platform;
`Reader::with_timestamp_field_width(TimestampFieldWidth::Bits64)` reads them as on
AArch64 Linux. A UTF-16 SubRip document is converted as FFmpeg converts it.
After a pool refusal during conversion, release storage and poll again.
A document in
another charset is FFmpeg's `sub_charenc` case: each cue's text converts on its own with
`charset::CharsetJob` and the receiver repertoire, so a cue the charset refuses has no
text and the others keep theirs. If the pool refuses a WebVTT cue entry, release
storage and poll again. The reader keeps the block until it can store the cue.

A WebVTT block charges each byte of its line breaks, across work slices.
SubRip documents without cues need no cue storage. If the pool refuses a
SubRip line or the final text freeze, release other storage and poll again.
The reader keeps the scanned line and accumulated cue text.

The ASS receiver checks that the header, charset label and packet belong
to its pool and fit the configured byte limits. The decoded byte limit
also applies to an event that needs no charset conversion.

**Comparison-only projections.** The non-default `reference-trace` feature adds
`reference_trace`: the text `carriage` session that reproduces FFmpeg's demuxer
packets. Its `Limits` bounds use `max_*` names. A sample requires room for
one packet and returns `Error::Policy` if `max_packets` is zero.

### Text

| Format | `text::Format` | What is decoded | What is passed through |
| --- | --- | --- | --- |
| WebVTT in Matroska | `MatroskaWebVtt` | Block-addition fields: settings, identifier, comments | `CodecPrivate`, unknown additions, block-relative inline times |
| tx3g / mov_text | `Tx3g` | Text length, UTF-8 or UTF-16BE text; optional style/effect resolution and FFmpeg-compatible ASS output (below) | Modifier boxes in original order |
| UTF-8 packet | `Utf8Packet` | Strict UTF-8 validation | The payload itself |
| ASS/SSA | `OpaqueAss` | Nothing: no syntax validation or reordering | Packet, header, charset label and timing |

tx3g has three additional operations. `tx3g_config::ConfigJob` parses the
sample-description defaults and font table. `tx3g_semantics::SemanticJob`
resolves all defined sample modifiers into style runs, highlight, karaoke,
hyperlink, blink, wrap, scroll and disparity intents; see
[TX3G-SEMANTICS.md](src/text/TX3G-SEMANTICS.md). `compat::mov_text::Decoder`
converts a sample to the ASS event and header FFmpeg's mov_text decoder emits, with
FFmpeg's override tags in FFmpeg's order and digits; a font name it would write that is
not UTF-8, or holds U+FFFE, refuses the sample as such text does. The decoder
reports exceeded font, style, box and cumulative work limits as `Error::Policy`.

The strict tx3g sample, configuration and semantic readers and the context
builder report exceeded record counts as `Error::Policy` and byte limits as
`Error::Limit`. The document reader also reports an exceeded cue count as
`Error::Policy`.

**Charsets.** Selected explicitly with `text::Encoding` or a label resolver;
there is no detection from content, language or file name.

| Family | Profiles |
| --- | --- |
| Unicode | UTF-8, UTF-16 with BOM, UTF-16BE, UTF-16LE, tx3g in-band (UTF-8 or FEFF UTF-16BE) |
| Single-byte | ASCII, ISO-8859-1, Windows-1251, Windows-1252 (`Charset::from_label`) |
| Multibyte | GBK (with GB18030's four-byte codes), Big5, Shift_JIS, EUC-KR, Windows-932/949/950 (`MultibyteCharset::from_label`) |
| FFmpeg/glibc labels | `compat::charset::receiver_charset` maps ASS charset labels to the repertoire the reference build accepts |

A strict profile (`Charset::from_label`, `MultibyteCharset::from_label`) converts as the
current definition of its charset does: `big5`, `shift_jis`, `euc-kr` and `gbk` as the
decoders of the WHATWG Encoding Standard (with the Hong Kong supplement, Windows-31J,
UHC and the four-byte codes of GB18030), and a Windows code page (`cp932`, `cp949`,
`cp950`) as Windows converts it, its user-defined areas included.
The strict resolver accepts `gbk` for GBK. The labels `cp936` and
`windows-936` are available through the compatibility resolver.
Single-byte labels select their named tables directly. ASCII refuses bytes
above 0x7F, ISO-8859-1 includes the C1 controls, and the Windows-1251 and
Windows-1252 tables refuse their undefined bytes. This label policy preserves
the declared subtitle encoding, including ISO-8859-1.
`compat::charset::Profile` selects a receiver repertoire for explicit multibyte
conversion. `compat::charset::receiver_charset` resolves labels as the C library of the reference build
does (glibc 2.39 `iconv`), and whatever a comparison pins of the reference's conversion
runs through it: there `big5` and `cp950` are both glibc's Big5 charmap, `gbk` is CP936
without four-byte codes, `shift_jis` the historical Shift-JIS with yen and overline,
and `euc-kr` KS X 1001 with the C1 controls. The strict Big5 and GBK tables are written
from the standard's index files (<https://encoding.spec.whatwg.org/>), which are not in
the repository, by `cargo xtask subtitle-views charset-tables`; its Shift_JIS and EUC-KR
are code pages 932 and 949, which the same command checks against their indexes.

`charset::CharsetJob` counts the output first, allocates it exactly, then encodes.

The multibyte profiles, their mapping tables, sources and licences are listed in
[MULTIBYTE-CONTRACT.md](src/text/MULTIBYTE-CONTRACT.md). Undefined or unmapped
bytes are errors; nothing is replaced with U+FFFD.

### Bitmap

| Format | Decoded | Output |
| --- | --- | --- |
| DVB (EN 300 743) | DDS, PCS, RCS, CDS and method-0 (pixel) ODS; 2/4/8-bit interlaced RLE with map tables; default CLUTs; page/region/CLUT/object state per epoch | FFmpeg's subtitles: indexed planes and ARGB palettes, with its display window, region order, automatic palette and `compute_edt`, `compute_clut`, `dvb_substream` |
| PGS (Blu-ray) | PCS, PDS, ODS, END in packet or SUP framing; fragmented objects; palette updates; object cache; forced flags | Every packet FFmpeg decodes, malformed ones included: indexed planes and ARGB palettes, with its refusals and `forced_subs_only` |
| DVD SPU / VobSub | SPU reassembly, control commands (start, forced start, stop, palette, alpha, area, field offsets), interlaced 2-bit and extended 8-bit RLE; `.idx`/`.sub` pairs, program streams, Matroska and MP4 configuration | FFmpeg's crop, colours carried between units, ARGB from the idx, private-data, `palette` or IFO palette, the canvas of the configuration's `size:` line (refused unless both sides are positive and (width + 128) × (height + 128) is below 2²⁸), the `.idx` `delay:` line, and `forced_subs_only`; out-of-range numbers read as FFmpeg built for 32-bit ARMv7 reads them |

The [DVD gate](../../harness/features/subtitle-dvd/contract.json) compares the
palette selected from the first program chain and the fallback used when its
sector or table offset falls outside the IFO; the sector's byte offset is
computed in 32 bits, as the reference computes it, so a sector of 2²¹ or more
wraps to an offset inside the file.
The [DVD text-field comparison](../../harness/features/subtitle-dvd-host/contract.json)
checks palette saturation, oversized canvas refusal and delay saturation. These
fields have fixed 32-bit bounds across targets.

### Closed captions and teletext

The caption extractor removes emulation prevention bytes before reading SEI
messages from an AVC or HEVC access unit.

| Format | Decoded | Output |
| --- | --- | --- |
| CEA-608/708 in video | `cc_data` from ATSC A/53 (`GA94`) and DVD caption user data in MPEG-2 pictures, SCTE 20, Dish Network user data, and A/53 SEI in H.264 and HEVC; CEA-608 control codes, PACs, mid-row codes, special and extended characters, XDS; CEA-708 data passed through untouched, as in FFmpeg | Receiver: the caption data of each frame in FFmpeg's output order and times (`CaptionExtractor`; at most 6000 bytes per MPEG-2 frame; H.264 and HEVC pictures through `triergon_framing::picture_output`; without container durations or VUI timing, the frame duration FFmpeg estimates from the first packets' times; the parameter sets of an MP4 or Matroska track's `avcC` or `hvcC` record are taken first with `CaptionExtractor::configure`), decoded to the ASS events of its `cc_dec` decoder with `real_time` and `data_field`; SCC files read as its `scc` demuxer does. CEA-708 is not decoded to text |
| DVB teletext (EN 300 472, EN 300 706) | Data units, Hamming 8/4 and 24/18, parity, headers and rows, parallel and serial magazines, subpages, national option subsets and G0/G1/G2/G3 sets, X/26 enhancements and local objects (active, adaptive, passive), X/28 and M/29 designations and colour tables | Receiver: libzvbi's subtitle pages as FFmpeg's `libzvbi_teletextdec` presents them in its `text` and `ass` formats, with its page selection and options |

## Behaviour and limits

Configurable counts and byte bounds use `max_*` names. The DVD decoder
reports its colour, canvas and selection settings through `options()`.

- **Input.** `text::Extractor` takes one demuxed sample per `provide`, and
  `compat::document::Reader` one whole document. Bitmap, caption and teletext decoders
  take complete packets; PES/TS reassembly is upstream (`triergon-mpegts`;
  `compat::dvb::PesParser` cuts a DVB PES data field into codec packets as FFmpeg's
  demuxer does). An empty packet is an event, not end of stream; only `finish_input` ends
  input.
  Use `text::Receiver` to carry a caller's metadata with a demuxed packet.
  Its cue keeps the exact sample times. A packet refused for syntax or a
  configured limit returns its original bytes and metadata. The next packet
  can proceed. `compat::cc::VideoInput` holds borrowed or owned video bytes
  with their packet times and lends them to the caption extractor.
- **Bounds.** Operations with configurable bounds take a `Limits` struct
  (input bytes, cues, modifiers, planes, objects, palettes). The remaining
  operations use format-specific bounds and the caller's storage budget.
  Consult each operation for its limits and handling of oversized input.
- **Errors.** In the specification operations malformed syntax and resource
  failures are sticky until `reset`. The receivers recover as the reference
  does: a packet it refuses is refused and the next one is decoded.
  Cancellation handling is documented on each operation that accepts a flag.
  The timed-text receiver discards an uncommitted event prefix when the pool
  refuses storage, so a retry starts at the same event.
  A multibyte byte decoder keeps an invalid trail refusal on later calls.
  Cancellation spends no work and leaves the decoder where it stopped.
- **Time.** Raw PTS/DTS/duration ticks and their clock are kept next to exact
  rational `Time` values. Unknown time stays `None`; no duration is inferred from
  the next packet and nothing is rounded to microseconds except in named native
  fields.
- **Text normalisation.** `decoded_utf8` is a strict character conversion only:
  no Unicode, line-ending, whitespace, entity or markup rewriting. A UTF-8 BOM in
  a demuxed packet is content.
- **Not handled.** DVB character-coded and progressive objects, depth-reduction
  modes and disparity (FFmpeg drops them too, and the receiver does as it does);
  DVD colour-change commands (the control sequence ends there, as in FFmpeg);
  teletext's `bitmap` format, which renders libzvbi's own font, and objects from
  POP and GPOP pages (pages invoking them are presented at Level 1, as the
  reference presents them); CEA-708 text; glyph rendering, ASS styling and font
  loading; WebVTT browser recovery and CSS.

The text profile names, default limits and timing rules are in
[src/text/README.md](src/text/README.md).

## Conformance

| Format | Reference |
| --- | --- |
| DVB | ETSI EN 300 743 V1.6.1 §§5.1, 7.2.1–7.2.6, 8, 10 |
| tx3g | ETSI TS 126 245 V18.0.0 §§5.1–5.2, 5.6–5.8, 5.15–5.18 |
| WebVTT | W3C WebVTT Candidate Recommendation Draft §§2.2, 4.1, 6.1, 6.3 |
| Matroska carriage | RFC 9559; Matroska codec mapping Internet-Draft §§3.5.11–3.5.12, 5.2–5.4 |
| Unicode | RFC 3629 (UTF-8), RFC 2781 (UTF-16) |
| Teletext | ETSI EN 300 472 (data units); ETSI EN 300 706 (packets, pages, presentation) |
| Closed captions | CEA-608 (line 21 data); ATSC A/53 Part 4 (`GA94` caption data); SCTE 20 |
| PGS, DVD SPU, Dish captions | No normative specification is available; behaviour follows public documentation and the FFmpeg reference, with no conformance claim |

Test fixtures in `tests/text-fixtures/` are independently authored, with expected
values specified from the standards and checked by a separate Python oracle. The
subtitle harness is [subtitle-worker](../subtitle-worker/README.md); results are in
[docs/status.md](../../docs/status.md).
