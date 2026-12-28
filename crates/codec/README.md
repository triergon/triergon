# triergon-codec

The decoder vocabulary shared by the codec crates: the `VideoDecoder` and
`AudioDecoder` traits, decoded audio as `AudioFrame` with a `ChannelLayout` of
`Speaker`s, stream downmix metadata, and the windows, inverse MDCT
and run-time integer division several decoders share. It depends on
[triergon-core](../core/README.md), whose storage types it re-exports for the decoders'
budgets, on [triergon-pixel](../pixel/README.md), whose picture views (`PictureView`,
`Plane`, `Colour`) it re-exports, and on [triergon-framing](../framing/README.md) for
`VideoCodec`. It contains no decoder: each codec crate implements one of the traits, and
a session that holds decoders of several kinds holds them boxed through these traits.

`VideoCodec` is the AVC/HEVC identity that the framing readers use. Both
`AudioCodec` and `VideoCodec` convert directly to a container's `CodecId`.

Use `AudioCodec::try_from` or `VideoCodec::try_from` to select an available
software codec from a container's `CodecId`. Unknown or unsupported IDs
return `Error::Unsupported`.

## Usage

```rust
use triergon_codec::{
    AudioDecoder, AudioFrame, DynAudioDecoder, DynVideoDecoder, Error, Speaker, VideoDecoder,
};

// A decoder of a codec chosen at run time refuses with the workspace `Error`.
fn video(decoder: &mut DynVideoDecoder, au: &[u8], pts: i64) -> Result<(), Error> {
    decoder.send(au, Some(pts))?;              // one Annex B access unit
    while let Some(picture) = decoder.receive() {
        // picture.width, .height, .bit_depth, .planes, .pts, .sar, .colour
    }
    Ok(())
}

// A concrete decoder refuses with its crate's own error.
fn audio<D: AudioDecoder>(decoder: &mut D, au: &[u8]) -> Result<(), D::Error> {
    let mut frame = AudioFrame::default();
    let decoded = decoder.decode(au, &mut frame)?;
    let _levels = decoded.downmix.unwrap_or_default();
    if !decoded.concealment.is_clean() {
        // Apply the application's policy for this access unit.
    }
    if let Some(i) = frame.layout.position(Speaker::LowFrequency) {
        let _lfe = &frame.planes[i][..frame.samples_per_channel];
    }
    Ok(())
}

// `boxed` turns the second into the first.
fn erase(decoder: impl AudioDecoder<Error: Into<Error>> + 'static) -> Box<DynAudioDecoder> {
    decoder.boxed()
}
```

Implementations: `triergon_codec_h264::Decoder` and `triergon_codec_hevc::Decoder`
(`VideoDecoder`); `triergon_codec_aac::Decoder`, `triergon_codec_ac3::Decoder` and
`triergon_codec_dca::Decoder`, and the FLAC, Opus, Vorbis and MPEG audio decoders
(`AudioDecoder`). [triergon-session](../session/README.md) selects the decoder for a codec.

## Concealment

A successful decode returns PCM and the conditions the decoder encountered in that
access unit. Use `decoded.concealment.is_clean()` to check whether any condition
was reported and `contains` to inspect a specific flag. Conditions can occur together.
A player can render the samples and log the flags. A caller that requires verified
checksums can reject output with `CHECKSUM_FAILED` or `CHECKSUM_UNVERIFIED` and
select a checking policy when the decoder offers one. The flags describe the access
unit as a whole. An end-of-stream flush emits previously decoded samples.

## Supported

