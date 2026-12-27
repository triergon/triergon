# triergon-codec-opus

Opus decoder written from RFC 6716 with the RFC 8251 updates (its reference code is
normative where the text defers to it), with the channel mapping of RFC 7845. It decodes
one Opus packet per access unit to planar `f32` at 48 kHz in the workspace's native channel order (the
[triergon-codec](../codec/README.md) `AudioDecoder` contract): SILK-only, hybrid and
CELT-only frames of 2.5 to 60 ms, packets up to 120 ms, and multistream packets of up to
255 streams into up to 93 output channels. It depends on
[triergon-codec](../codec/README.md) (`AudioFrame`, layouts, budgets, the shared inverse
MDCT) and [triergon-framing](../framing/README.md) (`OpusHead`).

## Usage

```rust
use triergon_codec::{AudioDecoder, AudioFrame};
use triergon_codec_opus::{DecodeError, Decoder};

fn decode(opus_head: &[u8], packets: &[&[u8]]) -> Result<(), DecodeError> {
    // The identification header: Ogg's first packet, Matroska's CodecPrivate.
    let mut decoder = Decoder::new(opus_head)?;
    let mut frame = AudioFrame::default();
    for packet in packets {
        if decoder.decode(packet, &mut frame).is_ok() {
            // frame.samples_per_channel samples at 48 kHz in frame.planes.
        }
    }
    // The last samples the SILK resampler held back.
    decoder.flush(&mut frame)?;
    Ok(())
}
```

`Decoder::with_limits(opus_head, Limits { live_storage_bytes })` sizes the decoder's own
pool; `Decoder::new_in(opus_head, &budget)` charges a caller's `Budget` instead.
`examples/decode_opus` decodes the first Opus track of a file read through the `triergon`
facade (Matroska/WebM, Ogg), or an RFC 6716 `.bit` test vector (whose recorded final
range it checks per packet), to interleaved f32le: the decoder's whole output, without
the pre-skip or other container trims. It rejects a truncated packet header or payload
before decoding the vector.

The `AudioDecoder` report marks packets that contain a frame without coded data.

## Supported

- Packets (RFC 6716 section 3): frame packing codes 0 to 3, constant and variable
  bitrate, padding, and the self-delimiting framing of all but the last stream of a
  multistream packet. Packets breaking rules R1 to R7 or declaring padding beyond
  the supplied bytes are refused.
- CELT (section 4.3): coarse, fine and final energy; bit allocation with dynamic boosts,
  trim, band skipping, intensity and dual stereo; PVQ with spreading, splitting and
  time-frequency changes; transient short blocks; folding, including the hybrid folding
  of RFC 8251 section 9; anti-collapse; the post-filter with its cross-fades;
  de-emphasis; 2.5 to 20 ms frames, bandwidths narrowband to fullband, the hybrid start
  band, mono and stereo frames into mono or stereo streams, and the intensity-stereo
  phase inversion.
- SILK (section 4.2) in `src/silk`, resampled to 48 kHz.
- Mode switching (section 4.5): redundant CELT frames in both directions with their
  cross-fades, layer resets on mode changes, and bandwidth and channel-count changes
  between packets.
- Channel mapping families 0 and 1 (Vorbis order, reported in FFmpeg's native layouts:
  mono, stereo, 3.0, quad, 5.0, 5.1, 6.1, 7.1) and 255 (coded order without speaker
  positions, `ChannelLayout::mask() == 0`), coupled and uncoupled streams, stream
  channels used by several outputs, and silent outputs (mapping index 255). Other
  families are `Unsupported`. The decoder reports `Policy` for more than 93 output
  channels, the capacity of `ChannelLayout` (RFC 7845 allows 255).

## Behaviour and limits

- `decode` replaces `out`; a refusal leaves `samples_per_channel == 0`.
  `flush` also clears the supplied output on refusal.
- `missing_frame` reports whether the last successful packet included an empty
  coded frame. A refusal or `reset` clears the report.

- The header's output gain is applied after de-emphasis, once per packet. Its pre-skip
  is not: the decoder reports it as its start delay (`AudioDecoder::delay`), which a
  consumer discards together with the container's trims (Ogg's granule positions,
  Matroska's CodecDelay and DiscardPadding), as FFmpeg does unless asked not to;
  `triergon-session`'s `TrackDecoder` does both.
- The SILK resampler holds back 24 samples of the first narrowband frame and
  releases them when SILK stops or changes rate, or at `Decoder::flush`. A first
  20 ms narrowband frame produces 936 samples. A subsequent rate change releases
  the held samples and produces 984. A fade into a redundant frame that reaches
  those samples finishes when they are released.
- The default anti-collapse path draws noise for both channels of each band
  before moving to the next band. Reference mode draws noise across the bands
  of the first channel before moving to the second. Which order the RFC's normative
  decoder uses is unresolved: comparing both with the recorded outputs of the RFC 8251
  test vectors settles it.
- The default SILK policy delays mono by one internal-rate sample and carries the delayed
  side sample into a mid-only frame (RFC 6716 section 4.2.8). For reference PCM,
  `Decoder::with_policy(compat::ffmpeg::Policy::Reference)` delays mono by two
  samples and clears the carried side sample.
- The default SILK policy limits coefficients to the Q12 range before testing
  filter stability, truncates bandwidth-expansion products and resets prediction
  and stereo history on a rate change. Reference mode converts coefficients with
  wrapping arithmetic, rounds the expansion products and carries history across
  rate changes.
- With the default policy, wideband SILK after a hybrid frame includes the CELT
  overlap over the first 2.5 ms (RFC 6716 section 4.5). Reference mode omits this
  overlap.
- A frame with no coded SILK data feeds silence through the resampler by default.
  Reference mode runs the range decoder with zero input bytes. An empty CELT frame
  uses the silence path. One-byte coded frames are decoded normally.
- No packet loss concealment or forward error correction: every access unit is a packet.
- A multistream packet must give every stream the same coded duration. When SILK
  resampling delays one stream, the decoder holds back the same number of samples
  from the others. `flush` emits the remaining aligned samples. Reference mode
  refuses packets whose streams would produce unequal sample counts as `Unsupported`.
- Before decoding any stream, `decode` checks every stream's framing, its hybrid
  redundancy sizes and duration, and the output frame's storage charge. A refusal
  preserves signal history so the next packet decodes as if it had not been sent.
- Memory charged to the decoder's budget: at construction the state of each stream
  (about 31 KiB: CELT history and energies, SILK state) with room to stage one packet
  and align its output (about 20 KiB), shared frame buffers and transform tables, and the
  output frame before a packet that needs it larger. `Limits::live_storage_bytes` is 64
  MiB by default, which holds the largest header with a wide margin: 255 streams (13
  MiB) and 93 channels of 120 ms (2 MiB). A refused charge is `DecodeError::Budget`; in
  `decode` it refuses only that packet. Nothing is allocated per packet.

Constant tables are taken from RFC 6716; see [THIRD-PARTY.md](THIRD-PARTY.md).

## Conformance

RFC 6716 with the RFC 8251 updates, and RFC 7845 for the identification header and the
channel mappings. The decoder is compared with FFmpeg's in
[harness/codecs](../../harness/codecs/STATUS.md), and the
[final range comparison](../../harness/features/opus-final-range/contract.json) checks
`Decoder::final_range` of every packet of the RFC 8251 test vectors against the encoder's
recorded final range, as RFC 6716 section 6.1 requires. Results are in
[docs/status.md](../../docs/status.md).
