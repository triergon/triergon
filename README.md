# Triergon

Media containers, packet framing, subtitles, fonts and decoders in safe Rust, with no
dependencies.

Triergon reads Matroska/WebM, MP4/MOV, MPEG-TS, HLS segments, Ogg, native FLAC, raw
MPEG audio, ADTS, AC-3/E-AC-3 and raw H.264/HEVC Annex B streams; frames H.264, HEVC,
AV1, VP9, AAC, AC-3/E-AC-3 and DTS/DTS-HD packets for hardware or software decoders;
decodes text and bitmap subtitles, closed captions and teletext; reads OpenType and
TrueType fonts, shapes text, rasterises glyphs and renders ASS scripts; and includes
software decoders for H.264, HEVC, AAC, AC-3/E-AC-3, DTS, FLAC, Opus, Vorbis and MPEG
audio Layer I, II and III, and an MPEG-1 video encoder. The published standards define its format behaviour.
The harness compares it with pinned builds of FFmpeg for media, FreeType for fonts,
HarfBuzz and FriBidi for shaping, and libass for rasterising and ASS.
[Provenance](docs/provenance.md) identifies the modules derived from reference source.

> **Status: experimental.** APIs change without notice and nothing is published to
> crates.io. [Status](docs/status.md) shows what is verified.

## Principles

- **Safe Rust, zero dependencies.** Every library crate forbids `unsafe`. The dependency
  graph is `std` and nothing else.
- **As good as the reference, or it does not ship.** Each module must match its
  reference on its whole declared feature set, stay within the
  [runtime ceiling](docs/quality.md#gates) of the reference's time per case and use
  less memory. [Status](docs/status.md) records the available paired measurements.
- **Built for untrusted input.** Every input-dependent allocation is budgeted, every
  loop is bounded, and malformed data produces an error, never a panic or a hang.
- **You own the I/O.** Parsers take byte windows and tell you which bytes they need
  next. They work with files, HTTP ranges, pipes and live segments, with no async
  runtime and no blocking inside the library.
- **Exact timing.** Signed timestamps, exact rational time bases, and no invented
  values: a missing DTS stays missing, and a seek returns where it actually landed.

## Crates

| Crate | What it gives you |
|---|---|
| [`triergon`](crates/triergon) | Facade: the core vocabulary, `AnyReader` over every container, and one Cargo feature per group of crates |
| [`triergon-core`](crates/core) | Budgets, shared byte buffers, exact time, input windows, resumable steps, the workspace error, the neutral container model |
| [`triergon-bitstream`](crates/bitstream) | Bit readers, Exp-Golomb, RBSP, CABAC and CRCs shared by the format, framing and codec crates |
| [`triergon-matroska`](crates/matroska) | Matroska and WebM reader with seeking, chapters, tags, attachments, colour and HDR |
| [`triergon-isobmff`](crates/isobmff) | MP4, MOV and fragmented MP4: sample tables, edit lists, range-based playback |
| [`triergon-mpegts`](crates/mpegts) | MPEG-TS and M2TS: PSI, PES and access-unit assembly, timestamps, bounded seeking, a single-program writer |
| [`triergon-ogg`](crates/ogg) | Ogg with the FLAC, Opus and Vorbis mappings: chained and multiplexed streams, granule timing, trims, seeking |
| [`triergon-elementary`](crates/elementary) | Native FLAC, MPEG audio (ID3, Xing/Info/VBRI, LAME gapless), ADTS and AC-3/E-AC-3 streams |
| [`triergon-framing`](crates/framing) | Codec configuration and packet conversion for H.264, HEVC, AV1, VP9, AAC, AC-3/E-AC-3, DTS/DTS-HD |
| [`triergon-subtitles`](crates/subtitles) | SRT, WebVTT, ASS, mov_text and tx3g; PGS, DVB and DVD bitmap subtitles; CEA-608 closed captions; DVB teletext |
| [`triergon-font`](crates/font) | OpenType and TrueType faces and collections: cmap, names, `glyf` and CFF/CFF2 outlines, metrics, kerning, face matching |
| [`triergon-shape`](crates/shape) | OpenType shaping with the script shapers, the bidirectional algorithm, Unicode properties |
| [`triergon-raster`](crates/raster) | Glyph outlines, border stroking, the tile rasteriser, blur, composition and clipping of subtitle bitmaps |
| [`triergon-ass`](crates/ass) | ASS and SSA scripts and Matroska packets, override tags, per-glyph state over time, karaoke, drawings, rendering to positioned alpha images |
| [`triergon-pixel`](crates/pixel) | Decoded-picture views, BT.601 RGBA to YUV 4:2:0, letterboxing into an RGBA canvas |
| [`triergon-codec`](crates/codec) | Decoder traits, audio frames, channel layouts and orders, the shared inverse MDCT |
| [`triergon-codec-h264`](crates/codec-h264), [`-hevc`](crates/codec-hevc) | Software video decoders |
| [`triergon-codec-aac`](crates/codec-aac), [`-ac3`](crates/codec-ac3), [`-dca`](crates/codec-dca), [`-flac`](crates/codec-flac), [`-opus`](crates/codec-opus), [`-vorbis`](crates/codec-vorbis), [`-mp3`](crates/codec-mp3) | Software audio decoders |
| [`triergon-codec-mpeg1`](crates/codec-mpeg1) | MPEG-1 video encoder with I and P pictures |
| [`triergon-playback`](crates/playback) | Matroska, MP4 and MPEG-TS packet feeds: format probing, track selection, seeking |
| [`triergon-raw-video`](crates/raw-video) | Raw AVC and HEVC Annex B feeds with their parameter sets, and a probe over every playback format |
| [`triergon-hls`](crates/hls) | Access units from HLS TS188 media segments and forward-only TS188 input |
| [`triergon-bridge`](crates/bridge) | Decoder access units from playback packets, and text, bitmap, caption and teletext subtitle receivers |
| [`triergon-session`](crates/session) | Decode sessions: queues, clocks and output over the decoders, container track decoding with trims |
| [`triergon-capture`](crates/capture) | Capture session: RGBA frames in, MPEG-1 video in MPEG-TS out |

[Architecture](docs/architecture.md) shows how they layer.

## Getting started

```sh
git clone https://github.com/triergon/triergon && cd triergon
cargo xtask fixtures   # generate the authored test corpus
cargo test --workspace
```

Reading a Matroska file:

```rust
use std::{fs::File, sync::atomic::AtomicBool};
use triergon_matroska::{BlockingReader, Limits};

let cancel = AtomicBool::new(false);
let mut reader = BlockingReader::open_seekable(File::open("movie.mkv")?, Limits::default())?;
for track in reader.tracks() {
    println!("{track:?}");
}
while let Some(packet) = reader.next_typed_packet(&cancel)? {
    // packet.packet: track, pts_ns, duration_ns, keyframe, data
}
```

Each crate README shows its entry points; the [facade](crates/triergon) shows a whole
playback loop.

## Build settings

The published results assume this release profile in the program that uses the crates:

```toml
[profile.release]
lto = "fat"
codegen-units = 1
```

Cargo's default profile runs measurably slower, most of all on 32-bit ARM.
`panic = "abort"` is faster still; it is safe unless the program wraps calls into these
crates in `catch_unwind`.

On GNU/Linux the published memory also assumes the program's functions are linked in
the playback worker's trained order, as the measurement workers are: by the Rust
toolchain's `lld` with a symbol ordering file. Link once, write the ordering file for
that binary from the trained order committed for the target, then link again with it.
With `TRIERGON` the checkout and `TARGET` `aarch64-unknown-linux-gnu` or
`thumbv7neon-unknown-linux-gnueabihf`, from your project's directory (a cross build puts
the binary under `target/$TARGET/release` instead):

