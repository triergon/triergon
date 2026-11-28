# triergon-capture

A capture session: RGBA frames in, MPEG-1 video in an MPEG-TS stream out, one call per
frame. It is a composition-layer crate that wires the BT.601 converter of
[triergon-pixel](../pixel/README.md), the encoder of
[triergon-codec-mpeg1](../codec-mpeg1/README.md) and the single-program writer
[`triergon_mpegts::mux`](../mpegts/README.md#writing-ts) together with continuous
timing. Framebuffer readback, sockets and session rebuild policy belong to the
caller.

## Usage

```rust
use triergon_capture::{FrameRate, Orientation, Session, SessionConfig};

let mut session = Session::open(&SessionConfig::new(320, 180, 500_000, FrameRate::Fps30))?;
let rgba = vec![0u8; 320 * 180 * 4];           // one frame from the caller
let mut out = Vec::new();                       // any `Sink`
let report = session.encode(&rgba, Orientation::BottomUp, &mut out)?;
// `out` holds this frame's complete TS bytes; report.picture (EncodedPicture), report.ts_bytes
assert!(report.picture.key && out.len() == report.ts_bytes && out.len() % 188 == 0);
# Ok::<(), triergon_capture::CaptureError>(())
```

`SessionConfig` holds `width`, `height`, `bit_rate`, `max_rate`, `vbv_bits`, `gop` and
`mux` (a `MuxConfig`), plus the MPEG-1 `frame_rate`.
`SessionConfig::new(width, height, b, frame_rate)` sets
`max_rate = b·7/5`, `vbv_bits = b/7`, `gop = 30` and the default multiplex. `Session::geometry()`
gives the visible and coded sizes. The optional `reference-trace` feature exposes the
last converted input, reconstructed picture and accumulated VBV underflow bits through
`converted()`, `reconstruction()` and `vbv_underflow_bits()`.

`Session::open` selects the chroma conversion by width, as the reference does on 32-bit
ARMv7; `Session::open_filtered` uses the centre-sited chroma filter at every width, as it
does on Linux AArch64.

## Supported

| Stage | Behaviour |
|---|---|
| Conversion | `triergon_pixel::Converter`: BT.601, limited range, top-down or bottom-up input |
| Encoding | `triergon_codec_mpeg1::Encoder`: I and P pictures, sequence header before every I picture, any MPEG-1 picture rate |
| Multiplex | `triergon_mpegts::mux::Muxer`: PAT, PMT, DVB SDT, one PES per picture |
| Timing | DTS is the frame index times the exact period, and PTS is one period ahead. Both round down to 90 kHz ticks. PCR is DTS·300. |
| Start | The first output is SDT, PAT, PMT and a sequence-header I picture |

## Behaviour and limits

- Every `encode` call hands that frame's complete TS bytes to the `Sink` before it
  returns. Re-encoding the same picture (a keepalive) still advances PTS, DTS, PCR
  and continuity counters.
- Errors are explicit and nothing is retried:

  | `CaptureError` | Cause |
  |---|---|
  | `Pixel` | geometry not even, zero or above 4094; RGBA shorter than `width × height × 4` |
  | `Encoder` | rate or intra period outside the encodable range, or a refused storage charge |
  | `Mux` | a `MuxConfig` field the writer cannot represent (names, PIDs, program number, stream type) |
  | `Sink` | the sink refused or partially wrote the frame (`Sink::send` returned `Err(SinkError)`) |
  | `Closed` | an earlier `Sink` failure poisoned the session; open a new one |

- The session's buffers and the encoder's budgeted storage are reused across frames.

## Conformance

The reference is FFmpeg 9.0.2 (`swscale` with `SWS_BILINEAR`, `mpeg1video` with an I/P
GOP of 30, `mpegts`). The comparison rules are in
[harness/capture](../../harness/capture/README.md) and the results in
[docs/status.md](../../docs/status.md). [capture-worker](../capture-worker/README.md) runs
a session from the harness command line.

| Difference | FFmpeg 9.0.2 | This crate | Reason |
|---|---|---|---|
| Latency | frame k's bytes are written at call k+1; the last frame is never written | frame k at call k | lower latency, same timestamps |

The multiplex differences (PMT stream type, SDT provider) are listed under
[Writing TS](../mpegts/README.md#writing-ts).
