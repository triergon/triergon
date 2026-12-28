# triergon-codec-hevc

H.265/HEVC decoder for Annex B byte streams, written from Rec. ITU-T H.265 (V11,
01/2026). It is a codec-layer crate that depends on
[triergon-bitstream](../bitstream/README.md), [triergon-codec](../codec/README.md) (it
implements `VideoDecoder`) and [triergon-framing](../framing/README.md) (Annex B units
and the decoded picture buffer). It decodes the Main, Main 10 and Main Still Picture
profiles (4:2:0, 8 and 10 bit) to cropped pictures in output order, single-threaded. It
does not scale, convert colour or conceal errors.

## Usage

```rust
use triergon_codec_hevc::{DecodeError, Decoder, Row};
use triergon_framing::{compat::nal::AccessUnitSplitter, nal::Codec};

fn decode_stream(stream: &[u8]) -> Result<(), DecodeError> {
    let mut dec = Decoder::new();
    for au in AccessUnitSplitter::new(Codec::Hevc, stream) {
        dec.send(au, None)?;               // one Annex B access unit, opaque Option<i64> pts
        while let Some(pic) = dec.receive() {
            match pic.planes[0].row(0) {   // Row::U8 for 8-bit, Row::U16 for 10-bit
                Row::U8(r) => { /* ... */ }
                Row::U16(r) => { /* ... */ }
            }
        }
    }
    dec.flush();                           // end of stream: output the remaining pictures
    while let Some(pic) = dec.receive() { /* ... */ }
    Ok(())
}
```

`send_nal` takes one NAL unit without start code, with a timestamp for any picture it
starts. After `flush` the decoder stands as after `reset`, but for the pictures still
to be received: decoding resumes at the next random access point. `reset` drops the
DPB and any partial picture.
`Decoder::with_limits(Limits { live_storage_bytes })` sets the storage budget;
`Decoder::new_in` charges a caller's `Budget` instead. `receive` returns a shared
[owned picture](../pixel/README.md). `Picture::view()` borrows its cropped planes without
copying, and `write_raw` on a plane appends visible bytes or little-endian words.
A missing sample aspect ratio is `None`.

The `decode_hevc` example writes planar YUV and one JSON line per picture.

## Features

| Feature | Default | Effect |
|---|---|---|
| `reference-trace` | off | Picture order counts and the `decode_hevc` comparison example |
| `simd` | off | `std::simd` kernels for motion compensation, deblocking and SAO. Requires a nightly toolchain (`portable_simd`); `cargo xtask check-simd` uses the pinned one. |

Without `simd` the crate builds on stable and uses the scalar code, which produces
identical output.

## Supported

| Area | Coverage |
|---|---|
| Profiles | Main, Main 10, Main Still Picture; 4:2:0, 8 and 10 bit |
| Parameter sets | VPS, SPS (VUI, HRD skipped), PPS, scaling lists incl. prediction |
| Slices | Dependent slice segments, tiles, wavefront parallel processing (decoded serially), list modification, entry points |
| Coding | CTB 16–64, AMP, transform skip, transquant bypass, sign data hiding, PCM |
| Prediction | Intra (planar, DC, 33 angular, strong smoothing, constrained intra); merge, AMVP, TMVP; default and explicit weighted prediction |
| Loop filters | Deblocking and SAO with slice/tile boundary control |
| References | Short-term RPS with inter-RPS prediction, long-term references, CRA/BLA/IDR, RASL/RADL handling, missing-reference generation |
| Output | The decoded picture buffer of `triergon-framing`'s `picture_output`: output and removal of C.5.2.2–C.5.2.4 (reorder, latency and buffering limits of the highest sub-layer), `no_output_of_prior_pics`, `pic_output_flag`; conformance-window cropping, VUI SAR and colour description |

## Behaviour and limits

- `Picture` carries its cropped dimensions, bit depth, optional `sar` and `colour`.
  Its three 4:2:0 planes share the charged frame storage. The caller's `pts` stays
  with the picture through reordering. The optional `reference-trace` feature
  exposes `poc()`.
- Errors use `triergon_codec::DecodeError`. `Unsupported(&str)` names the feature,
  `Invalid(&str)` the failed check or missing parameter set, `Policy(&str)` the exceeded
  cap, and `Budget(triergon_core::Error)` a refused storage charge. Conversion to
  `triergon_core::Error` preserves the error class and detail.
- Refused with `Unsupported`: monochrome, 4:2:2, 4:4:4, separate colour planes, bit depth
  above 10, unequal luma and chroma bit depth, every SPS range-extension tool, PPS
  range-extension tools under RExt profiles, SCC extensions.
- NAL units with `nuh_layer_id > 0` are skipped, so the base layer of a multi-layer
  stream decodes. PPS extension bits are ignored for Main profiles. SEI is ignored
  (decoded picture hashes are not checked).
- RASL pictures associated with an IRAP whose NoRaslOutputFlag is 1 are skipped
  (8.1.3). IDR and BLA set the flag, as do CRA pictures at bitstream start, immediately
  after EOS, or that bring another SPS than the sequence before them (such a CRA is
  handled as a BLA). Another SPS at a picture that is not an IRAP is refused.
- Every slice segment is decoded with the SPS and PPS its picture started with. A
  segment that names another PPS than its picture's and a segment whose address does not
  increase within the picture are refused.
- A field outside the range its SPS gives it is accepted where decoding does not depend
  on the range: the initial QP (each slice's QP is checked), the quantisation group and
  parallel merge sizes, the smallest PCM block, and, above the declared buffer size, a
  reference picture set of up to 16 pictures and a reorder depth of up to 15.
- Limits: picture size capped at level 6.2 (35,651,584 luma samples, 16,888 per side)
  before allocation; DPB size from `sps_max_dec_pic_buffering` (at most 16).
- Storage: pictures (also while a caller holds one), the decoded picture buffer, the
  frame pool, collocated motion, block and CTB maps, parameter sets, tile and scan
  tables, the SAO band buffer and the RBSP being parsed are charged to the budget before
  they are allocated; a refused charge is `DecodeError::Budget` and that picture is not
  started. A frame returns to the pool (one spare per bit depth) when the last picture
  showing it drops; the maps follow the picture size. The 1.25 GiB default holds the
  largest accepted picture (8192×4352, 107 MB in 10-bit storage) in the 6-picture DPB
  level 6.2 allows at that size (A.4.2), plus the pool and two held output pictures (nine
  frames, 963 MB) and about 70 MB of motion, maps and tables, leaving about 30% for slice
  data. A 2160p Main 10 stream with a full 16-picture DPB needs about 0.5 GB.
- A slice error abandons the rest of the picture; what was decoded is still output.
  Behaviour on corrupt streams is not compared with FFmpeg's concealment.

## Conformance

Rec. ITU-T H.265 (V11, 01/2026). Tables are transcribed or regenerated from the text with
the table or equation number in a comment.

The decoder is compared with FFmpeg's on the conformance streams; the commands are in
[harness/codecs/hevc](../../harness/codecs/hevc/STATUS.md). The
[correctness manifest](../../harness/codecs/correctness-manifest.json) registers the
chroma, bit-depth, transform-skip rotation and malformed extension streams it refuses,
with the exact refusal and the pictures both sides produce before it. Results are in
[docs/status.md](../../docs/status.md).
