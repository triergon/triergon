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

use core::marker::PhantomData;

mod division;
mod error;
mod layout;
pub mod mdct;
mod selection;
mod window;

/// Selectable channel-layout compatibility rules.
pub mod compat {
    pub use crate::layout::ffmpeg;
}

pub use division::{Divisor, divide, divide_u32};
pub use error::DecodeError;
pub use layout::{ChannelLayout, Speaker, flac_order, native_order, vorbis_order};
pub use selection::{AudioCodec, VideoCodec};
pub use triergon_core::{Budget, BudgetVec, Charged, Error, Reservation};
pub use triergon_pixel::{Colour, PictureView, Plane, SampleAspectRatio};
pub use window::{kbd_window, vorbis_window};

/// The decoder's native sample format before conversion to the frame's `f32` planes.
/// Mixers can use it to reproduce arithmetic in the original sample format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SampleFormat {
    /// 32-bit float; the planes hold the decoder's samples as they are.
    #[default]
    Float,
    /// Signed 16-bit; each sample is exactly `x / 2^15`.
    S16,
    /// Signed 32-bit, left-justified; each sample is `x / 2^31` rounded to `f32`,
    /// exact for up to 24 significant bits.
    S32,
}

/// Decoded audio of one access unit: planar `f32` at full scale 1.0.
#[derive(Clone, Debug, Default)]
pub struct AudioFrame {
    /// Samples per second per channel.
    pub sample_rate: u32,
    /// The speaker of each plane.
    pub layout: ChannelLayout,
    /// Samples in each plane; 0 when the access unit produced none.
    pub samples_per_channel: usize,
    /// What the planes are images of.
    pub sample_format: SampleFormat,
    /// One plane per speaker of `layout`, in its order, `samples_per_channel` samples each.
    pub planes: Vec<Vec<f32>>,
}

impl AudioFrame {
    /// Drop all samples (keeps allocations).
    pub fn clear(&mut self) {
        for plane in &mut self.planes {
            plane.clear();
        }
        self.samples_per_channel = 0;
    }

    /// Size the frame to `channels` planes of `len` samples each, new samples zero.
    ///
    /// The capacity the frame needs is charged to `charge` before any plane grows,
    /// and the charge then matches the frame's whole capacity, so a decoder's budget
    /// covers the output it fills. A refused charge leaves `charge` unchanged; the
    /// frame may have dropped planes beyond `channels`.
    pub fn try_resize(
        &mut self,
        channels: usize,
        len: usize,
        charge: &mut Reservation,
    ) -> Result<(), Error> {
        self.planes.truncate(channels);
        let capacities =
            (0..channels).map(|i| self.planes.get(i).map_or(0, Vec::capacity).max(len));
        let bytes = plane_storage_bytes(self.planes.capacity().max(channels), capacities)?;
        charge.resize_to(bytes)?;
        let mut grew = false;
        if channels > self.planes.len() {
            self.planes
                .try_reserve_exact(channels - self.planes.len())
                .map_err(|_| Error::Allocation)?;
            self.planes.resize_with(channels, Vec::new);
            grew = true;
        }
        for plane in &mut self.planes {
            if len > plane.capacity() {
                plane
                    .try_reserve_exact(len - plane.len())
                    .map_err(|_| Error::Allocation)?;
                grew = true;
            }
            plane.resize(len, 0.0);
        }
        if grew {
            let capacities = self.planes.iter().map(Vec::capacity);
            let bytes = plane_storage_bytes(self.planes.capacity(), capacities)?;
            charge.resize_to(bytes)?;
        }
        Ok(())
    }
}

fn plane_storage_bytes(
    planes: usize,
    mut capacities: impl Iterator<Item = usize>,
) -> Result<usize, Error> {
    let headers = planes
        .checked_mul(size_of::<Vec<f32>>())
        .ok_or(Error::Overflow)?;
    capacities.try_fold(headers, |bytes, samples| {
        let plane = samples
            .checked_mul(size_of::<f32>())
            .ok_or(Error::Overflow)?;
        bytes.checked_add(plane).ok_or(Error::Overflow)
    })
}

