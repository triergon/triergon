#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![warn(
    missing_docs,
    missing_debug_implementations,
    unreachable_pub,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used
)]

mod celt;
pub mod compat;
mod const_math;
mod multistream;
mod packet;
mod range;
mod silk;
mod stream;

use celt::Emphasis;
use compat::ffmpeg::Policy;
use multistream::Mapping;
use packet::PacketLayout;
use stream::{MAX_HELD, StagedPacket, StreamDecoder, Workspace};
use triergon_codec::{AudioDecoder, BudgetVec, Charged, Concealment, Decoded, Reservation};
pub use triergon_codec::{AudioFrame, Budget, ChannelLayout, DecodeError, Error, Speaker};
use triergon_framing::opus::{self, OpusHead};

/// Storage limits of one decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Bytes of storage that depends on the stream: the state of every stream and the
    /// output frame the decoder fills. The default, 64 MiB, holds the state of 255
    /// streams and the largest output frame (93 channels of 120 ms) with a wide margin.
    pub live_storage_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            live_storage_bytes: 64 << 20,
        }
    }
}

/// An Opus decoder for one logical stream: a single Opus stream or a multistream
/// (RFC 7845 section 5.1.1), decoding to 48 kHz.
///
/// Mapped planes use the workspace's speaker order. The decoder applies the header's
/// output gain and reports pre-skip as the stream's start [`delay`](AudioDecoder::delay)
/// for the consumer to discard if the container has not already trimmed it.
///
/// SILK output may lag its packet: after a start, the SILK resampler holds back up to
/// 24 samples of the first narrowband frame and releases them ahead of the next frame
/// once SILK stops or changes its internal rate. That packet's output is longer than
/// its duration by as many samples, and the first one's shorter. At the end of the
/// stream the samples still held come out of [`Decoder::flush`] (or
/// [`AudioDecoder::flush`]); a consumer that skips it loses them. CELT-only streams
/// hold nothing back. In a multistream packet, output shares the latency of the
/// slowest stream. Flush emits the remaining aligned samples.
#[derive(Debug)]
pub struct Decoder {
    mapping: Mapping,
    policy: Policy,
    alignment: Option<Alignment>,
    pre_skip: u16,
    concealment: Concealment,
    streams: BudgetVec<StreamDecoder>,
    /// What checking a packet reads of every stream, for decoding it.
    staging: BudgetVec<StagedPacket>,
    work: Charged<Box<Workspace>>,
    output_charge: Reservation,
}

impl Decoder {
    /// Creates a decoder with a pool of the default limit from an `OpusHead`
    /// identification header (RFC 7845 section 5.1).
    ///
    /// # Errors
    ///
    /// Refuses an invalid header, an unsupported mapping, a channel count above the
    /// layout capacity or a storage charge the pool cannot cover.
    pub fn new(configuration: &[u8]) -> Result<Decoder, DecodeError> {
        Decoder::with_limits(configuration, Limits::default())
    }

    /// Creates a decoder with a pool of `limits.live_storage_bytes`.
    ///
    /// # Errors
    /// Refuses the same configurations as [`Decoder::new`] and a limit below the
    /// pool's own charge.
    pub fn with_limits(configuration: &[u8], limits: Limits) -> Result<Decoder, DecodeError> {
        Decoder::new_in(configuration, &Budget::new(limits.live_storage_bytes)?)
    }

