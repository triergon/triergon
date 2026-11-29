# triergon-codec-dca

DTS Coherent Acoustics core decoder (ETSI TS 102 114), including the XCh and X96
extensions carried inside the core frame, on [triergon-codec](../codec/README.md) alone.
It decodes one core frame at a time to planar `f32` in FFmpeg's native channel order.
The caller separates DTS-HD extension substreams (XBR, XLL, LBR, or XXCh/X96 in an
extension substream) from the core. A standalone extension substream returns
`DecodeError::Unsupported("DTS-HD extension substream")`.

## Usage

```rust
use triergon_codec_dca::{AudioFrame, DecodeError, Decoder};

fn decode_frames<'a>(frames: impl IntoIterator<Item = &'a [u8]>) -> Result<(), DecodeError> {
    let mut dec = Decoder::new();
    let mut frame = AudioFrame::default();
    for core_frame in frames {               // one complete core frame per call
        dec.decode(core_frame, &mut frame)?; // replaces `frame`'s contents
        // frame.sample_rate, frame.layout.speakers(), frame.planes[i]
    }
    dec.reset(); // after a seek: drops ADPCM, LFE and synthesis history
    Ok(())
}
```

`examples/decode_dts.rs IN.dts [OUT.f32]` splits a stream by sync and FSIZE, skips
extension substreams and writes interleaved f32le. `--reference-prototype` selects
the reference policy for PCM comparisons.

The `AudioDecoder` report marks signalled but unchecked CRCs and core extensions
that are missing or skipped.

## Supported

| Area | Coverage |
|---|---|
| Packing | 16-bit and 14-bit words, big and little endian (`Packing::detect`) |
| Channels | AMODE 0–9 with or without LFE; XCh adds one back-centre channel (6.1) |
| Rates | All core sample rates; X96 doubles the output rate |
| Frames | 8–128 blocks, 1–16 subframes, 1–4 subsubframes |
| Coding | Huffman and block-code quantizers, all ABITS and scale-factor tables, transient mode, ADPCM prediction, high-frequency VQ, joint intensity, sum/difference |
| Synthesis | 32-band QMF (both filter banks), 64-band QMF for X96, LFE 64x and 128x interpolation |
| Extensions | XCh (one channel), X96 revisions 1–8 |

## Behaviour and limits

- `decode` replaces `out` and reports `SampleFormat::Float` for decoded
  samples. A refusal leaves `samples_per_channel == 0`.

- Output layout: AMODE 0 → FC; 1–4 → FL FR; 5 → 3.0; 6 → 3.0(back); 7 → 4.0; 8 →
  quad(side); 9 → 5.0(side). The LFF field adds LFE; XCh adds BC. Planes follow the
  triergon-codec [channel order](../codec/README.md#channel-order), e.g. 5.1(side) is FL
  FR FC LFE SL SR and 6.1 is FL FR FC LFE BC SL SR.
- 14-bit packings are normalized to 16-bit big endian; FSIZE counts bytes of the 16-bit
  equivalent stream, as in FFmpeg.
- Errors are `triergon_codec::DecodeError`: `Unsupported(&str)` names the feature,
  `Invalid(&str)` the failed check, and `Budget(triergon_core::Error)` is a refused charge.
  Refused: AMODE 10–15, deficit samples (SHORT ≠ 31), XXCh inside the core frame, XCh with
  more than one channel. A DSYNC mismatch is `Invalid`.
- A failed frame leaves signal history intact, even if its header changes the
  stream configuration. The next frame uses the last accepted frame’s history.
- X96 with REVNO 0 or above 8 is ignored and the core is decoded at the core rate.
- Not applied, as in FFmpeg: dynamic range (RANGE), dialog normalization. TIMES, AUX and
  OCRC are skipped; PSC is read and ignored. Signalled header and side-information CRCs
  are reported as unchecked under the decoder's fixed `CrcPolicy::Ignore`.
  ETSI TS 102 114 §5.3 specifies that the core CRCs are read without testing them.
- Buffers are sized to the stream; there is no steady-state allocation. Subband sample
  rows, the X96 rows and 64-band synthesis history, synthesis scratch, the normalization buffer
  of 14-bit and little-endian packings and the output frame are charged to the decoder's
  budget before they grow (`Limits::live_storage_bytes`, 2 MiB by default; the largest
  frame the syntax allows, 128 blocks with X96 and eight 8192-sample planes, needs about
  0.7 MiB). `Decoder::with_limits` sets the limit and `Decoder::new_in` charges a caller's
  `Budget`; a refused charge is `DecodeError::Budget` and drops the frame like any other
  error.
  Refusing the initial subband rows releases their predictor-history storage.

The default uses the Annex D.8 prototype for 32-band perfect reconstruction (FILTS = 1)
and the Table 6-11 interpolation filter for X96 LFE. It carries the predictor history
across frame-size growth and retains decimated LFE samples across frames.
Zero-bit X96 bands receive deterministic uniform noise scaled by their transmitted
scale factor (Table 6-10).

Use `Decoder::new().with_policy(compat::ffmpeg::Policy::Reference)` for reference PCM.
The policy selects the reference decoder's effective prototype (a difference of up to
5.9e-6), a two-tap X96 LFE interpolator (0.75/0.25), a predictor history reset on
frame-size growth, and periodic LFE history refill after short frames.
It leaves zero-bit X96 bands silent.

