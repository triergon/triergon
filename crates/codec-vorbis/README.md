# triergon-codec-vorbis

Vorbis I decoder written from the Vorbis I specification (Xiph.Org, 2020-07-04 revision
with the 2015 errata). It decodes one audio packet per access unit to planar `f32` in
FFmpeg's channel order (the [triergon-codec](../codec/README.md) `AudioDecoder`
contract). It depends on [triergon-codec](../codec/README.md) (`AudioFrame`, layouts, the
shared inverse MDCT and window slope, the storage budget),
[triergon-bitstream](../bitstream/README.md) (`LsbReader`, `LsbWindow`) and
[triergon-framing](../framing/README.md) (identification header, Xiph lacing).

## Usage

```rust
use triergon_codec_vorbis::{AudioFrame, DecodeError, Decoder};

fn decode(configuration: &[u8], packets: &[&[u8]]) -> Result<(), DecodeError> {
    // The identification, comment and setup headers, Xiph-laced (Matroska
    // CodecPrivate); `Decoder::from_headers` takes the three packets of an Ogg stream.
    let mut decoder = Decoder::new(configuration)?;
    let mut frame = AudioFrame::default();
    for packet in packets {
        if decoder.decode(packet, &mut frame).is_ok() {
            // frame.samples_per_channel samples in frame.planes, at frame.sample_rate.
        }
    }
    Ok(())
}
```

`Decoder::with_limits` sets the decoder's own pool; `Decoder::new_in` and
`Decoder::from_headers_in` charge a caller's `Budget` instead.
`Decoder::from_headers_with_limits` sets the storage limit for separate headers.
`examples/decode_vorbis` decodes the first Vorbis track of a file, read through the
`triergon` facade, to interleaved f32le: the decoder's whole output, without container
trims. In a chained Ogg file each link's headers either continue the decoder (when they
repeat) or start a new one.

The `AudioDecoder` report marks packets that reach the end of the input while
reading a floor or residue and still produce a decoded block.

## Supported

The whole of Vorbis I: codebooks with lookup types 0, 1 and 2 (ordered, sparse and
single-entry codebooks), floor 0 (LSP) and floor 1, residue types 0, 1 and 2, mappings
with submaps and square-polar coupling, every mode and block size (64 to 8192, with
the hybrid windows between short and long blocks), 1 to 93 channels (the most an output
layout holds) at any sample rate.

## Behaviour and limits

- `decode` replaces `out` and reports `SampleFormat::Float` for decoded
  samples. A refusal leaves `samples_per_channel == 0`.

- Each packet yields the samples from the centre of the previous block to the centre
  of its own (`previous / 4 + current / 4`); the first packet after construction or
  `reset` primes the overlap and yields none. Without that priming output, a stream's
  output starts where FFmpeg's does after its decoder skips it. The end trim of a stream
  (its last packet cut to the final granule position) belongs to the container reader.
- Over- and underspecified Huffman trees are refused except a single-entry codebook of
  length 1, which reads one bit (errata 20150226), and a codebook without used entries,
  from which nothing decodes.
- An exhausted floor packet contributes a silent block in every channel (Vorbis I
  section 4.3.2). An exhausted residue retains the values already decoded
  (section 8.6.2). `Decoder::with_policy(compat::ffmpeg::Policy::Reference)` continues
  floor and residue decoding with implied zero bits. Floor 0 curves use single precision.
- Floor 1 Y values far outside the floor's range (a codebook codes up to 2^24) are
  unwrapped as Vorbis I section 7.2.4 computes them, without wrapping; the curve then
  clamps each level to the range.
- Inverse coupling takes the positive branch only for a positive magnitude (Vorbis I
  section 4.3.5). `Decoder::with_policy(compat::ffmpeg::Policy::Reference)` takes that
  branch for either sign of zero as well.
- Layout: the Vorbis I channel orders mapped to FFmpeg's native layouts (mono, stereo,
  3.0, quad, 5.0, 5.1, 6.1, 7.1). Beyond eight channels the planes stay in coded order
  under a layout without positions (`ChannelLayout::mask() == 0`), where FFmpeg reports an
  unspecified order.
- Malformed packets return `DecodeError::Invalid` and leave the
  decoder usable; malformed headers are `Invalid`, a version other than 0 `Unsupported`.
- Memory: everything the stream sizes is charged to the decoder's budget before it is
  allocated (`Limits::live_storage_bytes`, 32 MiB by default): the setup header's
  codebook, floor, residue and mapping tables, the per-channel spectrum, overlap and
  floor buffers, the window slopes, the transform tables and the output frame.
  Setup stores the floor configurations by type. Each channel reserves one reusable
  buffer large enough for either floor type. A refused output charge returns
  `DecodeError::Budget` without advancing overlap history. 93 channels of 8192-sample
  blocks need about 7 MiB of buffers. The decoder reuses its packet scratch.
- Setup work is bounded by the header's size and the storage charged before it: an
  ordered codebook, which declares up to 2^24 entries in a few bits, charges its
  codeword tables before it assigns a codeword, so an oversized one is refused
  (`Budget`) or rejected as an overspecified tree (`Invalid`) without per-entry work.

## Conformance

Vorbis I (Xiph.Org, 2020-07-04 revision with the 2015 errata). The decoder is compared
with FFmpeg's in [harness/codecs](../../harness/codecs/STATUS.md); results are in
[docs/status.md](../../docs/status.md).
