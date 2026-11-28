//! One Opus stream (RFC 6716 section 4.5): SILK-only, hybrid and CELT-only frames, and
//! the redundant CELT frames and cross-fades of mode transitions.

use crate::DecodeError;
use crate::celt::{self, CeltDecoder, Emphasis, FrameLayout, HYBRID_START_BAND};
use crate::compat::ffmpeg::Policy;
use crate::packet::{Bandwidth, Mode, Packet, PacketLayout, Toc};
use crate::range::{Position, RangeDecoder};
use crate::silk::{MAX_PACKET_PULSES, Scratch, SilkConfig, SilkDecoder, SilkLayer};
use triergon_codec::{Budget, BudgetVec, Concealment, Error};

/// Samples per channel of the longest packet (120 ms) plus what the SILK resampler may
/// release with it.
pub(crate) const MAX_PACKET: usize = 5760 + 32;
/// Samples of the longest frame (60 ms).
const MAX_FRAME: usize = 2880;
/// A redundant CELT frame lasts 5 ms and is cross-faded over its second half.
const REDUNDANT: usize = 240;
const FADE: usize = 120;
/// Most samples the SILK resampler holds back.
pub(crate) const MAX_HELD: usize = 32;
/// Most frames with a SILK layer in one packet: 120 ms of 10 ms frames.
const MAX_SILK_FRAMES: usize = 12;

/// Buffers of one packet, shared by all streams of a decoder.
#[derive(Debug)]
pub(crate) struct Workspace {
    pub(crate) celt: celt::Workspace,
    /// The decoded packet of the current stream.
    pub(crate) pcm: [BudgetVec<f32>; 2],
    silk: [BudgetVec<f32>; 2],
    silk_scratch: Scratch,
    redundant: [[f32; REDUNDANT]; 2],
}

impl Workspace {
    /// The buffers and the CELT transforms, charging `budget` for what they allocate.
    pub(crate) fn new(budget: &Budget) -> Result<Workspace, Error> {
        let buffer = |len| BudgetVec::try_filled(budget, 0.0, len);
        Ok(Workspace {
            celt: celt::Workspace::new(budget)?,
            pcm: [buffer(MAX_PACKET)?, buffer(MAX_PACKET)?],
            silk: [buffer(MAX_FRAME)?, buffer(MAX_FRAME)?],
            silk_scratch: Scratch::new(),
            redundant: [[0.0; REDUNDANT]; 2],
        })
    }
}

/// What [`StreamDecoder::check`] reads of a frame with a SILK layer, for
/// [`StreamDecoder::decode`] to continue from: the SILK symbols, the redundant frame
/// and where the CELT layer starts.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StagedFrame {
    silk: SilkLayer,
    redundancy: Option<Redundancy>,
    celt: Position,
}

/// The frames [`StreamDecoder::check`] reads of one packet in every stream of a
/// decoder, until [`StreamDecoder::decode`] synthesizes them. Every stream has room for
/// a packet of 120 ms.
#[derive(Debug)]
pub(crate) struct Staging {
    pub(crate) layouts: BudgetVec<PacketLayout>,
    frames: BudgetVec<StagedFrame>,
    pulses: BudgetVec<i32>,
}

impl Staging {
    pub(crate) fn concealment(&self) -> Concealment {
        if self.layouts.iter().any(PacketLayout::has_empty_frame) {
            Concealment::DATA_MISSING
        } else {
            Concealment::default()
        }
    }

    pub(crate) fn new(streams: usize, budget: &Budget) -> Result<Staging, Error> {
        let room = |per_stream: usize| streams.checked_mul(per_stream).ok_or(Error::Overflow);
        Ok(Staging {
            layouts: BudgetVec::try_filled(budget, PacketLayout::default(), streams)?,
            frames: BudgetVec::try_filled(budget, StagedFrame::default(), room(MAX_SILK_FRAMES)?)?,
            pulses: BudgetVec::try_filled(budget, 0, room(MAX_PACKET_PULSES)?)?,
        })
    }

