# triergon-subtitles

Reads and decodes subtitles from demuxed packets:

- text cues from tx3g, WebVTT, ASS and UTF-8 packets, and whole SubRip and WebVTT documents;
- DVB, PGS and DVD bitmaps, as indexed planes with ARGB palettes;
- CEA-608 closed captions, taken from MPEG-2, H.264 and HEVC video;
- DVB teletext subtitle pages, as plain text or ASS.

The crate does not demux containers, apart from VobSub `.idx`/`.sub` pairs and DVD
program streams, which it reads for their subtitles only. It does not render glyphs,
scale or composite bitmaps, or schedule presentation.

It depends on [`triergon-core`](../core) (budgets, `Bytes`, exact time),
[`triergon-bitstream`](../bitstream), [`triergon-framing`](../framing) (H.264 and HEVC
parameter sets and picture order) and [`triergon-pixel`](../pixel) (palette colours).

## Usage

Every operation charges its storage to a shared `Budget` and its work to a `WorkBudget`
the caller passes in, so a long input can be read in slices:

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

`Yield` asks for more work and `Error::Backpressure` for room in the pool: call again once
there is some. Owned `Bytes` stay valid after the decoder is reset or dropped; borrowed views
last until the next call.

### Packet decoders

The decoders in `compat` take one codec packet at a time and return the subtitle FFmpeg's
decoder returns for it, if any. They differ in what happens to a packet they cannot finish:

| Decoder | Call | Work runs out | Pool is short of room |
| --- | --- | --- | --- |
| `compat::dvb` | `decode` | `Yield` keeps the packet: `resume` or `abandon` it | `Status::Backpressure`: `resume` if `has_kept_packet()`, otherwise send the packet again |
| `compat::dvd` | `decode` | `Yield` keeps the packet: `resume` or `abandon` it | Error; the decoder is as it was before the packet |
| `compat::pgs` | `push`, `poll` until `Ready`, `take_output` | `Yield`: poll again | Error: poll again |
| `compat::teletext` | `decode` | `Yield` below `Decoder::MAX_PACKET_WORK`: send the packet again | Error; the decoder is as it was before the packet |
| `compat::cc` | `decode` | `Yield` below `Decoder::packet_work(len)`: send the packet again | Error; see `Decoder::decode` |

`compat::cc::Decoder` reads the caption data that `compat::cc::CaptionExtractor` takes from
video access units, or that `compat::cc::SccPackets` reads from an SCC file.

### Modules

| Module | Entry points |
| --- | --- |
| `text` | `Extractor` and `Receiver` (packets to cues), `charset::CharsetJob`, `tx3g_config::ConfigJob`, `tx3g_semantics::SemanticJob` |
| `dvb` | `SourceConfiguration`, `DvbPacket`: a service's configuration and its packets with their clocks |
| `pgs` | `SegmentIter`: the segments of a packet or SUP stream |
| `dvd` | `vobsub` (`.idx` text), `program_stream` (MPEG-2 program streams) |
| `cc` | Caption data in video: user data, SEI messages and `cc_data` |
| `context` | `Builder`: a track's header, attachments and metadata for a renderer |
| `compat::dvb` | `Decoder`; `PesParser` (PES data fields to codec packets) |
| `compat::pgs` | `Decoder` |
| `compat::dvd` | `Decoder`, `VobSubIndex`, `SubpictureParser`, `ifo_palette`, `mp4_configuration` |
| `compat::cc` | `Decoder`, `CaptionExtractor`, `SccPackets` |
| `compat::teletext` | `Decoder`, `PageSelection` |
| `compat::document` | `Reader`: a SubRip or WebVTT document to cues |
| `compat::ass` | `Decoder`: ASS packets to events, with charset conversion |
| `compat::mov_text` | `Decoder`: tx3g samples to ASS events |
| `compat::charset` | `AssPacketJob`, `receiver_charset`: the charset labels FFmpeg accepts |