/// Stereo downmix parameters a stream carries (AC-3/E-AC-3 centre/surround/LFE mix
/// levels and Dolby/Pro Logic II surround encoding). The default is the conventional
/// -3 dB centre and surrounds with LFE omitted, used when a stream carries none.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DownmixLevels {
    /// Linear gain of the centre channel into each side.
    pub center: f32,
    /// Linear gain of the surround channels.
    pub surround: f32,
    /// Linear gain of the LFE channel, before its -3 dB into each side; 0 omits it.
    pub lfe: f32,
    /// How the surround channels are matrixed into the stereo pair.
    pub encoding: SurroundEncoding,
}

impl Default for DownmixLevels {
    fn default() -> Self {
        Self {
            center: core::f32::consts::FRAC_1_SQRT_2,
            surround: core::f32::consts::FRAC_1_SQRT_2,
            lfe: 0.0,
            encoding: SurroundEncoding::None,
        }
    }
}

/// How a stereo downmix carries the surround channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurroundEncoding {
    /// Each surround channel to its own side.
    None,
    /// Dolby Surround: the surrounds summed out of phase into both sides.
    Dolby,
    /// Dolby Pro Logic II: the surrounds out of phase into both sides, weighted to
    /// their own side.
    ProLogicII,
}

/// Handling of a codec's selectable CRC checks.
/// Each decoder states which policies it supports and which one it uses by default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CrcPolicy {
    /// Leaves selectable CRCs unchecked.
    Ignore = 2,
    /// Checks CRCs and reports a mismatch with the decoded output.
    Report = 0,
    /// Refuses an access unit whose checked CRC fails.
    Reject = 1,
}

/// Conditions encountered while producing audio for one or more access units.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Concealment(u16);

impl Concealment {
    /// A signalled audio extension was skipped.
    pub const EXTENSION_SKIPPED: Self = Self(1 << 0);
    /// An expected audio extension was absent.
    pub const EXTENSION_MISSING: Self = Self(1 << 1);
    /// Unusable stereo parameters caused the decoder to fall back.
    pub const STEREO_FALLBACK: Self = Self(1 << 2);
    /// Coded data needed for part of the output was absent.
    pub const DATA_MISSING: Self = Self(1 << 3);
    /// A signalled checksum was left unchecked.
    pub const CHECKSUM_UNVERIFIED: Self = Self(1 << 4);
    /// The decoder reused previous audio or substituted silence for a repeated block.
    pub const FRAME_REPEATED: Self = Self(1 << 5);
    /// The access unit ended before the coded data was complete.
    pub const INPUT_TRUNCATED: Self = Self(1 << 6);
    /// A checked checksum failed.
    pub const CHECKSUM_FAILED: Self = Self(1 << 7);
    /// An unsupported coding tool caused the decoder to fall back.
    pub const UNSUPPORTED_TOOL: Self = Self(1 << 8);

    /// Whether the decoder reported no conditions.
    pub const fn is_clean(self) -> bool {
        self.0 == 0
    }

    /// Whether all the supplied conditions occurred.
    pub const fn contains(self, conditions: Self) -> bool {
        self.0 & conditions.0 == conditions.0
    }

    /// Adds conditions to the report.
    pub fn insert(&mut self, conditions: Self) {
        self.0 |= conditions.0;
    }
}

/// Stream metadata and decoding conditions for one successful audio access unit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Decoded {
    /// Downmix parameters carried by the stream, when available.
    pub downmix: Option<DownmixLevels>,
    /// Conditions encountered while decoding the access unit.
    pub concealment: Concealment,
}

/// An Annex-B video decoder with caller timestamps carried through reordering.
pub trait VideoDecoder: Send {
    /// Why the decoder refuses an access unit: [`DecodeError`], or its crate's own enum
    /// with the same classes and more detail.
    type Error;

    /// Decodes one Annex B access unit with its caller timestamp.
    ///
    /// # Errors
    ///
    /// Returns the first NAL unit error without consuming later units in the access
    /// unit. The decoder remains usable.
    fn send(&mut self, au: &[u8], pts: Option<i64>) -> Result<(), Self::Error>;
    /// The next picture in output order, if ready. The view borrows the decoder until
    /// the next call; it returns `None` once no picture is ready.
    fn receive(&mut self) -> Option<PictureView<'_>>;
    /// End of stream: every remaining picture becomes receivable. The decoder then stands
    /// as after [`VideoDecoder::reset`]: the next access unit starts a new sequence and
    /// finds no earlier picture to refer to.
    fn flush(&mut self);
    /// Discontinuity: drop all decoder state except parameter sets.
    fn reset(&mut self);