    /// The validated packets of an access unit, in stream order.
    pub(crate) fn packets<'a>(&'a self, au: &'a [u8]) -> impl Iterator<Item = Packet<'a>> {
        let mut rest = au;
        self.layouts.iter().map(move |layout| {
            let packet = layout.packet(rest);
            rest = &rest[layout.len..];
            packet
        })
    }

    /// The room of stream `stream`.
    pub(crate) fn stream(&self, stream: usize) -> (&[StagedFrame], &[i32]) {
        (
            &self.frames[stream * MAX_SILK_FRAMES..][..MAX_SILK_FRAMES],
            &self.pulses[stream * MAX_PACKET_PULSES..][..MAX_PACKET_PULSES],
        )
    }

    /// As [`Staging::stream`], to fill.
    pub(crate) fn stream_mut(&mut self, stream: usize) -> (&mut [StagedFrame], &mut [i32]) {
        (
            &mut self.frames[stream * MAX_SILK_FRAMES..][..MAX_SILK_FRAMES],
            &mut self.pulses[stream * MAX_PACKET_PULSES..][..MAX_PACKET_PULSES],
        )
    }
}

/// A redundant CELT frame in a SILK or hybrid frame (RFC 6716 section 4.5.1).
#[derive(Clone, Copy, Debug)]
enum Redundancy {
    /// Byte offset of the frame that ends the CELT signal.
    CeltToSilk(usize),
    /// Byte offset of the frame that begins the CELT signal.
    SilkToCelt(usize),
}

/// The previous frame's mode or a redundant CELT frame that starts the next signal.
#[derive(Clone, Copy, Debug)]
enum Previous {
    None,
    Frame(Mode),
    BeginsCelt,
}

/// Decoder state of one elementary Opus stream of one or two channels.
#[derive(Debug)]
pub(crate) struct StreamDecoder {
    channels: usize,
    silk: SilkDecoder,
    celt: CeltDecoder,
    previous: Previous,
    policy: Policy,
    final_range: u32,
    silk_running: Option<RunningSilk>,
}

/// The SILK rate and the resampled audio still owed at that rate.
#[derive(Debug)]
struct RunningSilk {
    rate: u32,
    held: usize,
    fade: PendingFade,
}

/// The part of a SILK-to-CELT fade that applies to held-back samples: fade positions
/// `from..FADE` with the redundant frame's samples there.
#[derive(Clone, Copy, Debug, Default)]
struct PendingFade {
    from: usize,
    redundant: [[f32; MAX_HELD]; 2],
    len: usize,
}

impl StreamDecoder {
    pub(crate) fn new(channels: usize) -> StreamDecoder {
        StreamDecoder {
            channels,
            silk: SilkDecoder::new(),
            celt: CeltDecoder::new(channels),
            previous: Previous::None,
            policy: Policy::default(),
            final_range: 0,
            silk_running: None,
        }
    }

    /// The range coder state after the last frame, XORed with that of its redundant
    /// frame: the check value of the reference test vectors.
    pub(crate) fn final_range(&self) -> u32 {
        self.final_range
    }

    pub(crate) fn set_policy(&mut self, policy: Policy) {
        self.policy = policy;
        self.silk.set_policy(policy);
    }

    pub(crate) fn reset(&mut self) {
        self.silk.reset();
        self.celt.reset();
        self.previous = Previous::None;
        self.final_range = 0;
        self.silk_running = None;
    }

    /// Refuse `packet` if this stream cannot decode it, and otherwise return the samples
    /// per channel [`StreamDecoder::decode`] writes for it. Each frame's SILK layer and
    /// redundancy signalling (whose size a hybrid frame codes and may not fit) are read
    /// into `stage` for `decode`. Reads no state that decoding changes, so a decoder can
    /// check every stream of a packet before it decodes one.
    pub(crate) fn check(
        &self,
        packet: &Packet<'_>,
        (staged, pulses): (&mut [StagedFrame], &mut [i32]),
    ) -> Result<usize, DecodeError> {
        let toc = packet.toc;
        if let Some(silk) = SilkConfig::of(toc) {
            debug_assert!(packet.frames().len() * silk.pulses_len() <= pulses.len());
            let frames = packet.frames().zip(staged);
            for ((data, staged), pulses) in frames.zip(pulses.chunks_exact_mut(silk.pulses_len())) {
                let mut rc = RangeDecoder::new(data);
                let layer = SilkLayer::parse(&mut rc, silk, pulses);
                *staged = StagedFrame {
                    silk: layer,
                    redundancy: parse_redundancy(&mut rc, toc.mode, data)?,
                    celt: rc.position(),
                };
            }
        }
        Ok(self.output_len(packet))
    }

