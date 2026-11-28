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
mod error;
mod frame;
mod layout;
mod output;
mod predict;
mod residual;
mod sample;
mod scratch;
mod stereo;
mod stream;
mod subframe;

pub use error::DecodeError;
pub use output::IntegerFrame;
pub use triergon_codec::{AudioFrame, Budget, ChannelLayout, Error, Speaker};

use compat::ffmpeg::CrcPolicy;
use frame::FrameDecoder;
use output::{FloatOutput, IntegerOutput};
use stream::Stream;
use triergon_codec::{AudioDecoder, Concealment, Decoded, Reservation};

/// Storage limits of one decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Bytes of storage that depends on the stream: the channel buffers and the output
    /// frames the decoder fills. The default, 7 MiB, holds the largest frame RFC 9639
    /// allows (65536 samples of eight channels) in both outputs, the buffers of a 32-bit
    /// stereo frame, and a copy of the largest buffer while it grows.
    pub live_storage_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            live_storage_bytes: 7 << 20,
        }
    }
}

/// The format of one decoded frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameInfo {
    /// Samples per second: the frame header's, else STREAMINFO's.
    pub sample_rate: u32,
    /// The sample size, 4 to 32: the frame header's, else the stream's.
    pub bits_per_sample: u8,
    /// The output planes: STREAMINFO's layout when the frame has its channel count, else
    /// the default layout of the frame's count.
    pub layout: ChannelLayout,
    /// The block size, 1 to 65536 (at most STREAMINFO's maximum).
    pub samples_per_channel: usize,
    /// Whether the frame footer's CRC-16 matched. Absent when validation is disabled.
    pub crc_ok: Option<bool>,
}

/// A FLAC decoder: one frame per access unit.
#[derive(Debug)]
pub struct Decoder {
    frames: FrameDecoder,
    /// Pool of the stream-sized storage, which [`IntegerFrame`]s charge as well.
    budget: Budget,
    /// Charge of the float frame the last access unit sized.
    output_charge: Reservation,
}

impl Decoder {
    /// A decoder for the canonical configuration `configuration` (`fLaC` and the
    /// metadata blocks, STREAMINFO first), with a pool of the default limit.
    ///
    /// Empty `configuration` decodes a stream picked up at a frame header, as FFmpeg
    /// does without extradata: each frame must code its sample rate and size.
    pub fn new(configuration: &[u8]) -> Result<Decoder, DecodeError> {
        Decoder::with_limits(configuration, Limits::default())
    }

    /// As [`Decoder::new`], with its own pool of `limits.live_storage_bytes`. Fails as
    /// `new` does, or for a limit below a pool's own charge.
    pub fn with_limits(configuration: &[u8], limits: Limits) -> Result<Decoder, DecodeError> {
        Decoder::new_in(configuration, &Budget::new(limits.live_storage_bytes)?)
    }

    /// As [`Decoder::new`], charging the caller's pool.
    pub fn new_in(configuration: &[u8], budget: &Budget) -> Result<Decoder, DecodeError> {
        Ok(Decoder {
            frames: FrameDecoder::new(Stream::from_configuration(configuration)?, budget),
            budget: budget.clone(),
            output_charge: Reservation::empty(budget),
        })
    }

    /// The decoder with `policy` for frame CRCs.
    #[must_use]
    pub fn with_crc_policy(mut self, policy: CrcPolicy) -> Decoder {
        self.frames.crc = policy;
        self
    }

    /// Decodes the frame as planar `f32` scaled to full scale for its sample size.
    /// Replaces `out`, leaving `samples_per_channel == 0` on refusal.
    ///
    /// # Errors
    ///
    /// Refuses malformed or unsupported frames, CRC mismatches under the rejecting
    /// policy and storage charges the pool cannot cover.
    pub fn decode(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<FrameInfo, DecodeError> {
        let mut output = FloatOutput::new(out, &mut self.output_charge);
        self.frames.decode(au, &mut output)
    }

    /// An empty frame for [`Decoder::decode_integer`], charged to this decoder's pool.
    pub fn integer_frame(&self) -> IntegerFrame {
        IntegerFrame::new_in(&self.budget)
    }

    /// Replaces `out` with the frame `au` holds as the lossless integer samples. On
    /// failure `out` is left empty.
    ///
    /// # Errors
    ///
    /// Refuses malformed or unsupported frames, CRC mismatches under the rejecting
    /// policy and storage charges the pool cannot cover.
    pub fn decode_integer(
        &mut self,
        au: &[u8],
        out: &mut IntegerFrame,
    ) -> Result<FrameInfo, DecodeError> {
        let mut output = IntegerOutput::new(out);
        self.frames.decode(au, &mut output)
    }

    /// Forgets the sample size learned from a headerless stream.
    pub fn reset(&mut self) {
        self.frames.reset();
    }
}

impl AudioDecoder for Decoder {
    type Error = DecodeError;

    fn decode(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<Decoded, DecodeError> {
        let info = Decoder::decode(self, au, out)?;
        Ok(Decoded {
            downmix: None,
            concealment: match info.crc_ok {
                Some(true) => Concealment::default(),
                Some(false) => Concealment::CHECKSUM_FAILED,
                None => Concealment::CHECKSUM_UNVERIFIED,
            },
        })
    }

    fn reset(&mut self) {
        Decoder::reset(self);
    }
}