    /// This decoder boxed, its errors converted to `E`: the form for a caller that
    /// chooses the codec at run time. Every workspace decoder can use [`Error`] for
    /// `E`, giving a [`DynVideoDecoder`]. Every call forwards to this decoder unchanged; only a
    /// refusal changes type, through `Into`.
    fn boxed<E: 'static>(self) -> Box<dyn VideoDecoder<Error = E>>
    where
        Self: Sized + 'static,
        Self::Error: Into<E>,
    {
        Box::new(Converting {
            decoder: self,
            error: PhantomData,
        })
    }
}

/// An audio decoder taking one access unit at a time.
pub trait AudioDecoder: Send {
    /// Why the decoder refuses an access unit: [`DecodeError`], or its crate's own enum
    /// with the same classes and more detail.
    type Error;

    /// Replace `out` with the output of `au` (`samples_per_channel == 0` when it
    /// produced none). Returns any stream downmix metadata and the access unit's
    /// concealment report. A refused access unit leaves the decoder usable.
    fn decode(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<Decoded, Self::Error>;
    /// Samples at the start of the stream that carry no signal and are discarded unless
    /// the container says otherwise (the Opus pre-skip); 0 for most decoders.
    fn delay(&self) -> usize {
        0
    }
    /// End of stream: replace `out` with any samples the decoder still holds back
    /// (`samples_per_channel == 0` when there are none, as for most decoders).
    fn flush(&mut self, out: &mut AudioFrame) -> Result<(), Self::Error> {
        out.clear();
        Ok(())
    }
    /// Discontinuity: drop all signal history.
    fn reset(&mut self);

    /// This decoder boxed, its errors converted to `E`: the form for a caller that
    /// chooses the codec at run time. Every workspace decoder can use [`Error`] for
    /// `E`, giving a [`DynAudioDecoder`]. Every call forwards to this decoder unchanged, the provided
    /// [`delay`](Self::delay) and [`flush`](Self::flush) included; only a refusal changes
    /// type, through `Into`.
    fn boxed<E: 'static>(self) -> Box<dyn AudioDecoder<Error = E>>
    where
        Self: Sized + 'static,
        Self::Error: Into<E>,
    {
        Box::new(Converting {
            decoder: self,
            error: PhantomData,
        })
    }
}

/// A video decoder of a codec chosen at run time. It refuses with the workspace
/// [`Error`]; [`VideoDecoder::boxed`] makes one from a codec crate's decoder.
pub type DynVideoDecoder = dyn VideoDecoder<Error = Error>;

/// An audio decoder of a codec chosen at run time. It refuses with the workspace
/// [`Error`]; [`AudioDecoder::boxed`] makes one from a codec crate's decoder.
pub type DynAudioDecoder = dyn AudioDecoder<Error = Error>;

/// The decoder behind [`VideoDecoder::boxed`] and [`AudioDecoder::boxed`]: every method
/// forwards, and a refusal converts to `E` on the way out.
// A separate audio vtable with workspace errors adds 278,545 instructions on E-AC-3 SPX.
struct Converting<D, E> {
    decoder: D,
    // `fn() -> E`: the wrapper holds no `E`, so it is `Send` whenever the decoder is.
    error: PhantomData<fn() -> E>,
}

impl<D: VideoDecoder, E> VideoDecoder for Converting<D, E>
where
    D::Error: Into<E>,
{
    type Error = E;

    fn send(&mut self, au: &[u8], pts: Option<i64>) -> Result<(), E> {
        self.decoder.send(au, pts).map_err(Into::into)
    }
    fn receive(&mut self) -> Option<PictureView<'_>> {
        self.decoder.receive()
    }
    fn flush(&mut self) {
        self.decoder.flush();
    }
    fn reset(&mut self) {
        self.decoder.reset();
    }
}

impl<D: AudioDecoder, E> AudioDecoder for Converting<D, E>
where
    D::Error: Into<E>,
{
    type Error = E;

    fn decode(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<Decoded, E> {
        self.decoder.decode(au, out).map_err(Into::into)
    }
    fn delay(&self) -> usize {
        self.decoder.delay()
    }
    fn flush(&mut self, out: &mut AudioFrame) -> Result<(), E> {
        self.decoder.flush(out).map_err(Into::into)
    }
    fn reset(&mut self) {
        self.decoder.reset();
    }
}