    /// The samples per channel decoding `packet` writes: its duration, plus those the
    /// SILK resampler releases when SILK stops or changes rate, less those it holds back
    /// when SILK starts. All frames of a packet share the mode and rate, so only the
    /// first can stop or start SILK.
    fn output_len(&self, packet: &Packet<'_>) -> usize {
        let silk = SilkConfig::of(packet.toc);
        let duration = packet.frames().len() * packet.toc.duration.samples();
        if silk.map(SilkConfig::rate) == self.silk_running.as_ref().map(|s| s.rate) {
            duration
        } else {
            duration + self.pending() - silk.map_or(0, SilkConfig::start_latency)
        }
    }

    /// The samples [`StreamDecoder::flush`] releases.
    pub(crate) fn pending(&self) -> usize {
        self.silk_running.as_ref().map_or(0, |silk| silk.held)
    }

    /// Whether decoding `packet` writes CELT frames alone, which can leave their
    /// de-emphasis to the caller ([`Emphasis::Defer`]): a CELT-only packet while the SILK
    /// resampler holds nothing back to release.
    pub(crate) fn can_defer_emphasis(&self, packet: &Packet<'_>) -> bool {
        packet.toc.mode == Mode::Celt && self.silk_running.is_none()
    }

    /// The de-emphasis filter memory of each channel ([`CeltDecoder::deemphasis_memory`]).
    pub(crate) fn deemphasis_memory(&mut self) -> &mut [f32] {
        self.celt.deemphasis_memory()
    }

    /// Decode every frame of a `packet` that [`StreamDecoder::check`] accepted, with
    /// what it staged, into `work.pcm[channel][..]` and return the samples per channel
    /// written. `Emphasis::Defer` requires [`StreamDecoder::can_defer_emphasis`].
    pub(crate) fn decode(
        &mut self,
        packet: &Packet<'_>,
        (staged, pulses): (&[StagedFrame], &[i32]),
        work: &mut Workspace,
        emphasis: Emphasis,
    ) -> usize {
        debug_assert!(emphasis == Emphasis::Apply || self.can_defer_emphasis(packet));
        let toc = packet.toc;
        let mut at = 0;
        match SilkConfig::of(toc) {
            Some(silk) => {
                let frames = packet.frames().zip(staged);
                for ((data, staged), pulses) in frames.zip(pulses.chunks_exact(silk.pulses_len())) {
                    let silk = Some((silk, staged, pulses));
                    at += self.decode_frame(toc, data, silk, at, work, Emphasis::Apply);
                }
            }
            None => {
                for data in packet.frames() {
                    at += self.decode_frame(toc, data, None, at, work, emphasis);
                }
            }
        }
        at
    }

    /// Release the samples the SILK resampler still holds into `work.pcm[channel][..]`,
    /// as at the end of the stream; returns the samples per channel written.
    pub(crate) fn flush(&mut self, work: &mut Workspace) -> usize {
        self.flush_silk(work, 0)
    }

    fn flush_silk(&mut self, work: &mut Workspace, at: usize) -> usize {
        let Some(active) = &self.silk_running else {
            return 0;
        };
        let [left, right] = &mut work.pcm;
        let mut out = [&mut left[at..], &mut right[at..]];
        let released = self.silk.flush(&mut out[..self.channels]);
        // Finish a fade into a redundant frame that reached into the held samples.
        let fade = &active.fade;
        for (pcm, redundant) in work.pcm.iter_mut().zip(&fade.redundant).take(self.channels) {
            let pcm = &mut pcm[at..at + released.min(fade.len)];
            for (i, (p, &r)) in pcm.iter_mut().zip(redundant).enumerate() {
                *p = celt::fade(fade.from + i, *p, r);
            }
        }
        self.silk_running = None;
        released
    }

