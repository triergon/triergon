# triergon-codec-ac3

AC-3 and E-AC-3 decoder written from ATSC A/52:2018 (main body, Annex D alternate bit
stream information, Annex E), on [triergon-codec](../codec/README.md) and
[triergon-bitstream](../bitstream/README.md). It decodes one access unit at a time to
planar `f32` in native channel order and exports stereo downmix metadata. Downmixing
and resampling belong to the caller.

## Usage

```rust
use triergon_codec_ac3::{AudioFrame, DecodeError, Decoder, access_unit_len};

fn decode_stream(stream: &[u8]) -> Result<(), DecodeError> {
    let mut dec = Decoder::new();
    let mut frame = AudioFrame::default();
    let mut pos = 0;
    while pos < stream.len() {
        let len = access_unit_len(&stream[pos..])?;
        let info = dec.decode(&stream[pos..pos + len], &mut frame)?;
        // info.sample_rate, info.layout, info.downmix, info.concealed
        pos += len;
    }
    Ok(())
}
```

`Decoder::with_limits(Limits { live_storage_bytes })` gives the decoder its own storage
pool and `Decoder::new_in(&budget)` charges a caller's `Budget`.
`.with_options(DecoderOptions { crc, noise, compat })` selects the CRC policy
(`CrcPolicy::Ignore`, `Report` or `Reject`), the noise mode (`NoiseMode::Normal` or
`Off`) and the output conventions (`compat::ffmpeg::Policy`).
`examples/decode_ac3.rs` writes interleaved f32le.

## Features

| Feature | Default | Effect |
|---|---|---|
| `reference-trace` | off | `Decoder::set_trace` and `Decoder::trace`: the bit positions of each access unit's frames and blocks (`FrameTrace`, `BlockTrace`), for comparison |

The `AudioDecoder` report combines block repeats, truncation, unsupported coding
tools and checksum conditions across the access unit. `FrameInfo::concealed`
holds the reason for the first substituted block.

## Supported

| Area | Coverage |
|---|---|
| AC-3 | bsid 0–8 including Annex D alternate syntax; the reference policy accepts bsid 9/10 at half/quarter sample rate |
| E-AC-3 | bsid 11–16; independent substream 0 with dependent substreams (up to 16 channels); 1/2/3/6-block frames |
| Channels | acmod 1/0 to 3/2 with and without LFE, dual mono 1+1 |
| Rates | 32, 44.1, 48 kHz, and the bsid 9/10 rates down to 8 kHz |
| Tools | D15/D25/D45 exponents, parametric and delta bit allocation, all quantizers, coupling with phase flags, rematrixing, block switching, dynamic range (dynrng), E-AC-3 frame exponent strategy, AHT, SPX |

Access units: one AC-3 syncframe, or one E-AC-3 independent substream 0 plus its
dependents. `access_unit_len` splits a stream the same way FFmpeg's parser does.
Further independent programs are skipped.

## Behaviour and limits

- `decode` replaces `out` and reports `SampleFormat::Float` for decoded
  samples. A refusal leaves `samples_per_channel == 0`.
  A sample-rate change clears transform delay lines. `reset` also clears
  concealment history and restarts the reference noise sequence.
