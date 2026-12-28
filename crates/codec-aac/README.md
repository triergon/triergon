# triergon-codec-aac

MPEG-4 AAC decoder for ADTS frames and raw AAC-LC access units. The ADTS decoder
supports Main, LC and LTP, HE-AAC (SBR) and HE-AAC v2 (Parametric Stereo). It depends on
[triergon-bitstream](../bitstream/README.md) and
[triergon-codec](../codec/README.md), whose `AudioDecoder` trait it implements and
whose `AudioFrame`, `ChannelLayout` and `Speaker` it re-exports.
[triergon-framing](../framing/README.md) reads the AudioSpecificConfig record. The caller supplies
complete access units and receives planar `f32` in the order described by `ChannelLayout`.

## Usage

```rust
use triergon_codec_aac::{AudioFrame, Decoder, adts};

// Two silent mono AAC-LC frames at 48 kHz; any ADTS stream works the same way.
let silent = [0xff, 0xf1, 0x4c, 0x40, 0x01, 0x7f, 0xfc, 0x00, 0xc8, 0x00, 0x07];
let stream = [silent, silent].concat();

let mut dec = Decoder::new();
let mut frame = AudioFrame::default();
let mut pos = 0;
while let Some((at, header)) = adts::find_frame(&stream, pos) {
    let au = &stream[at..at + header.frame_length];
    dec.decode(au, &mut frame)?; // replaces `frame`'s contents
    // frame.sample_rate, frame.layout.speakers(), frame.planes[i]
    assert_eq!((frame.sample_rate, frame.samples_per_channel), (48_000, 1024));
    pos = at + header.frame_length;
}
dec.reset(); // after a seek: drops overlap, prediction, PNS, SBR and PS history
# Ok::<(), triergon_codec_aac::DecodeError>(())
```

`AdtsHeader::parse` reads a seven-byte frame prefix. Its `frequency_index` field
contains the coded sampling-frequency index.

`examples/decode_aac.rs IN.aac OUT.f32` writes interleaved f32le and prints a JSON summary.