    /// Decode one frame into `work.pcm[..][start..]` and return the samples per channel
    /// written. `emphasis` determines when to de-emphasise the CELT layer. A SILK frame
    /// uses the layer and pulses staged by `check`.
    fn decode_frame(
        &mut self,
        toc: Toc,
        data: &[u8],
        silk: Option<(SilkConfig, &StagedFrame, &[i32])>,
        start: usize,
        work: &mut Workspace,
        emphasis: Emphasis,
    ) -> usize {
        let mode = toc.mode;
        let (mut rc, redundancy) = match silk {
            Some((_, staged, _)) => (RangeDecoder::resume(data, staged.celt), staged.redundancy),
            None => (RangeDecoder::new(data), None),
        };

        // The SILK resampler releases what it holds back when SILK stops or changes rate.
        let silk_rate = silk.map(|(config, ..)| config.rate());
        let mut at = start;
        if self
            .silk_running
            .as_ref()
            .is_some_and(|active| Some(active.rate) != silk_rate)
        {
            at += self.flush_silk(work, at);
        }

        let len = match silk {
            Some((config, staged, pulses)) => {
                if matches!(self.previous, Previous::Frame(Mode::Celt)) {
                    self.silk.reset();
                }
                let len = if data.is_empty() && self.policy == Policy::Specification {
                    let n = config.duration_48k();
                    let [left, right] = &mut work.silk;
                    self.silk.conceal(config, [&mut left[..n], &mut right[..n]])
                } else {
                    self.decode_silk(config, &staged.silk, pulses, work)
                };
                let active = self.silk_running.get_or_insert_with(|| RunningSilk {
                    rate: config.rate(),
                    held: 0,
                    fade: PendingFade::default(),
                });
                active.held += config.duration_48k() - len;
                len
            }
            None => toc.duration.samples(),
        };
        let mut redundant_range = 0;
        if let Some(Redundancy::CeltToSilk(start)) = redundancy {
            // The CELT-to-SILK frame continues the CELT signal before the SILK one starts.
            redundant_range = self.decode_redundant(&data[start..], toc, work);
        }
        self.decode_celt(&mut rc, toc, at, work, emphasis);
        if mode != Mode::Celt {
            for (pcm, silk) in work.pcm.iter_mut().zip(&work.silk).take(self.channels) {
                for (p, &s) in pcm[at..at + len].iter_mut().zip(&silk[..len]) {
                    *p += s;
                }
            }
        }
        match redundancy {
            Some(Redundancy::SilkToCelt(start)) => {
                // The SILK-to-CELT frame starts the CELT signal the next frame continues.
                self.celt.reset();
                redundant_range = self.decode_redundant(&data[start..], toc, work);
                self.fade_out_into_redundant(work, at + len);
            }
            Some(Redundancy::CeltToSilk(_)) => fade_in_from_redundant(work, at, self.channels),
            None => {}
        }

        self.final_range = if data.len() <= 1 {
            0
        } else {
            rc.range() ^ redundant_range
        };
        self.previous = if matches!(redundancy, Some(Redundancy::SilkToCelt(_))) {
            Previous::BeginsCelt
        } else {
            Previous::Frame(mode)
        };
        at + len - start
    }

    /// Decode the SILK layer into `work.silk`, resampled to 48 kHz by the SILK layer, and
    /// return the samples written: the first narrowband frame after a start comes out
    /// short.
    fn decode_silk(
        &mut self,
        silk: SilkConfig,
        layer: &SilkLayer,
        pulses: &[i32],
        work: &mut Workspace,
    ) -> usize {
        let n = silk.duration_48k();
        let [left, right] = &mut work.silk;
        let mut out = [&mut left[..n], &mut right[..n]];
        self.silk.decode(
            silk,
            layer,
            pulses,
            &mut out[..self.channels],
            &mut work.silk_scratch,
        )
    }