```sh
LLD="-C link-arg=-B$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/gcc-ld -C link-arg=-fuse-ld=lld"
cargo rustc --release --bin PLAYER -- $LLD
(cd "$TRIERGON" && cargo xtask link-order "$OLDPWD/target/release/PLAYER" "$OLDPWD/order.txt" \
    --trained "harness/link-order/$TARGET/playback-worker.txt")
cargo rustc --release --bin PLAYER -- $LLD -C link-arg=-Wl,--symbol-ordering-file=$PWD/order.txt -C link-arg=-Wl,--no-warn-symbol-ordering
```

[Measuring performance](docs/quality.md#measuring-performance) describes the trained
orders and how they are recorded.

## Documentation

- [Architecture](docs/architecture.md): layers, input and resource model, container contract
- [Quality](docs/quality.md): the reference gates, feature contracts, harness and measurement rules
- [Status](docs/status.md): verified scope and current results per module
- [Provenance](docs/provenance.md): the modules derived from FreeType, HarfBuzz and libass, and their licences
- [Contributing](CONTRIBUTING.md)

## Licence

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
Test media and specification texts keep their own terms. Patent licensing for codecs
is the responsibility of whoever ships them.

`triergon-font`, `triergon-shape`, `triergon-ass` and `triergon-raster` contain modules
derived from FreeType, HarfBuzz and libass, which keep those projects' licences too;
each crate's `LICENSE` holds the notices. Software that includes `triergon-font` credits
FreeType in its documentation, as [provenance](docs/provenance.md) gives.
