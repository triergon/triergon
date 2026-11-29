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

pub mod compat;
mod layer12;
mod layer3;
mod synthesis;

pub use triergon_codec::{AudioFrame, Budget, ChannelLayout, DecodeError, Error, Speaker};

use triergon_codec::SampleFormat;
use triergon_codec::{AudioDecoder, Charged, Concealment, Decoded, Reservation};
use triergon_framing::mpeg_audio::{MpegAudioHeader, MpegLayer};

use compat::ffmpeg::Policy;
use layer3::Layer3;
use synthesis::Synthesis;

/// Storage limits of one decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Bytes of storage that depends on the stream: the signal state, built with the
    /// first frame, and the output frame the decoder fills (at most 1152 samples of two
    /// channels). The default, 1 MiB, leaves a wide margin above both.
    pub live_storage_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            live_storage_bytes: 1 << 20,
        }
    }
}

/// An MPEG-1/2 audio Layer I, II and III decoder. Each access unit is one frame,
/// header included.
#[derive(Debug)]
pub struct Decoder {
    budget: Budget,
    output_charge: Reservation,
    /// Built and charged with the first frame.
    state: Option<Charged<Box<State>>>,
    policy: Policy,
}

/// Signal state, fixed in size.
#[derive(Debug)]
struct State {
    synthesis: [Synthesis; 2],
    layer3: Layer3,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    /// Signalled CRCs are reported as unchecked.
    pub const CRC_POLICY: triergon_codec::CrcPolicy = triergon_codec::CrcPolicy::Ignore;

    /// A decoder with a pool of the default limit.
    pub fn new() -> Self {
        #[expect(
            clippy::expect_used,
            reason = "the default limit is far above a pool's own charge"
        )]
        Self::with_limits(Limits::default()).expect("default storage budget")
    }

    /// A decoder with its own pool of `limits.live_storage_bytes`. Fails only for a
    /// limit below a pool's own charge.
    pub fn with_limits(limits: Limits) -> Result<Self, DecodeError> {
        Ok(Self::new_in(&Budget::new(limits.live_storage_bytes)?))
    }

    /// A decoder charging the caller's pool.
    pub fn new_in(budget: &Budget) -> Self {
        Decoder {
            budget: budget.clone(),
            output_charge: Reservation::empty(budget),
            state: None,
            policy: Policy::Specification,
        }
    }

    /// Selects the intensity stereo convention for subsequently decoded frames.
    #[must_use]
    pub fn with_policy(mut self, policy: Policy) -> Self {
        self.policy = policy;
        self
    }

    /// Decodes one MPEG audio frame. The output holds the rate, layout and sample count;
    /// additional header fields are available from framing's `MpegAudioHeader`.
    /// Replaces `out`; a refusal leaves `samples_per_channel == 0`.
    ///
    /// # Errors
    ///
    /// Refuses an invalid or free-format frame and a storage charge the pool cannot cover.
    pub fn decode(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<(), DecodeError> {
        self.decode_frame(au, out).map(drop)
    }

    /// Clears the bit reservoir, filter bank and overlap history after a discontinuity.
    /// Retains Layer III scalefactors for a granule that reuses them (`scfsi`).
    pub fn reset(&mut self) {
        if let Some(state) = &mut self.state {
            for filter in &mut state.synthesis {
                filter.reset();
            }
            state.layer3.reset();
        }
    }

    fn decode_frame(
        &mut self,
        au: &[u8],
        out: &mut AudioFrame,
    ) -> Result<Concealment, DecodeError> {
        self.decode_pcm(au, out).inspect_err(|_| out.clear())
    }

    fn decode_pcm(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<Concealment, DecodeError> {
        let header = MpegAudioHeader::from_bytes(au).ok_or(DecodeError::Invalid("frame header"))?;
        let length = header
            .frame_bytes()
            .ok_or(DecodeError::Unsupported("free-format frame"))?;
        let frame = &au[..length.min(au.len())];
        let state: &mut State = match &mut self.state {
            Some(state) => state,
            slot => slot.insert(Charged::boxed(
                &self.budget,
                State {
                    synthesis: [Synthesis::default(), Synthesis::default()],
                    layer3: Layer3::new(),
                },
            )?),
        };
        let channels = usize::from(header.channels());
        let samples = header.samples_per_frame() as usize;
        out.try_resize(channels, samples, &mut self.output_charge)?;
        out.sample_rate = header.sample_rate;
        out.layout = if channels == 1 {
            ChannelLayout::MONO
        } else {
            ChannelLayout::STEREO
        };
        out.samples_per_channel = samples;
        out.sample_format = SampleFormat::Float;
        let planes = &mut out.planes;
        let mut concealment = Concealment::default();
        if header.crc {
            concealment.insert(Concealment::CHECKSUM_UNVERIFIED);
        }
        if frame.len() < length {
            concealment.insert(Concealment::INPUT_TRUNCATED);
        }
        match header.layer {
            MpegLayer::I => {
                if self.policy == Policy::Specification {
                    layer12::validate_layer1(&header, frame)?;
                }
                layer12::decode::<1>(&header, frame, &mut state.synthesis, planes);
            }
            MpegLayer::II => layer12::decode::<3>(&header, frame, &mut state.synthesis, planes),
            MpegLayer::III => {
                concealment.insert(state.layer3.decode(
                    &header,
                    frame,
                    &mut state.synthesis,
                    planes,
                    self.policy,
                )?);
            }
        }
        Ok(concealment)
    }
}

impl AudioDecoder for Decoder {
    type Error = DecodeError;

    fn decode(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<Decoded, DecodeError> {
        Ok(Decoded {
            downmix: None,
            concealment: self.decode_frame(au, out)?,
        })
    }

    fn reset(&mut self) {
        Decoder::reset(self);
    }
}