    /// Decodes the CELT layer or supplies the overlap on a transition to wideband SILK.
    fn decode_celt(
        &mut self,
        rc: &mut RangeDecoder<'_>,
        toc: Toc,
        at: usize,
        work: &mut Workspace,
        emphasis: Emphasis,
    ) {
        let mode = toc.mode;
        let n = toc.duration.samples();
        let [left, right] = &mut work.pcm;
        let (left, right) = (&mut left[at..at + n], &mut right[at..at + n]);
        let Some(lm) = toc.duration.celt_lm().filter(|_| mode != Mode::Silk) else {
            left.fill(0.0);
            right.fill(0.0);
            if toc.bandwidth == Bandwidth::Wide
                && self.policy == Policy::Specification
                && matches!(self.previous, Previous::Frame(Mode::Hybrid))
            {
                self.finish_hybrid(toc, &mut work.celt, left, right);
            }
            return;
        };
        // A new mode starts the CELT layer afresh unless a redundant frame led into it.
        if matches!(self.previous, Previous::Frame(previous) if previous != mode) {
            self.celt.reset();
        }
        let layout = FrameLayout {
            lm,
            start: if mode == Mode::Hybrid {
                HYBRID_START_BAND
            } else {
                0
            },
            end: toc.bandwidth.celt_end_band(),
            coded_channels: toc.channels(),
        };
        self.celt
            .decode(rc, layout, &mut work.celt, [left, right], emphasis);
    }

    /// Finishes the CELT overlap with 2.5 ms of silence (RFC 6716 section 4.5).
    #[inline(never)] // Keep the transition's range decoder off the frame path.
    fn finish_hybrid(
        &mut self,
        toc: Toc,
        work: &mut celt::Workspace,
        left: &mut [f32],
        right: &mut [f32],
    ) {
        let layout = FrameLayout {
            lm: 0,
            start: 0,
            end: toc.bandwidth.celt_end_band(),
            coded_channels: toc.channels(),
        };
        self.celt.decode(
            &mut RangeDecoder::new(&[]),
            layout,
            work,
            [&mut left[..FADE], &mut right[..FADE]],
            Emphasis::Apply,
        );
    }

    /// Fade the frame ending at `end` into the redundant frame over its last 2.5 ms, of
    /// which the SILK resampler may still hold the last samples: their part of the fade
    /// is applied when they are released.
    fn fade_out_into_redundant(&mut self, work: &mut Workspace, end: usize) {
        let held = self.pending().min(MAX_HELD);
        let visible = FADE - held;
        for (pcm, redundant) in work.pcm.iter_mut().zip(&work.redundant).take(self.channels) {
            let pcm = &mut pcm[end - visible..end];
            for (i, (p, &r)) in pcm.iter_mut().zip(&redundant[FADE..]).enumerate() {
                *p = celt::fade(i, *p, r);
            }
        }
        let mut pending = PendingFade {
            from: visible,
            len: held,
            ..PendingFade::default()
        };
        for (tail, redundant) in pending.redundant.iter_mut().zip(&work.redundant) {
            tail[..held].copy_from_slice(&redundant[FADE + visible..]);
        }
        if let Some(active) = &mut self.silk_running {
            active.fade = pending;
        }
    }

    /// Decode a 5 ms redundant CELT frame into `work.redundant` and return its final
    /// range.
    fn decode_redundant(&mut self, data: &[u8], toc: Toc, work: &mut Workspace) -> u32 {
        let layout = FrameLayout {
            lm: 1,
            start: 0,
            end: toc.bandwidth.celt_end_band(),
            coded_channels: toc.channels(),
        };
        let mut rc = RangeDecoder::new(data);
        let [left, right] = &mut work.redundant;
        self.celt.decode(
            &mut rc,
            layout,
            &mut work.celt,
            [&mut left[..], &mut right[..]],
            Emphasis::Apply,
        );
        rc.range()
    }
}

