# triergon-raw-video

Probes and reads raw AVC and HEVC Annex B over the source protocol of
`triergon_core::source`, delivering access units with their active parameter sets
and an optional submission clock.

| Area | Entry points |
|---|---|
| Probe | `RawVideoProbe` for Annex B. `SignatureProbe` can also recognise container signatures under a caller-supplied policy |
| Source | `RawVideoSource`, `ProbeReplay` |
| Configuration | `RawVideoConfigTracker`, `RawVideoConfiguration`, `RawVideoTiming` |
| Feed | `RawVideoFeed`, `RawVideoFeedPacket`, `RawFeedClock` |
| HEVC startup | `hevc_startup`: the parameter-set chain a feed starts from |

## Usage

Use `RawVideoProbe` when the codec is unknown. With a known codec, construct
`RawVideoSource` directly from a `RawAnnexBReader`. A source that returns
`Pending` can be resumed on the same reader when input becomes available.

```rust
use std::sync::atomic::AtomicBool;
use triergon_core::source::ByteSource;
use triergon_core::{Budget, Bytes, Result, SourceCapabilities, SourceId, Step, WorkBudget};
use triergon_raw_video::{RawVideoProbe, RawVideoProbeStep};

fn read_annex_b(
    pool: &Budget, bytes: Bytes, mut submit: impl FnMut(&[u8]),
) -> Result<()> {
    let id = SourceId(1);
    let caps = SourceCapabilities { length: Some(bytes.len() as u64), random_access: false };
    let source = ByteSource::new(id, bytes, 4096)?;
    let mut probe = RawVideoProbe::new(pool, id, caps, source, Default::default(), Default::default())?;
    let cancel = AtomicBool::new(false);
    loop {
        if let RawVideoProbeStep::Detected(_) =
            probe.advance(&mut WorkBudget::new(16_384), &cancel)?
        {
            break;
        }
    }
    let mut reader = probe.finish()?;
    loop {
        match reader.poll(&mut WorkBudget::new(16_384), &cancel)? {
            Step::Ready(unit) => unit.segments().for_each(&mut submit),
            Step::End(_) => return Ok(()),
            Step::NeedInput(_) | Step::Yield => continue,
        }
    }
}
```

## Behaviour and limits

`RawVideoProbe` selects AVC or HEVC at the first slice after its parameter
sets, charging one work unit per scanned byte. A probe that exceeds its
configured NAL count returns `Error::Policy`. `SignatureProbe` can look
for container signatures before it scans for Annex B. It replays every
byte it read to the selected source. After failure or a successful handoff
the probe returns `Error::Closed`. `detect_container_signature` applies
the same policy to an available prefix or a complete source without driving
an input cursor.
Each packet carries the active configuration with its revision, once known.
A caller-supplied cadence assigns submission times to coded pictures. A packet
without an assigned time returns `None` from `submission_timestamp_ns`.
Borrow the NAL slices in order with `triergon_framing::nal::RawAccessUnit::segments`.

The active configuration exposes its VPS, SPS and PPS as NAL bodies.
`RawVideoConfiguration::timing` reports the active SPS's AVC or HEVC VUI
timing when present. It reads HEVC timing on demand and can fail if that
part of the SPS is malformed.
`hevc_startup::startup_nal` classifies base-layer slices, AUD, filler data and
SEI. It reports `Error::Truncated` for an incomplete slice, including a NAL
shorter than its header, and `Error::Unsupported` for every other NAL,
parameter sets and end of sequence or bitstream included.

## Conformance

- AVC/HEVC Annex B and parameter sets: ITU-T H.264 §7.3 and Annex B, ITU-T H.265.

The [probe](../../harness/features/playback-probe/contract.json),
[source](../../harness/features/playback-source-view/contract.json),
[configuration](../../harness/features/raw-video-configuration/contract.json) and
[Annex B](../../harness/features/raw-annex-b/contract.json) contracts cover the
format selection, access units, parameter sets and clocks.