    /// Creates a decoder that charges the caller's pool.
    ///
    /// # Errors
    ///
    /// Refuses the same configurations as [`Decoder::new`] and uses the caller's
    /// pool for storage admission.
    pub fn new_in(configuration: &[u8], budget: &Budget) -> Result<Decoder, DecodeError> {
        let head = OpusHead::parse(configuration).map_err(|error| match error {
            Error::Invalid(detail) => DecodeError::Invalid(detail),
            Error::Unsupported(detail) => DecodeError::Unsupported(detail),
            Error::Truncated => DecodeError::Invalid("truncated Opus identification header"),
            _ => DecodeError::Invalid("Opus identification header"),
        })?;
        let mapping = Mapping::new(&head)?;
        let mut streams = BudgetVec::new(budget);
        streams.try_reserve_exact(mapping.streams())?;
        for stream in 0..mapping.streams() {
            streams
                .try_push(StreamDecoder::new(mapping.stream_channels(stream)))
                .map_err(|error| error.error)?;
        }
        let alignment = if streams.len() > 1 {
            Some(Alignment {
                held: 0,
                tails: BudgetVec::try_filled(budget, StreamTail::default(), streams.len())?,
            })
        } else {
            None
        };
        Ok(Decoder {
            mapping,
            policy: Policy::default(),
            alignment,
            pre_skip: head.pre_skip,
            concealment: Concealment::default(),
            staging: BudgetVec::try_filled(budget, StagedPacket::default(), streams.len())?,
            streams,
            work: Charged::boxed(budget, Workspace::new(budget)?)?,
            output_charge: Reservation::empty(budget),
        })
    }

    /// Selects SILK arithmetic, delays, mode transitions and CELT noise order.
    #[must_use]
    pub fn with_policy(mut self, policy: Policy) -> Self {
        self.policy = policy;
        for stream in self.streams.iter_mut() {
            stream.set_policy(policy);
        }
        self
    }

    /// The output channel layout.
    pub fn layout(&self) -> ChannelLayout {
        self.mapping.layout()
    }

    /// The range decoder's final `rng` after the last frame of the last packet, XORed
    /// with that of its redundant frame and over the streams. A stream whose last frame
    /// has at most one byte contributes 0, as one does after [`Decoder::reset`].
    /// The RFC 6716 test vectors record this value per packet.
    pub fn final_range(&self) -> u32 {
        self.streams
            .iter()
            .fold(0, |range, stream| range ^ stream.final_range())
    }

    /// Emits the samples still held back at the end of the stream: the SILK resampler
    /// delays the first narrowband frame after a start by up to 24 samples and releases
    /// them when SILK stops, changes rate, or here. Replaces `out`.
    ///
    /// # Errors
    ///
    /// Clears `out` if the pool cannot cover the output's storage charge or if
    /// reference mode encounters streams holding unequal sample counts (`Unsupported`).
    pub fn flush(&mut self, out: &mut AudioFrame) -> Result<(), DecodeError> {
        out.samples_per_channel = 0;
        let aligns = self.aligns();
        let alignment = self.alignment.as_mut().filter(|_| aligns);
        let samples = if let Some(alignment) = &alignment {
            alignment.held
        } else {
            let samples = self.streams.first().map_or(0, StreamDecoder::pending);
            if self
                .streams
                .iter()
                .any(|stream| stream.pending() != samples)
            {
                out.clear();
                return Err(UNEQUAL_DELAY);
            }
            samples
        };
        let mut alignment = alignment;
        out.try_resize(self.mapping.channels(), samples, &mut self.output_charge)
            .inspect_err(|_| out.clear())?;
        for (index, stream) in self.streams.iter_mut().enumerate() {
            let produced = stream.flush(&mut self.work);
            if let Some(alignment) = &mut alignment {
                alignment.tails[index].align(&mut self.work.pcm, produced, samples);
            } else {
                debug_assert_eq!(produced, samples);
            }
            self.mapping
                .distribute(index, &self.work.pcm, samples, &mut out.planes);
        }
        if let Some(alignment) = alignment {
            alignment.held = 0;
        }
        self.finish(samples, out);
        Ok(())
    }

