# triergon-bridge

Frames packets for decoders, discovers Matroska startup configuration and
demux clocks, and binds [`triergon-playback`](../playback/README.md) outputs to
subtitle receivers.

| Area | Entry points |
|---|---|
| Access units | `triergon_framing::compat::nal::access::AccessUnits` from a container track's `TrackInfo` and its packets' `PacketInfo`: AVC and HEVC as Annex B, AAC with an AudioSpecificConfig as ADTS, other codecs and tracks without a record as they are; `matroska::access_units` for a Matroska track entry, `with_record` for a record that comes from elsewhere |
| MP4 packets | `aac::AacBridge` (MP4 AAC as ADTS, bound to one plan's track and configuration revision), `av1::Av1Bridge` (MP4 `av01` and `dav1`, Matroska `V_AV1`, as low-overhead temporal units) |
| Matroska feeds | `matroska::MatroskaFeedSetup` (AVC and HEVC Annex B, AAC ADTS, AC-3 and E-AC-3), `matroska::MatroskaVideoSeekGate` |
| Matroska startup as FFmpeg reports it | `compat::matroska::{MatroskaDiscovery, MatroskaCompactDiscovery}`: the packets FFmpeg's probe reads before it reports the streams |
| Matroska clocks as FFmpeg reports them | `MatroskaTrackFeed::{demux_avc_clock, demux_hevc_clock, demux_audio_clock_probe}` return the `compat::matroska` clocks. Audio prefix probes are `MatroskaClockProbe`s. |
| HEVC startup | `matroska::hevc_startup`: the one active VPS, SPS and PPS chain of a configuration record (`startup_chain`) and the class of each sample NAL (`startup_nal`: a slice, or AUD, filler data and SEI; `Unsupported` for any other NAL, `Truncated` for an incomplete slice) |
| Subtitles | `subtitles::text::TextBridge`, `subtitles::caption::CaptionBridge`, `subtitles::bitmap::{PgsBridge, DvdReceiver}`, `subtitles::matroska::{MatroskaBitmapTrack, MatroskaBitmapClockProbe}`, `subtitles::mp4_dvd::{Mp4DvdSetup, Mp4DvdTrack}`, `subtitles::ts::{dvb::DvbTsBridge, pgs::PgsTsTrack, teletext::TeletextTsBridge}` |

## Access units

Feed `Output::packet` from Matroska or MP4 into `AccessUnits`. The access-unit
readers in `triergon-hls`, `triergon-raw-video` and `triergon-mpegts` already
frame Annex B and ADTS. For a decoder that takes contiguous input, join a sliced
unit through `contiguous_feed` or `segments`. Demux PES (`Event::Demux`) and PES
carried in `Event::Ts` have no packet view. Use `matroska::access_units` for raw AAC
in a Matroska track. It requires CodecPrivate or usable Audio parameters
from a superseded AAC-LC track entry.

An AVC High-profile configuration that ends before its profile fields is
truncated. A fragmented MP4 sample that extends beyond the source fails
sample-plan validation before the bridge publishes access units.

See the [framing guide](../framing/README.md) for the container-neutral
access-unit setup and packet loop.

**AV1.** `Av1BridgeSetup` reads the selected Matroska record or MP4 sample
entry within work budgets. Matroska packets with empty CodecPrivate carry
their own AV1 configuration. Each bridge accepts packets from the track
and configuration that created it.

**ADTS program configuration.** An ADTS header has no room for an
AudioSpecificConfig. For channel configuration 0, `AccessUnits` and `AacBridge`
open the raw data block of the first frame they publish with the configuration's
program config element, as ISO/IEC 14496-3 1.A.4.3 asks, unless the packet's
block already opens with one. A job dropped before it publishes leaves the element
to the next; a framing made afresh, after a seek for example, sends it again.
`AacPacketJob::step` delivers the framed ADTS packet. Consume the job with
`into_source` to take back its original MP4 packet. `MatroskaFeedSetup`
requires an indexed AAC-LC channel configuration. Use `matroska::access_units`
to frame a Matroska track whose channel configuration is 0.

**Superseded Matroska AAC IDs.** Discovery, `MatroskaFeedSetup` and
`matroska::access_units` accept `A_AAC/MPEG2/LC` and `A_AAC/MPEG4/LC`, which
the codec mappings supersede by `A_AAC` (sections 3.4.2 to 3.4.10). They carry
no initialization record (a zero-length CodecPrivate is none), so the ADTS
parameters come from the Audio element's indexed sampling frequency and a count
of one to six channels; a present Audio element can use the EBML defaults for
its children, and larger layouts need an `A_AAC` record. The feed keeps the
source packet bytes, and its demux clock leaves a missing duration unknown.
Discovery replays packets in source order with the original signed Block time and
exact nanosecond CodecDelay.

**Compact Matroska replay.** Inspect the replay prefix before delivering its
events in order. `MatroskaReplayPrefix::feed_packet` checks track selection and
configuration for buffered AAC or AVC.

**Matroska HEVC discovery.** Startup requires one distinct parameter set of
each type. It accepts byte-identical repeats in CodecPrivate and before the
first slice of an access unit. Configuration array types must match parameter
set NAL headers. Repeated VPS timing requires positive tick units and time
scale when those fields are present. The single-layer VPS is checked through
its trailing bits, the SPS through its timing fields, and the base PPS through
its extension flags. The demux packet clock also accepts matching in-band
sets before a picture's first slice.

**Matroska clocks.** Discovery accepts up to 64 tracks and the video clock
inspects up to 128 NAL units per picture. Exceeding either count returns
`Error::Policy`. The Dolby clock probe retains at most 4,096 timing rows and
inspects up to 32 syncframes to infer a missing duration. Demux clock errors
identify a wrong packet codec, a mismatched feed, or a video sample that cannot
extend the decode clock.
An audio clock probe retains the feed's selected track and audio configuration.
An AC-3 Block without its opening syncword fails the Dolby clock probe.
The Dolby packet feed reports `Error::Policy` when a packet exceeds its
configured syncframe count.

## Subtitles

Keep one `TextBridge` for the selected track and generation. When the bridge
requests a packet, hand over the corresponding playback output and step until
it requests the next one. Call `finish` after the last packet, then step until
`TextStep::Finished`.

```rust
use std::sync::atomic::AtomicBool;
use triergon_bridge::subtitles::text::{TextBridge, TextSource, TextStep};
use triergon_core::{Result, WorkBudget};
use triergon_playback::Output;

fn submit_text(bridge: &mut TextBridge, packet: Output) -> Result<()> {
    let source = TextSource::from_output(packet).map_err(|rejected| rejected.error)?;
    bridge.provide(source).map_err(|rejected| rejected.error)?;
    let cancel = AtomicBool::new(false);
    loop {
        match bridge.step(&mut WorkBudget::new(16_384), &cancel)? {
            TextStep::Output(output) => {
                // Pass the cue to the subtitle renderer.
                let _ = output.cue;
            }
            TextStep::Refused(refused) => return Err(refused.error),
            TextStep::NeedPacket | TextStep::Finished => return Ok(()),
            TextStep::Yield => continue,
        }
    }
}
```

The text, caption and bitmap receivers report their progress through
`subtitles::ReceiverStep`. `Output` carries the cue or decoded packet.
`NeedPacket` asks for the next input, including a caption access unit.

**Refusals.** A subtitle packet that cannot be read costs only its own output:
`TextStep::Refused` returns a text packet or document whose bytes break its
format or exceed a limit, with the reason; a PES the player discards (an
unbounded one, for example) reaches a TS bridge as the fault the player reports
in its place (`Discarded`); and a packet the DVB decoder refuses as malformed is
`Refused`. Each bridge then takes the next. A feature `TextBridge` does not read
(`Error::Unsupported`) ends the track.

The text bridge maps container packets to the subtitle receiver. Each cue
carries the original packet or document.

**Text.** `TextBridge` reports every tx3g sample, an empty one included, as a
cue. A size-0 tx3g modifier box extends to the end of its sample.
A tx3g string must fit inside the sample, and a modifier box must fit inside the
sample too. Invalid text encoding refuses the cue. Matroska WebVTT BlockAdditions
include an identifier line even when the identifier is empty.
Matroska `S_TEXT/UTF8` and `S_TEXT/WEBVTT` Blocks are read as strict UTF-8.
The text bridge shares the packet's payload allocation when it can and keeps
the codec name and initialization for the active track configuration.
`S_TEXT/ASS` and `S_TEXT/SSA` Blocks keep every byte and have no character view
(`Format::OpaqueAss`): the codec mappings have muxers write them in UTF-8
(section 5.3), and an ASS renderer such as `triergon-ass` reads the event line
and decodes its text itself. Teletext pages and closed captions become opaque
ASS `TextSource`s, which `TextBridge` reports as it reports a Matroska ASS
track's cues; an empty teletext page is a clear.

**Transport streams.** The TS bridges bind to one PID of one active PMT and
take its strict private-stream PES; a new generation, PMT epoch or clock epoch
needs a new bridge. Their times are the PES times on the player's timeline;
teletext times are bounded by the program clock as FFmpeg's demuxer bounds
them, read from the transport packets offered to `TeletextTsBridge::observe`.
`DvbTsBridge::new` binds a PID whose PMT entry names one subtitling service,
whatever other descriptors it carries; `new_for_service` selects one of
several. Either keeps the service's composition and ancillary pages.
`PgsTsTrack` hands each PES to `PgsBridge`. A teletext decode needs the
decoder's whole packet work in one budget. When a timestamp exceeds the
teletext clock's range, `provide` returns `Error::Overflow` and the caller retains
the output.

Observe every transport output before offering its PES to the teletext bridge.
When the bridge has requested input, use this loop to submit one output and
deliver any resulting page, clear or refusal.

```rust
use std::sync::atomic::AtomicBool;
use triergon_bridge::subtitles::ts::teletext::{TeletextStep, TeletextTsBridge};
use triergon_core::{Result, WorkBudget};
use triergon_playback::Output;

fn submit_teletext(
    bridge: &mut TeletextTsBridge,
    output: Output,
    packet_work: u64,
    mut receive: impl FnMut(TeletextStep),
) -> Result<Option<Output>> {
    bridge.observe(&output)?;
    let mut mailbox = Some(output);
    if bridge.provide(&mut mailbox)? {
        let cancel = AtomicBool::new(false);
        loop {
            match bridge.step(&mut WorkBudget::new(packet_work), &cancel)? {
                TeletextStep::NeedPacket | TeletextStep::Finished => break,
                TeletextStep::Yield => continue,
                step => receive(step),
            }
        }
    }
    Ok(mailbox)
}
```

**Bitmaps.** Supply `BitmapQueueLimits` to the PGS and DVD queue projections
and to DVB decoding. The defaults expose up to eight rectangles in decoder
order with a canvas from 160 to 8,192 pixels per side. A missing
presentation and decode clock gives a packet-clock time of zero.
`PgsOutput::packet_clock_action` and `DvdOutput::packet_clock_picture` return
an optional action or picture directly. `Mp4DvdSetup` reads the
colour table of an `mp4s` entry, and its `Mp4DvdTrack` hands each sample to
`DvdReceiver`; a subpicture without a stop ends with its packet's duration. A
Matroska VobSub track's `vobsub_settings` reads its palette and canvas, or gives
the receiver's defaults for a track without CodecPrivate; the DVD queue places
pictures on that canvas.

A container reader can supply a `triergon_core::container::PacketScope`, the
track configuration and its format's own packet to the bitmap adapters.
Use `MatroskaBitmapTrack::from_configuration` with `packet_from_source` or
`dvb_packet_from_source`, and `Mp4DvdSetup::from_description` with
`Mp4DvdTrack::packet_from_source`. A playback output exposes the scope
through `packet_scope`.

For normal delivery, use `MatroskaBitmapTrack::packet_from_source`. Use
`MatroskaBitmapClockProbe` for a retained discovery prefix when the caller
needs the demux-clock projection of those original packets. The constructor
returns `Error::Policy` when the prefix exceeds the configured output count.

```rust
use std::sync::atomic::AtomicBool;
use triergon_bridge::subtitles::bitmap::{PgsBridge, PgsOutput, PgsStep};
use triergon_bridge::subtitles::matroska::{MatroskaBitmapSource, MatroskaBitmapTrack};
use triergon_core::{Result, WorkBudget};
use triergon_core::container::{Delivery, PacketScope};
use triergon_matroska::TypedPacket;

fn submit_pgs(
    track: &MatroskaBitmapTrack,
    bridge: &mut PgsBridge<MatroskaBitmapSource>,
    source: PacketScope<'_>,
    packet: &TypedPacket,
    delivery: Delivery,
    sequence: u64,
    mut receive: impl FnMut(PgsOutput<MatroskaBitmapSource>),
) -> Result<()> {
    let Some(packet) = track.packet_from_source(source, packet, delivery, sequence)? else {
        return Ok(());
    };
    bridge.provide(packet).map_err(|rejected| rejected.error)?;
    let cancel = AtomicBool::new(false);
    loop {
        match bridge.step(&mut WorkBudget::new(16_384), &cancel)? {
            PgsStep::Output(picture) => receive(picture),
            PgsStep::NeedPacket | PgsStep::Finished => return Ok(()),
            PgsStep::Yield => continue,
        }
    }
}
```

**Captions.** `CaptionBridge` takes owned `CaptionUnit` packets as H.264
or HEVC access units or MPEG-2 PES
payloads in decode order and decodes the caption frames FFmpeg's extraction
settles, in its order. It is made with the track's `avcC` or `hvcC` record when
its samples are length-prefixed, again after a seek: samples often carry no
parameter sets, and pictures without them lose their captions. It charges one
unit per packet byte and, per frame, the receiver's packet work for its size,
each paid over as many polls as needed.
If the extractor cannot allocate storage, polling can retry the accepted
packet without reading a new one.

**Generations.** Feeds, bridges, clocks and subtitle receivers are bound to one
playback generation and configuration; rebuild them after a seek, track switch
or configuration change.

## Features

`reference-trace` enables comparison-only observations of bridge outputs.

## Conformance

- Matroska: [codec mappings](https://www.ietf.org/archive/id/draft-ietf-cellar-codec-21.html).
- AAC in ADTS: ISO/IEC 14496-3 1.A.
- AV1 per the [AV1-ISOBMFF sample format](https://aomediacodec.github.io/av1-isobmff/v1.3.0.html#av1-sample-format).
- DVB subtitles per
  [ETSI EN 300 468 §6.2.41](https://www.etsi.org/deliver/etsi_en/300400_300499/300468/01.18.01_60/en_300468v011801p.pdf),
  teletext per ETSI EN 300 472.
- Closed captions: ATSC A/53 Part 4 `cc_data()` in ITU-T T.35 SEI messages.

The `bridge-*` feature contracts under `harness/features/` compare each bridge
with FFmpeg or an independent oracle; [status](../../docs/status.md) has the
results and the comparison registry. The integration tests (`tests/it`) read
the bitmap packets of `tests/fixtures` and the media of
`crates/playback/tests/fixtures`. Fixture provenance:
[AV1](../playback/tests/fixtures/av1/README.md),
[Matroska feeds](../playback/tests/fixtures/mkv-feed/README.md),
[Dolby clocks](../playback/tests/fixtures/dolby-clock/README.md),
[subtitle probes](../playback/tests/fixtures/matroska-subtitle-probe/README.md),
[subtitle bridges](../playback/tests/fixtures/subtitles/README.md).