The modules outside `compat` follow the specifications and keep every original byte. Those
in `compat` reproduce FFmpeg (9.0 branch; teletext with libzvbi 0.2.46), including what it
does with malformed input. The `reference-trace` feature adds `reference_trace`, which
exists to compare output with FFmpeg's and is off by default.

## Supported

### Text

| Format | `text::Format` | What is decoded | What is passed through |
| --- | --- | --- | --- |
| WebVTT in Matroska | `MatroskaWebVtt` | Block-addition fields: settings, identifier, comments | `CodecPrivate`, unknown additions, block-relative inline times |
| tx3g / mov_text | `Tx3g` | Text length, UTF-8 or UTF-16BE text | Modifier boxes in original order |
| UTF-8 packet | `Utf8Packet` | Strict UTF-8 validation | The payload itself |
| ASS/SSA | `OpaqueAss` | Nothing: no syntax validation or reordering | Packet, header, charset label and timing |

The rules of each format, its default limits and its timing are in
[src/text/README.md](src/text/README.md). For tx3g, `ConfigJob` parses the
sample-description defaults and font table, and `SemanticJob` resolves the sample modifiers
into style runs, highlight, karaoke, hyperlink, blink, wrap, scroll and disparity
([TX3G-SEMANTICS.md](src/text/TX3G-SEMANTICS.md)).

**Documents.** `compat::document::Reader` follows FFmpeg's demuxers where they differ from
the specifications:

- SubRip cue numbers are optional. A cue's text runs to the next timing line, without its
  empty lines. A UTF-16 document is converted to UTF-8.
- A WebVTT cue's `-->` may be on a later line than its start time. The first block that does
  not read as a cue ends the document.
- Time fields have no range, and the fraction counts milliseconds. Fields too large for 32
  bits read as they do in FFmpeg on 32-bit ARMv7;
  `with_timestamp_field_width(TimestampFieldWidth::Bits64)` reads them as on AArch64 Linux.
- Cues are sorted by start time. One that ends before it starts lasts until the next, and one
  that repeats the start, duration and text of the cue before it is dropped.

Cue text in another charset is converted cue by cue with `charset::CharsetJob`.

**Charsets.** The caller selects the charset; nothing is detected from content, language or
file name. Undefined or unmapped bytes are errors; nothing is replaced with U+FFFD.