### Decoder conventions

- Synthesis gain: 0.25·2^7.5 for the 32-band bank and 0.25·2^8.5 for the 64-band bank,
  with PCM/2^23 as full scale (C.3.6 leaves the scale open).
- Dequantized subband samples, ADPCM output, VQ samples, joint copies, decimated LFE and
  X96 residuals saturate to 24 bits.

## Tables

`src/tables.rs` is generated from the ETSI TS 102 114 V1.6.1 text by
`harness/codecs/dca/gen_tables.py`, which also corrects two printed errata (Table D129
prints level 37 twice; Table D65 drops levels ±31/±32 at a page break and is taken from
V1.3.1).

The Annex D.10 VQ codebooks (D.10.1 ADPCM, 4096×4; D.10.2 high-frequency VQ, 1024×32) are
normative but not printed in any edition. They, and the perfect-reconstruction prototype
in `src/compat/ffmpeg/pr_table.rs`, are recovered black-box from the reference decoder's output on
synthetic probe streams. Running
`harness/codecs/dca/regenerate_tables.sh SPEC_V161_TXT` with FFmpeg 9.0.2 on `PATH`
rebuilds `src/vq.rs` and `src/compat/ffmpeg/pr_table.rs` and checks that they are byte-identical to the
committed files.

## Conformance

`harness/codecs/pcm-policies.json` compares default and compatibility PCM for
the synthesis window, X96 LFE interpolation and retained predictor and LFE history.
Build the `write_stream` example with `fixture-writer` and pass its executable to
[`prepare_policy.py`](../../harness/codecs/dca/prepare_policy.py) to generate and
verify the authored vectors. The codec harness prepares the two source-derived
X96 vectors with `cargo xtask codecs derive`.

ETSI TS 102 114 V1.6.1 (Table D65 from V1.3.1). The compatibility policy is compared with FFmpeg's in
[harness/codecs](../../harness/codecs/STATUS.md); the test fingerprints in
`tests/data/synthetic.fp` are regenerated by `harness/codecs/dca/make_fingerprints.sh`,
and [harness/codecs/dca/STATUS.md](../../harness/codecs/dca/STATUS.md) records how the
tables were derived. Results are in [docs/status.md](../../docs/status.md). Where the
output differs from FFmpeg's:

- The default zero-bit X96 noise sequence can differ between decoders.
- X96 residuals at scale index 61/62 with extreme overload differ from FFmpeg.
- Termination frames (FTYPE = 0) decode here; FFmpeg's parser merges them with the next
  frame.

Not compared with FFmpeg: X96 and XCh in one frame, sum/difference with X96.