    /// Decodes one Opus packet, including every stream of a multistream packet.
    /// Replaces `out`; a refusal leaves `samples_per_channel == 0`.
    ///
    /// # Errors
    ///
    /// Refuses malformed or inconsistent packets and storage charges the pool cannot
    /// cover. A refusal leaves each stream's signal history intact.
    pub fn decode(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<(), DecodeError> {
        self.concealment = Concealment::default();
        let Checked {
            samples,
            emphasis,
            next_held,
        } = self.check(au).inspect_err(|_| out.clear())?;
        out.try_resize(self.mapping.channels(), samples, &mut self.output_charge)
            .inspect_err(|_| out.clear())?;
        let mut rest = au;
        for (index, (stream, stage)) in self.streams.iter_mut().zip(self.staging.iter()).enumerate()
        {
            let packet = stage.layout.packet(rest);
            if stage.layout.has_empty_frame() {
                self.concealment.insert(Concealment::DATA_MISSING);
            }
            rest = &rest[stage.layout.len..];
            let produced = stream.decode(&packet, stage, &mut self.work, emphasis);
            if let (Some(alignment), Some(_)) = (&mut self.alignment, next_held) {
                alignment.tails[index].align(&mut self.work.pcm, produced, samples);
            } else {
                debug_assert_eq!(produced, samples);
            }
            self.mapping
                .distribute(index, &self.work.pcm, samples, &mut out.planes);
        }
        if let (Some(alignment), Some(held)) = (&mut self.alignment, next_held) {
            alignment.held = held;
        }
        if emphasis == Emphasis::Defer {
            self.deemphasise(samples, &mut out.planes);
        }
        self.finish(samples, out);
        Ok(())
    }

    /// Whether the last successful packet contained a frame with no coded payload
    /// (RFC 6716 section 3.2.1). Refusal and reset clear this flag.
    pub fn missing_frame(&self) -> bool {
        self.concealment.contains(Concealment::DATA_MISSING)
    }

    /// Drops the signal history of every stream after a discontinuity.
    pub fn reset(&mut self) {
        self.concealment = Concealment::default();
        if let Some(alignment) = &mut self.alignment {
            alignment.held = 0;
            for tail in alignment.tails.iter_mut() {
                tail.len = 0;
            }
        }
        for stream in self.streams.iter_mut() {
            stream.reset();
        }
    }

    /// De-emphasise the first `samples` of every plane a stream channel feeds, with and
    /// into that channel's filter memory. A channel that feeds several planes runs from
    /// the same memory in each and leaves the same memory. Not inlined: its per-plane
    /// arrays would otherwise enlarge the stack frame of every packet's decoding.
    #[inline(never)]
    fn deemphasise(&mut self, samples: usize, planes: &mut [Vec<f32>]) {
        const CAPACITY: usize = ChannelLayout::CAPACITY;
        let mut memory = [0f32; CAPACITY];
        let mut lanes: [&mut [f32]; CAPACITY] = core::array::from_fn(|_| <&mut [f32]>::default());
        let mut fed = 0;
        for (plane, source) in planes.iter_mut().zip(self.mapping.sources()) {
            if let Some((stream, channel)) = source {
                memory[fed] = self.streams[stream].deemphasis_memory()[channel];
                lanes[fed] = &mut plane[..samples];
                fed += 1;
            }
        }
        celt::deemphasise_channels(&mut memory[..fed], &mut lanes[..fed]);
        for (&m, source) in memory.iter().zip(self.mapping.sources().flatten()) {
            let (stream, channel) = source;
            self.streams[stream].deemphasis_memory()[channel] = m;
        }
    }

    /// Check every sub-packet of `au` against its stream, staging what decoding them
    /// continues from, and return the samples per channel they decode to, which must
    /// agree, and where their de-emphasis runs: for all channels together once the
    /// streams are decoded when every stream decodes CELT frames alone.
    fn check(&mut self, au: &[u8]) -> Result<Checked, DecodeError> {
        let aligned = self.alignment.as_ref().filter(|_| self.aligns());
        let mut next_held = 0;
        let mut coded = None;
        let mut samples = None;
        let mut emphasis = Emphasis::Defer;
        let mut rest = au;
        let streams = self.streams.len();
        for (index, (stream, stage)) in self.streams.iter().zip(self.staging.iter_mut()).enumerate()
        {
            // All but the last elementary packet carry their own length.
            let layout = PacketLayout::parse(rest, index + 1 < streams)
                .map_err(|error| DecodeError::Invalid(error.message()))?;
            let packet = layout.packet(rest);
            let duration = packet.frames().len() * packet.toc.duration.samples();
            let len = stream.check(&packet, stage, duration)?;
            if *coded.get_or_insert(duration) != duration {
                return Err(DecodeError::Invalid("streams of unequal duration"));
            }
            if aligned.is_some() {
                next_held = next_held.max(duration + stream.pending() - len);
            } else if *samples.get_or_insert(len) != len {
                return Err(UNEQUAL_DELAY);
            }
            if !stream.can_defer_emphasis(&packet) {
                emphasis = Emphasis::Apply;
            }
            rest = &rest[layout.len..];
            stage.layout = layout;
        }
        if let Some(alignment) = aligned {
            if alignment.held != 0 || next_held != 0 {
                emphasis = Emphasis::Apply;
            }
            Ok(Checked {
                samples: coded.unwrap_or(0) + alignment.held - next_held,
                emphasis,
                next_held: Some(next_held),
            })
        } else {
            Ok(Checked {
                samples: samples.unwrap_or(0),
                emphasis,
                next_held: None,
            })
        }
    }

    /// Whether multistream output shares the delay of the slowest stream.
    fn aligns(&self) -> bool {
        self.alignment
            .as_ref()
            .is_some_and(|a| self.policy != Policy::Reference || a.held != 0)
    }

    fn finish(&self, samples: usize, out: &mut AudioFrame) {
        self.mapping.finish(samples, &mut out.planes);
        out.sample_rate = opus::SAMPLE_RATE;
        out.layout = self.mapping.layout();
        out.samples_per_channel = samples;
    }
}

/// Valid streams whose resamplers hold back different sample counts, which only the
/// default policy aligns.
const UNEQUAL_DELAY: DecodeError = DecodeError::Unsupported("streams of unequal resampler delay");

/// What a checked packet decodes to.
struct Checked {
    samples: usize,
    emphasis: Emphasis,
    /// The samples aligned streams hold back after this packet.
    next_held: Option<usize>,
}

/// A common output delay large enough to cover every elementary stream's resampler.
#[derive(Debug)]
struct Alignment {
    held: usize,
    tails: BudgetVec<StreamTail>,
}

#[derive(Clone, Copy, Debug, Default)]
struct StreamTail {
    samples: [[f32; MAX_HELD]; 2],
    len: usize,
}

impl StreamTail {
    /// Prepend queued samples and hold the suffix that would run ahead of another stream.
    /// `check` chose `samples` so that `self.len <= samples <= self.len + produced`.
    fn align(&mut self, pcm: &mut [BudgetVec<f32>; 2], produced: usize, samples: usize) {
        if self.len == 0 && produced == samples {
            return;
        }
        debug_assert!(self.len <= samples && samples <= self.len + produced);
        let used = samples - self.len;
        let kept = produced - used;
        for (plane, tail) in pcm.iter_mut().zip(&mut self.samples) {
            plane.copy_within(used..produced, samples);
            plane.copy_within(..used, self.len);
            plane[..self.len].copy_from_slice(&tail[..self.len]);
            tail[..kept].copy_from_slice(&plane[samples..samples + kept]);
        }
        self.len = kept;
    }
}

impl AudioDecoder for Decoder {
    type Error = DecodeError;

    fn decode(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<Decoded, DecodeError> {
        Decoder::decode(self, au, out)?;
        Ok(Decoded {
            downmix: None,
            concealment: self.concealment,
        })
    }

    fn delay(&self) -> usize {
        usize::from(self.pre_skip)
    }

    fn flush(&mut self, out: &mut AudioFrame) -> Result<(), DecodeError> {
        Decoder::flush(self, out)
    }

    fn reset(&mut self) {
        Decoder::reset(self);
    }
}
