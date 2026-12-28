# codec-worker

Decoder measurement workers for the harness (`publish = false`, not part of the library).
The H.264, HEVC, AC-3, E-AC-3, AAC and DTS operations make the codec crate's decoder and
drive it boxed through the [triergon-codec](../codec/README.md) traits; the file
operations and the AAC access-unit operations decode through
[triergon-session](../session/README.md). They letterbox video with [`triergon_pixel::letterbox`](../pixel/README.md) and
downmix audio with `triergon_session::mix::Downmix`, performing the same operations as the
FFmpeg reference decode worker in `harness/`. `codec-worker` serves every operation below;
`codec-aac-worker` serves the AAC decode operations alone (`audio-aac`,
`audio-aac-access-units` and `audio-aac-access-units-compat`), and with the `hevc-simd`
feature `codec-hevc-worker` the HEVC ones. The [views worker package](../views-worker/README.md) builds
the comparison binaries.

## Command line

```text
codec-worker KIND-CODEC-bench  FILE ITERATIONS
codec-worker KIND-CODEC-memory FILE
codec-worker KIND-CODEC-raw    FILE OUT
codec-worker KIND-CODEC-fold   FILE
codec-worker packets FORMAT FILE
codec-worker packets mov FILE [TRACK_ID@MICROSECONDS]
codec-worker seek ogg FILE TRACK SECONDS exact|preroll
```

`KIND-CODEC` is one of `video-h264`, `video-hevc`, `audio-ac3`, `audio-eac3`,
`audio-aac`, `audio-aac-access-units`, `audio-aac-access-units-compat`, `audio-dts`,
`audio-flac`, `audio-mp3`, `audio-vorbis` or `audio-opus`. The nightly-only `hevc-simd`
and `aac-simd` features enable the HEVC and AAC decoders' SIMD kernels; HEVC output is
identical. Decode errors are printed to stderr and decoding continues.
After the output path, `audio-aac-raw` accepts `--policy reference` for the
reference channel layout and priming, or `--extensions reference` for reference
SBR and PS recovery.

The `audio-aac-access-units` inputs, made by `cargo xtask codecs aac-access-units --out
DIR`, start with four little-endian 32-bit words (sample rate, channel count, packet
count, configuration length), then the AudioSpecificConfig, then each packet with a
little-endian 32-bit length and 64 zero padding bytes; at most 64 MiB, and every packet
must give 1024 samples per plane. `audio-aac-access-units` uses the specification channel
mapping, `-compat` the conventional surround mapping.

## Outputs

The output is 1920×1080 RGBA (the default canvas) per picture, interleaved stereo s16le per mixed audio frame,
or all native PCM planes per configured AAC frame. `packets` counts pictures or audio
frames.

| Mode | stdout |
|---|---|
| `bench` | `{"schema":1, "iterations", "elapsed_ns", "packets", "bytes", "digest"}`; reading the file is outside the timed interval |
| `memory` | `TRIERGON_BEGIN_V1` and `TRIERGON_END_V1` around one run, then `{"packets", "bytes"}`; the digest goes to stderr |
| `raw` | writes the converted output to `OUT`, then `{"packets", "bytes", "digest"}` |
| `fold` | `{"packets", "bytes", "digest"}` of one untimed run |

`digest` is `triergon_harness_protocol::interleaved::InterleavedDigest` over the exact
converted output: a fingerprint of equal output, not a cryptographic hash.

## Reader packets

- `packets FORMAT FILE` prints one JSON line per packet a container reader emits (`ogg`
  through `triergon_ogg::BlockingReader`; `flac`, `mp3`, `aac`, `ac3` and `eac3` through
  the `triergon_elementary` reader): track index, `time_base`, `pts`, `dts`, `duration`,
  `trim_start`, `trim_end`, `size`, source `position` and `complete`. Ogg packets also
  carry `compat` (`triergon_ogg::compat::clock`) and the `granule` when a packet ends its
  page. `resync` and `lost` events are lines of their own. The last line lists the tracks
  and how reading ended (`eof`, or `error`
  with the reader's message).
- `seek ogg FILE TRACK SECONDS POLICY` seeks track TRACK to SECONDS (`exact`:
  `SeekPolicy::PreviousRandomAccess`; `preroll`: `SeekPolicy::PlaybackPreroll`), prints the
  receipt as a `{"event":"seek",...}` line and then every packet to the end as `packets`
  does.
- `packets mov FILE [TRACK_ID@MICROSECONDS]` reads through `triergon_isobmff::Reader`:
  each line holds the track index and `track_id`, `time_base`, `pts`, `dts`, `duration`,
  `size`, `position`, `sync` (1, 0, or `null` for unknown), the payload's MD5 as `hash`,
  `ordinal` and the sample entry index `description`. After a seek to the preceding sync
  sample, its receipt precedes the packets. The last line lists the tracks with their
  edit lists and movie timescale. Each edit row is `[segment_duration, media_time,
  rate_integer, rate_fraction]`.