| Item | Meaning |
|---|---|
| `VideoDecoder` | `send(au, pts) -> Result<(), Self::Error>`, `receive() -> Option<PictureView>`, `flush`, `reset`; `Send` |
| `AudioDecoder` | `decode(au, &mut AudioFrame) -> Result<Decoded, Self::Error>`, `reset`; `delay()` (samples a stream starts with that carry no signal, 0 by default) and `flush(&mut AudioFrame)` (samples held back at the end, none by default); `Send` |
| `AudioFrame` | `sample_rate`, `layout`, `samples_per_channel`, `planes`: planar `f32`, full scale 1.0; `sample_format` (`SampleFormat::Float`, `S16`, `S32`): the sample format the decoder computes in, which a mixer may match |
| `ChannelLayout` | speaker of each plane in plane order; `new`, `unspecified(n)` (no positions), `speakers`, `channels`, `position`, `mask`, `EMPTY`, `MONO`, `STEREO`, `CAPACITY` |
| `vorbis_order`, `flac_order`, `native_order` | the Vorbis/Opus and FLAC coded channel orders, and the plane each coded channel goes to |
| `mdct::Imdct` | inverse MDCT and DCT-IV for any `N` with `N / 4` a product of 2, 3 and 5: an iterative mixed-radix FFT over split real and imaginary planes; `new` charges its tables to a budget |
| `Speaker` | loudspeaker position; `mask()` gives its WAVEFORMATEXTENSIBLE or extended bit |
| `Decoded` | optional stream downmix levels and a set of concealment conditions for the access unit |
| `CrcPolicy` | `Ignore` leaves the checksum unchecked, `Report` verifies it and reports the result, and `Reject` refuses a mismatch. The decoder defines its default and the policies it supports. |
| `DownmixLevels` | `center`, `surround`, `lfe` gains and `SurroundEncoding` (`None`, `Dolby`, `ProLogicII`) |
| `Error` (associated) | the decoder's error type: `DecodeError`, or a codec crate's own `DecodeError` with the same classes and more detail; each is `Copy` and converts to `triergon_core::Error` without formatting or allocating |
| `DecodeError` | `Unsupported`, `Invalid`, `Policy` (each with a `&'static str` naming the feature, check or cap) and `Budget` (a refused storage charge): the error of the H.264, HEVC, DTS, MPEG audio, Opus and Vorbis decoders |
| `boxed::<E>()` | the decoder behind a box with its errors converted to `E` |
| `DynVideoDecoder`, `DynAudioDecoder` | `dyn VideoDecoder<Error = Error>` and `dyn AudioDecoder<Error = Error>`: a decoder of a codec chosen at run time |
| `AudioFrame::try_resize` | sizes the planes, charging the frame's capacity to a decoder's `Reservation` first |
| `kbd_window` | rising half of a Kaiser-Bessel-derived window of any length and alpha |
| `vorbis_window` | rising slope of the power-complementary window Vorbis and CELT overlap by |
| `divide`, `divide_u32` | `a / b` rounded towards zero for `b > 0`; on 32-bit ARM, whose baseline has no divide instruction, an exact double division instead of the library routine |
| `Divisor` | quotient and remainder by one divisor fixed at run time, as a multiplication and a shift, exact while dividend times divisor stays below 2^31 |

### Channel order

A `Speaker`'s discriminant is its bit index in the channel mask. The first eighteen
positions follow WAVEFORMATEXTENSIBLE. The optional `reference-trace` feature
exposes `ChannelLayout::name()` and `Speaker::name()` for textual comparisons. The `compat::ffmpeg::default_layout` policy assigns positions
by channel count when the stream supplies none.

| Id | Speakers |
|---|---|
| 0–8 | FL, FR, FC, LFE, BL, BR, FLC, FRC, BC |
| 9–17 | SL, SR, TC, TFL, TFC, TFR, TBL, TBC, TBR |
| 31–40 | WL, WR, SDL, SDR, LFE2, TSL, TSR, BFC, BFL, BFR |

Every decoder emits one plane per speaker in ascending id order. The one exception is an
AAC program configuration element that maps to no known layout: its planes
keep the element order of the PCE.

## Behaviour and limits

- **Video.** `send` takes one Annex B access unit and a caller timestamp; the
  timestamp is carried through reordering to `PictureView::pts` and is never
  interpreted. A refusal stops the access unit at the first failing NAL unit.
  `receive` returns pictures in output order; the view borrows the
  decoder until the next call. `flush` makes every remaining picture receivable at
  end of stream; `reset` drops all state except parameter sets after a
  discontinuity. How planes, strides and crop offsets are laid out is described in
  [triergon-pixel](../pixel/README.md).
- **Audio.** `decode` replaces the contents of `out` with the output of one access
  unit; `samples_per_channel == 0` means it produced none. Rate and layout may change
  between frames. `AudioFrame::clear` drops samples and keeps allocations. `reset`
  drops all signal history.
- **Layouts.** `ChannelLayout` stores up to `CAPACITY` (93) speakers inline, so it is
  `Copy` and comparing or caching one never allocates; `new` returns `None` beyond
  that. 93 is the largest AAC PCE (15 front, 15 side and 15 back channel pair
  elements plus 3 LFEs); AC-3 stays at 16 planes and DTS at 8. Equality and hashing
  compare speakers in plane order. `mask()` is 0 when a position repeats, because no
  FFmpeg mask describes such a layout.
- **Downmix metadata.** `AudioDecoder::decode` returns the stream's mix levels when
  it carries them (AC-3 and E-AC-3). `DownmixLevels::default()` is the conventional
  −3 dB centre and surrounds (1/√2) with LFE omitted and no surround encoding, for
  streams that carry none.
- **Errors.** A refusal leaves the decoder usable. Convert the typed error to
  `triergon_core::Error` to keep its class and detail across decoder kinds.
  Typed errors are available from each codec crate's own `decode`/`send`.

## Conformance

Speaker ids and names follow FFmpeg's channel layout API (`AV_CHAN_*`, `AV_CH_*`). The
[inverse transforms](../../harness/features/dsp-imdct/contract.json) are compared with
the cosine definitions and with FFmpeg's, the
[windows](../../harness/features/dsp-windows/contract.json) and
[divisions](../../harness/features/dsp-divide/contract.json) with their exact
definitions, and the decoders through these traits in
[harness/codecs](../../harness/codecs/STATUS.md); results are in
[docs/status.md](../../docs/status.md).