`RawLcDecoder` decodes one complete raw data block of at most 64 KiB to 1024 samples
per channel. `RawLcDecoder::from_audio_specific_config_in` validates a complete
AudioSpecificConfig of at most 4096 bytes. It accepts AAC-LC with an indexed
sample rate, 1024 samples per channel, no core dependency or SBR/PS, and a
fixed channel layout or a byte-aligned Program Configuration Element.
`RawLcConfig` holds the indexed
core rate and fixed channel configuration 1–7, 11, 12 or 14. `new`, `with_limits` and
`new_in` take that configuration. Its audible elements
follow the standard's channel configurations, including the distinct 7.1 Front, Back and Top layouts
([ISO/IEC 14496-3:2009/Amd.4](https://standards.iteh.ai/catalog/standards/iso/c0071f4c-5db7-4cf4-a32e-6b75c874d46d/iso-iec-14496-3-2009-amd-4-2013)).
`with_layout_in` with `compat::ffmpeg::layout::Policy::ConventionalSurround` gives FFmpeg's
default mapping instead: a back pair in configurations 5, 6, 11 and 14, and
configuration 7 as 7.1 Back. `with_program_config_in` takes the byte-aligned PCE of
channel configuration zero: up to eight channels with distinct speaker positions, coded
elements matched by type and tag, height information applied when its extension is
complete and its CRC-8 valid, and `Feature::RawProgramLayout` for an ambiguous mapping
([ISO/IEC 14496-3:2001/Cor.2:2004](https://standards.iteh.ai/catalog/standards/iso/09c0e8dc-4b21-438e-a1f1-665e44bfb859/iso-iec-14496-3-2001-cor-2-2004)).
That program stays in effect when a packet carries its own PCE. The configuration must
use 1024-sample frames; a packet carrying SBR is refused (`Feature::RawSbr`). The raw
decoder synthesises directly into the caller's reserved planes and reuses them.

## Features

| Feature | Default | Effect |
|---|---|---|
| `simd` | off | `std::simd` forms of the DCT-IV passes (SBR QMF banks and IMDCT), the SBR QMF windowing, the HF-generation covariance sums and the Parametric Stereo hybrid filters. Requires a nightly toolchain (`portable_simd`); `cargo xtask check-simd` uses the pinned one. |
| `reference-trace` | off | Captures the QMF samples supplied to Parametric Stereo for comparison. |

Without `simd` the crate builds on stable and uses the scalar code. Each vector lane
performs the scalar operations in the same order, so output is identical where the vector
unit follows IEEE 754 (AArch64); ARMv7 NEON flushes subnormals to zero.

The `AudioDecoder` report combines skipped or missing SBR, PS fallback, missing
channel elements and unchecked CRCs across the raw blocks of an ADTS access unit.

## Supported

| Area | Coverage |
|---|---|
| Transport | ADTS, CRC-protected or not, 1–4 raw data blocks per frame (CRC parsed, not checked); single raw AAC-LC blocks |
| Object types | Main (with prediction), LC, LTP |
| Elements | SCE, CPE (common window, M/S), LFE, CCE (dependent and independent coupling), DSE, FIL, PCE incl. height extension |
| Tools | Huffman section/scalefactor/spectral coding, pulse data, TNS, intensity stereo, PNS, sine/KBD windows, all window sequences |
| SBR | Implicit signalling; output at twice the core rate from the first SBR frame; all grid classes, coupled and balanced envelopes, up to 6 patches, limiter, sinusoids |
| PS | Implicit signalling (mono stream becomes stereo); 20- and 34-band hybrid, IID/ICC/IPD/OPD, switching between 20 and 34 bands |
| Rates | Sampling-frequency indices 0–12 |
| Layouts | ADTS configurations 1–7 and PCE layouts up to 93 channels; raw fixed configurations 1–7, 11, 12 and 14, and out-of-band PCE layouts with up to eight distinct speaker positions |

## Behaviour and limits

- `Decoder::sample_rate()` returns the output rate in Hz after the decoder has
  an ADTS configuration and `None` before then.
- `Decoder::decode` takes exactly one ADTS frame including its header. It clears and
  refills `out`, reusing capacity, because rate and layout can change between frames
  (implicit SBR/PS, a new PCE). A frame yields 1024 samples per raw data block, 2048 with
  SBR. A protected frame must contain all of its signalled checksum bytes.
  A malformed SBR payload in a bounded fill element is skipped without replacing
  the last accepted SBR header or time grid. The core audio remains available.
  A Parametric Stereo mode change needs new frequency-differential parameters
  (ISO/IEC 14496-26, the conformance part). To recover a time-differential mode change
  outside that constraint, the decoder reuses matching indices from the last
  coded envelope and fills the missing indices with zero. A malformed
  Parametric Stereo payload also disables the phase extension until valid data enables
  it again. A frame with missing SBR uses only its core bands and resets the carried
  envelope border. `Decoder::with_extension_policy` accepts
  `compat::ffmpeg::extensions::Policy::Reference` to retain the reference's differential
  history, phase enable state and carried envelope border.
- Both extension policies ramp from a zero mixing matrix when Parametric Stereo
  starts or resumes after a reset. They preserve stored imaginary mixing terms
  outside the active phase bands and preserve same-index history for a band layout
  read while Parametric Stereo is off. A repeated frame can repeat the decorrelator
  restart after a change of band layout. Missing SBR clears the high-band stereo
  output, including the contribution from earlier frames. A coarse IID mode that
  repeats fine IID indices outside its range causes mono fallback.
- SBR accepts six frequency patches. This extends the five-patch specification
  limit for streams that use a sixth patch. Signalled SBR checksums are read
  without verification.
- On error `out` is empty and the decoder stays usable. Errors are typed:
  `Unsupported(Feature)`, `Invalid(&str)` naming the syntax element,
  `Policy(&str)`, `Truncated`, `Budget(Error)`. A layout above the 93-plane output
  capacity is a policy refusal.
- `Decoder::decode_info` reports skipped or missing SBR, PS fallback, missing
  channel elements and unchecked checksums in the last successful access unit.
  It combines conditions from every raw data block. A refusal or `reset` clears it.
- A protected ADTS header's byte count includes its CRC and the declared
  position fields for blocks after the first. An ADTS length that cannot hold
  these fields is refused before the decoder applies the header.
- Storage that depends on the stream is charged to the decoder's budget before it is
  allocated. In-band reconfiguration (a PCE, a CPE in a mono stream, the start of SBR or
  PS, a coupling channel) builds its whole state, and the larger frame it needs, first.
  A refused charge is `DecodeError::Budget`: the access unit is dropped and nothing of
  the reconfiguration applies, so the next one decodes as if it had not arrived, except
  for an earlier raw data block of the same ADTS frame or a Main-prediction element
  decoded before the refusal. `Decoder::with_limits(Limits { live_storage_bytes })` sets
  the pool (32 MiB by default, enough for the largest layout switch: 48 elements with SBR
  and Main prediction, 16 coupling channels and 93 SBR planes, 18.6 MiB in all);
  `Decoder::new_in` charges a caller's `Budget`.
- Refused: SSR (`Feature::SsrGainControl`) and reserved sampling-frequency indices 13–15.
  ER, LD, ELD, USAC and 960-sample frames cannot be carried in ADTS; LATM/LOAS is not
  accepted.
- `ChannelLayout::speakers()` names each plane's position in triergon-codec
  [channel order](../codec/README.md#channel-order). ADTS configurations 5, 6
  and 7 use the standard's channel configurations, including the front-left-of-center and
  front-right-of-center channels in configuration 7. Ambiguous PCE layouts keep
  PCE element order.
- Dynamic range control data is skipped.
- ADTS leaves leading sample discard to the caller by default. The standalone priming
  policy also defaults to `Container`. Use
  `Decoder::with_policy(compat::ffmpeg::Policy::Reference)` for the conventional
  7.1 back layout, two SCEs mapped to FL then FR in configuration 2, stereo
  recovery for a CPE in configuration 1, recognised encoder priming signatures,
  and reference extension recovery. An explicit container edit can take
  precedence via `Decoder::with_priming_policy`.
- Perceptual noise substitution uses a deterministic linear congruential
  generator with seed `0x1f2e3d4c`. A band coded as noise in both channels of a pair
  with its M/S flag set uses the left channel's noise in both.
- M/S flags invert an intensity band's sign only when the element codes them per band
  (`ms_mask_present` 1), not when it sets M/S for the whole element.

## Known differences from FFmpeg

- The default decoder refuses a configuration-2 frame that carries a single SCE.
  With the reference policy it decodes the left channel and writes silence on the
  right. FFmpeg leaves the right channel unwritten.

## Conformance

- ISO/IEC 14496-3 (subpart 4: AAC and its SBR tool); QMF window from ETSI TS 101 980 Annex I
  Table I.1; QMF flowcharts from 3GPP TS 26.404 Figure 6 and TS 26.405 Figure 4.
- PS: H. Purnhagen, DAFx 2004 (mixing, hybrid filterbank, decorrelator structure),
  J. Breebaart et al., EURASIP JASP 2005:9 (the mixing for ICC modes 3..5, IPD/OPD phases)
  and 3GPP TS 26.405 (hybrid prototype Table 1, 20-band map Table 2). The `ps_data()`
  syntax, the Huffman books and every table and rule they do not print are recovered from
  FFmpeg 9.0.2's output by scripted probes
  ([harness/codecs/aac/ps](../../harness/codecs/aac/ps/README.md)), regenerated and checked
  by `cargo xtask codecs aac-ps-tables [--check]`. Observed behaviour, given by no
  available text: the decorrelator's lead delay and coefficient taper, the decorrelator
  state kept over the stream, the transient ducking, the IPD/OPD smoothing and the
  behaviour over frames, including a frame without its SBR element; the code names the
  probes of each.
- Some SBR tables (the noise table and the Huffman books other than SBR_F_ENVBAL30) are
  not transcribed from a document; codewords no conformance vector reaches are
  unverified. Provenance:
  [harness/codecs/aac/STATUS.md](../../harness/codecs/aac/STATUS.md).

Verification: [harness/codecs](../../harness/codecs/STATUS.md); results in
[docs/status.md](../../docs/status.md).