- Planes follow the triergon-codec [channel order](../codec/README.md#channel-order); 7.1
  is FL FR FC LFE BL BR SL SR.
- Refused with `Unsupported(Feature)`: bsid > 16, reserved fscod2 and stream type 3, and
  E-AC-3 reduced sample rates under `Policy::Reference`.
- Mono and dual-mono E-AC-3 frames decode without coupling after a channel-mode change.
- Concealment (A/52 7.10 block repeat): a damaged block repeats the previous block for
  the rest of the frame. With CRC reporting or checking disabled, a truncated AC-3
  frame outputs six copies of the last block. A truncated E-AC-3 frame outputs nothing.
- `CrcPolicy::Reject` refuses syncframes whose CRC fails with `DecodeError::CrcMismatch`,
  and a truncated AC-3 frame, whose CRC words are missing, with `DecodeError::Truncated`;
  `CrcPolicy::Report`, the default, decodes them and reports the failure.
  `CrcPolicy::Ignore` leaves `FrameInfo::crc_ok` false and reports an unchecked checksum.
- Grouped mantissa codes above the quantizer's range, which A/52 does not define, decode
  with the formula of the valid codes.
- Not applied, as in FFmpeg: dialnorm, compr, transient pre-noise processing (parsed).
- `FrameInfo::downmix` supplies complete stereo downmix gains for a multichannel
  program. The specification policy uses the independent substream's metadata.
  The reference policy uses the last decoded syncframe's metadata.
- Memory: about 80 KB per active substream plus about 30 KB of tables and buffers; no
  steady-state allocation. Each dependent substream's state and the output frame the
  decoder sizes are charged to its budget first (`Limits::live_storage_bytes`, 4 MiB by
  default); a refused charge is `DecodeError::Budget` and the decoder stays usable.

### Reference compatibility

`Decoder::new()` follows A/52. It refuses AC-3 bitstream IDs 9 and 10 and enhanced
coupling, and accepts Annex E reduced rates. A/52 prints no hearing threshold for those
rates; the column used is this crate's choice. The default reports the independent
substream's downmix levels, including any levels from Annex D, and publishes an Annex D
preferred stereo downmix when signalled.

`Decoder::with_policy(compat::ffmpeg::Policy::Reference)` selects these conventions
for compatible playback and comparisons.

- Noise: bap-0 dither, AHT zero-bin fill and SPX blending noise use FFmpeg's seed-zero
  noise stream (additive lagged generator, lags 24 and 55) in the same draw order, so
  dithered output matches sample for sample. The specification mode uses a private
  xorshift generator. `NoiseMode::Off` replaces all noise with zero.
- The first block of a stream that mixes transform lengths rewrites the delay lines as
  FFmpeg does.
- hebap 4 vector quantization (Table E4.4) decodes index `i` with row `i + 1` and index 31
  as zero.
- A dependent substream whose rate or block count differs from the core is dropped and
  the core is output alone (`Invalid` with `Policy::Specification`).
- Reading past the frame end yields zero bits (an error with `Policy::Specification`).
- E-AC-3 reduced sample rates are refused. AC-3 bitstream IDs 9 and 10 are decoded
  at half and quarter rate respectively, with the decay and hearing threshold
  indices adjusted for the rate shift.
- Downmix levels come from the last syncframe, using main-body levels for AC-3.
- Enhanced coupling uses block-repeat concealment with `Feature::EnhancedCoupling`
  in `FrameInfo::concealed`.

In specification mode, each full-bandwidth channel uses the block’s dither
flag for zero-bit mantissas. Coupled channels dither independently after
decoupling, and AHT channels dither after the inverse AHT. The reference
policy fills zero-bit AHT bins before the inverse transform. Coupling delta
bit-allocation offsets count from the first coupling band (A/52 5.4.3.51).

## Conformance

ATSC A/52:2018; `src/spec_tables.rs` is generated from its text by
`harness/codecs/ac3/gen_tables.py`. The decoder is compared with FFmpeg's in
[harness/codecs](../../harness/codecs/STATUS.md), whose
[ac3 notes](../../harness/codecs/ac3/STATUS.md) hold the derivations and tools.
`examples/strip_dither.rs` rewrites a stream without dither, and the
[dither-free comparison](../../harness/codecs/nodither-streams.json) checks the pinned
rewritten stream and exact AC-3 PCM; it declares observed binary32 and truncation
diagnostic differences, and one E-AC-3 diagnostic for bytes before the first syncframe.
The `ac3-crc-reject` and `eac3-crc-reject` lanes of the
[CRC comparison](../../harness/codecs/crc-damage.json) compare frame counts and PCM
under `CrcPolicy::Reject` with FFmpeg under `crccheck+explode`. Results are in
[docs/status.md](../../docs/status.md).

- Not compared with FFmpeg: dual mono, 2/3-block E-AC-3 frames, `blkswe`, AHT on
  coupling and LFE channels, dependents without channel map, and E-AC-3 reduced sample
  rates with `Policy::Specification`. The bsid 9/10 comparison covers synthetic probe
  streams.
- Error concealment on corrupt mono/stereo/2.1 input can differ from FFmpeg in a few
  frames.