/// The redundant CELT frame signalled after the SILK data of a SILK-only or hybrid
/// frame (RFC 6716 section 4.5.1), whose bytes end the frame; `rc` then excludes them.
/// Only a hybrid frame codes the size, which may not fit: a SILK-only frame's redundant
/// frame takes the bytes after the SILK data.
fn parse_redundancy(
    rc: &mut RangeDecoder<'_>,
    mode: Mode,
    data: &[u8],
) -> Result<Option<Redundancy>, DecodeError> {
    let hybrid_bits = if mode == Mode::Hybrid { 20 } else { 0 };
    if mode == Mode::Celt || rc.tell() + 17 + hybrid_bits > 8 * data.len() as i32 {
        return Ok(None);
    }
    if mode == Mode::Hybrid && !rc.bit_logp(12) {
        return Ok(None);
    }
    let celt_to_silk = rc.bit_logp(1);
    let bytes = if mode == Mode::Hybrid {
        rc.uint(256) as usize + 2
    } else {
        data.len() - ((rc.tell() as usize + 7) >> 3)
    };
    let kept = data
        .len()
        .checked_sub(bytes)
        .filter(|&kept| kept as i32 * 8 >= rc.tell())
        .ok_or(DecodeError::Invalid("redundant frame size"))?;
    rc.shrink(bytes);
    Ok(Some(if celt_to_silk {
        Redundancy::CeltToSilk(kept)
    } else {
        Redundancy::SilkToCelt(kept)
    }))
}

/// Start the frame at `at` with the redundant frame, then fade from it into the frame.
fn fade_in_from_redundant(work: &mut Workspace, at: usize, channels: usize) {
    for (pcm, redundant) in work.pcm.iter_mut().zip(&work.redundant).take(channels) {
        let pcm = &mut pcm[at..at + REDUNDANT];
        pcm[..FADE].copy_from_slice(&redundant[..FADE]);
        for (i, (p, &r)) in pcm[FADE..].iter_mut().zip(&redundant[FADE..]).enumerate() {
            *p = celt::fade(i, r, *p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The squared CELT overlap window (RFC 6716 section 4.3.7).
    fn weight(i: usize) -> f32 {
        let phase = core::f64::consts::FRAC_PI_2;
        (phase * (phase * (i as f64 + 0.5) / FADE as f64).sin().powi(2))
            .sin()
            .powi(2) as f32
    }

    #[test]
    fn redundant_frame_fades_follow_the_celt_overlap() {
        let mut stream = StreamDecoder::new(1);
        let mut work = Workspace::new(&Budget::new(1 << 20).unwrap()).unwrap();
        let held = 24;
        let visible = FADE - held;
        stream.silk_running = Some(RunningSilk {
            rate: 8000,
            held,
            fade: PendingFade::default(),
        });
        work.pcm[0].fill(0.75);
        work.redundant[0].fill(-0.25);

        stream.fade_out_into_redundant(&mut work, REDUNDANT);
        assert_eq!(work.pcm[0][REDUNDANT - visible - 1], 0.75);
        for (i, &sample) in work.pcm[0][REDUNDANT - visible..REDUNDANT]
            .iter()
            .enumerate()
        {
            assert!(
                (sample - (0.75 - weight(i))).abs() < 2e-6,
                "fade out sample {i}"
            );
        }
        let fade = &stream.silk_running.as_ref().unwrap().fade;
        assert_eq!((fade.from, fade.len), (visible, held));
        assert_eq!(fade.redundant[0][..held], [-0.25; 24]);

        work.pcm[0].fill(0.75);
        fade_in_from_redundant(&mut work, 1, 1);
        assert_eq!(work.pcm[0][0], 0.75);
        assert_eq!(work.pcm[0][1..1 + FADE], [-0.25; FADE]);
        for (i, &sample) in work.pcm[0][1 + FADE..1 + REDUNDANT].iter().enumerate() {
            assert!(
                (sample - (-0.25 + weight(i))).abs() < 2e-6,
                "fade in sample {i}"
            );
        }
    }
}
