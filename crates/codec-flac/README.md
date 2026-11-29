# triergon-codec-flac

FLAC decoder written from RFC 9639. It decodes one frame per access unit to planar `f32`
in FFmpeg's channel order (the [triergon-codec](../codec/README.md) `AudioDecoder`
contract), or to the lossless integer samples. It depends on
[triergon-codec](../codec/README.md), [triergon-bitstream](../bitstream/README.md) and
[triergon-framing](../framing/README.md) (STREAMINFO and frame headers).

## Usage

```rust
use triergon_codec_flac::{AudioFrame, DecodeError, Decoder};

fn decode(configuration: &[u8], frames: &[&[u8]]) -> Result<(), DecodeError> {
    // `fLaC` and the metadata blocks: the native stream header, Matroska CodecPrivate.
    let mut decoder = Decoder::new(configuration)?;
    let mut float = AudioFrame::default();
    let mut integer = decoder.integer_frame();
    for au in frames {
        let info = decoder.decode(au, &mut float)?; // or AudioDecoder::decode
        decoder.decode_integer(au, &mut integer)?; // integer.plane(0), ...
        let _ = (info.sample_rate, info.bits_per_sample, info.layout);
    }
    Ok(())
}
```

`examples/decode_flac` decodes the first FLAC track of a file (native FLAC, Ogg,
Matroska), read through the `triergon` facade, to interleaved f32le: the decoder's whole
output, without container trims. `--per-frame` prints each frame's format and
`--reject-crc` rejects frames whose CRC fails.

The `AudioDecoder` report marks unchecked CRCs under `Ignore` and failed CRCs
under `Report`. Use `Reject` to refuse frames with a failed CRC.

## Supported

The whole decoding process of RFC 9639: CONSTANT, VERBATIM, FIXED (orders 0 to 4) and LPC
(orders 1 to 32) subframes, wasted bits, Rice and Rice2 partitioned residuals (partition
orders up to 15) with escaped partitions, left/side, side/right and mid/side stereo,
4 to 32 bits per sample (the 33-bit side channel of 32-bit stereo included), 1 to 8
channels, block sizes up to 65535, fixed and variable blocking, and sample rates and
channel counts that change between frames.

## Behaviour and limits

- `decode` scales as FFmpeg converts its FLAC decoder output to `f32`: up to 16
  bits per sample the samples go through 16-bit (`(x << (16 - bits)) as i16 / 2^15`),
  above that through 32-bit (`(x << (32 - bits)) as f32 / 2^31`, which rounds 25- to
  32-bit samples to `f32`). `decode_integer` returns the samples themselves in
  an `IntegerFrame`. Its getters report the sample rate, layout, sample width and
  sample count for the stored planes.
- Rice residuals share a cache refill across several samples. The decoder checks
  the frame bit limit after each partition and rejects a partition whose final
  code crosses it.
- LPC prediction accumulates in 32 bits when RFC 9639 section 9.2.5's bound
  (sample bits + coefficient precision + log2 order <= 32) allows it, else in 64 bits;
  fixed predictors always use 32-bit arithmetic, which is exact modulo 2^32.
- The default CRC policy, `compat::ffmpeg::CrcPolicy::Ignore`, leaves
  `FrameInfo::crc_ok` unset. `Report` checks the CRC-16 and sets that field on
  decoded frames. `Reject` returns `DecodeError::CrcMismatch` when the check fails.
- A frame whose sample size differs from STREAMINFO's (or, without one, from the
  first frame's) is refused as `Unsupported`. Negative LPC shifts (RFC 9639
  section 9.2.6), a STREAMINFO maximum block size below 16, a block above the stream
  or format maximum, a predictor order above the first residual partition, wasted
  bits not below the sample size and a frame missing any byte of its CRC-16 are
  `Invalid`.
  For files with an empty first Rice partition, the decoder still consumes
  its parameter and returns the warm-up samples and any later residuals.
- Layout: FFmpeg's FLAC defaults (mono, stereo, 3.0, quad, 5.0(side), 5.1(side), 6.1,
  7.1; the five- and six-channel surround pair is side left/right where RFC 9639 says
  back/surround). A `WAVEFORMATEXTENSIBLE_CHANNEL_MASK` Vorbis comment in the
  configuration replaces it when the first such comment names exactly as many of the
  18 WAVEFORMATEXTENSIBLE speakers as STREAMINFO has channels. The parser accepts
  decimal and leading-zero octal as well as the hexadecimal form in RFC 9639 section
  8.6.2. A frame with another channel count uses the default layout of its count.
- An empty configuration decodes a stream picked up at a frame header (no STREAMINFO):
  each frame then supplies its own sample rate, and its sample size or the first
  frame's.
- A failed frame leaves the output empty and the decoder usable. FLAC frames carry no
  signal history. `reset` clears the sample size learned in a headerless stream.
- Storage: the channel buffers, the float output and the integer frames
  (`Decoder::integer_frame`) are charged to the decoder's `Budget` as they grow, and a
  refusal is `DecodeError::Budget`. The default `Limits::live_storage_bytes`, 7 MiB,
  holds the largest frame RFC 9639 allows (65536 samples of 8 channels, 2 MiB) in both
  outputs with the channel buffers of 32-bit stereo and a buffer's copy while it grows;
  `with_limits` and `new_in` set another limit or a shared pool.

## Conformance

RFC 9639. Test vectors (outside git): the IETF CELLAR decoder testbench (`subset`,
`uncommon`, `faulty`; CC0) and the streams `harness/codecs/flac/flac_vectors.py generate`
makes with FFmpeg's and the reference `flac` encoder, compared with FFmpeg's decoder in
[harness/codecs](../../harness/codecs/STATUS.md). The `flac-crc-reject` lane compares the
retained frame counts and PCM with FFmpeg under `crccheck+explode`, both refusing a frame
whose CRC fails. The
[integer PCM comparison](../../harness/features/flac-integer/contract.json) checks every
sample against the encoder's STREAMINFO checksum, including the low bits of 32-bit
samples, an unconfigured decoder's rate and layout change, and a clean frame, the same
frame with one footer bit flipped and a clean frame after it under each CRC policy. A
file with front left, top back centre and top back right speakers decodes to FFmpeg's
native PCM; its stereo mix is produced where the reference's stereo path refuses the
layout. Results are in [docs/status.md](../../docs/status.md).

Where the output differs from FFmpeg's:

- Channel masks accept the `0x` hexadecimal spelling in RFC 9639 section 8.6.2
  and also accept decimal and octal values, an optional sign, and a numeric
  prefix followed by other text.
- FFmpeg drops the channel mask of a stream whose channel count changes within the
  frames its demuxer probes (it labels even the first frames with the default layout);
  this decoder keeps the mask for every frame with STREAMINFO's channel count.
- Malformed streams whose decoded samples exceed their sample size are reproduced as
  FFmpeg wraps them in the 16- or 32-bit output, but the choice between 32- and 64-bit
  LPC accumulation is only known to match FFmpeg for valid streams.