| Family | Charsets |
| --- | --- |
| Unicode | UTF-8, UTF-16 with BOM, UTF-16BE, UTF-16LE, tx3g in-band (UTF-8 or FEFF UTF-16BE) |
| Single-byte | ASCII, ISO-8859-1, Windows-1251, Windows-1252 (`Charset::from_label`) |
| Multibyte | GBK (with GB18030's four-byte codes), Big5, Shift_JIS, EUC-KR, Windows-932/949/950 (`MultibyteCharset::from_label`) |

These convert `big5`, `shift_jis`, `euc-kr` and `gbk` as the decoders of the WHATWG Encoding
Standard do, and a Windows code page as Windows converts it, its user-defined areas
included. ISO-8859-1 is itself, not Windows-1252.
`compat::charset::receiver_charset` resolves the same labels as glibc 2.39's `iconv` does,
whose tables differ. Profiles, mapping sources and licences are in
[MULTIBYTE-CONTRACT.md](src/text/MULTIBYTE-CONTRACT.md).

### Bitmap

| Format | Decoded | Output |
| --- | --- | --- |
| DVB (EN 300 743) | Display, page, region and CLUT definitions and pixel-coded objects; 2, 4 and 8-bit interlaced RLE with map tables; default CLUTs | Regions in FFmpeg's order with its display window, automatic palette and `compute_edt`, `compute_clut` and `dvb_substream` options |
| PGS (Blu-ray) | PCS, PDS, ODS and END; fragmented objects; palette updates; object cache; forced flags | A result for every packet, malformed ones included, with FFmpeg's refusals and `forced_subs_only` option |
| DVD SPU / VobSub | Unit reassembly, control commands, interlaced 2-bit and extended 8-bit RLE; `.idx`/`.sub` pairs, program streams, Matroska and MP4 configuration | FFmpeg's crop; colours carried between units; palettes from the configuration, the `palette` option or an IFO file; `forced_subs_only` |

A DVB rectangle carries both its region depth's `palette`, as FFmpeg reports it, and
`colours`, which covers every pixel value. A PGS rectangle can extend past the canvas; clip it
before drawing.

Numbers in DVD configuration text have 32-bit bounds on every target, as in FFmpeg on 32-bit
ARMv7. That means palette saturation (a colour out of range is white), oversized canvas
refusal, and delay saturation in the `.idx` `delay:` line.

### Closed captions and teletext

| Format | Decoded | Output |
| --- | --- | --- |
| CEA-608 in video | Caption data from ATSC A/53 (`GA94`), DVD, SCTE 20 and Dish Network user data in MPEG-2, and A/53 SEI messages in H.264 and HEVC; control codes, PACs, mid-row codes, special and extended characters | The caption data of each frame in FFmpeg's output order and times (`CaptionExtractor`), decoded to ASS events with the `real_time` and `data_field` options |
| DVB teletext (EN 300 472, EN 300 706) | Parallel and serial magazines, subpages, national option subsets, G0 to G3 sets, X/26 enhancements and local objects, X/28 and M/29 designations and colour tables | libzvbi's pages as FFmpeg presents them in its `text` and `ass` formats, with its page selection and options |

CEA-708 data is passed through, not decoded to text. For an MP4 or Matroska track, give
`CaptionExtractor::configure` the `avcC` or `hvcC` record first.

## Behaviour and limits

- **Input.** Every decoder takes complete packets; reassembling transport streams is
  [`triergon-mpegts`](../mpegts)'s work. An empty text packet is an event, not the end of the
  stream; only `finish_input` ends the input.
- **Bounds.** Configurable bounds are `max_*` fields of a `Limits` struct. Exceeding a byte
  bound gives `Error::Limit`; exceeding a count, a pixel area or a cumulative work bound
  gives `Error::Policy`.
- **Errors.** In the specification modules a syntax error lasts until `reset`. The `compat`
  decoders recover as FFmpeg does: they refuse a malformed packet and decode the next one.
- **Cancellation.** Calls that take a cancellation flag say what a cancelled call leaves.
- **Time.** Original ticks are kept next to exact rational `Time` values. Unknown time stays
  `None`, and no duration is inferred from the next packet. Only the `compat` decoders round
  times, to the units FFmpeg uses.
- **Text.** Decoding converts characters only: no Unicode, line-ending, whitespace, entity or
  markup rewriting. A UTF-8 BOM in a packet is content.
- **Not handled.**
  - DVB: character-coded and progressive objects, depth-reduction modes, disparity.
  - DVD: colour-change commands; the control sequence ends there.
  - Teletext: the `bitmap` format, and objects from POP and GPOP pages. A page that invokes
    them is presented at Level 1.
  - CEA-708 text, glyph rendering, ASS styling, font loading, WebVTT error recovery as in
    browsers, and CSS.

## Conformance

| Format | Reference |
| --- | --- |
| DVB | ETSI EN 300 743 V1.6.1 §§5.1, 7.2.1–7.2.6, 8, 10 |
| tx3g | ETSI TS 126 245 V18.0.0 §§5.1–5.2, 5.6–5.8, 5.15–5.18 |
| WebVTT | W3C WebVTT Candidate Recommendation Draft §§2.2, 4.1, 6.1, 6.3 |
| Matroska carriage | RFC 9559; Matroska codec mapping Internet-Draft §§3.5.11–3.5.12, 5.2–5.4 |
| Unicode | RFC 3629 (UTF-8), RFC 2781 (UTF-16) |
| Teletext | ETSI EN 300 472 (data units); ETSI EN 300 706 (packets, pages, presentation) |
| Closed captions | CEA-608 (line 21 data); ATSC A/53 Part 4 (`GA94` caption data); SCTE 20; ITU-T H.264 and H.265 (SEI messages) |
| PGS, DVD SPU, Dish captions | No public specification; behaviour follows FFmpeg |

Results against the reference are in [docs/status.md](../../docs/status.md).
