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

mod codebook;
pub mod compat;
mod floor0;
mod floor1;
mod mapping;
mod residue;
mod setup;
mod spectra;
mod tables;
mod window;

#[cfg(test)]
#[path = "../tests/support/bits.rs"]
mod test_bits;

use triergon_bitstream::LsbReader;
use triergon_codec::SampleFormat;
use triergon_codec::mdct::Imdct;
use triergon_codec::{
    AudioDecoder, BudgetVec, Concealment, Decoded, Reservation, native_order, vorbis_order,
};
pub use triergon_codec::{AudioFrame, Budget, ChannelLayout, DecodeError, Error, Speaker};
use triergon_framing::vorbis::{VorbisHeaders, VorbisIdentification};

use compat::ffmpeg::Policy;
use floor0::Coefficients;
use floor1::Points;
use mapping::{Mapping, Mode, decouple};
use residue::Member;
use setup::{Floor, Setup, ilog};
use spectra::Spectra;
use window::{Block, Blocks, Slopes, fade_out, fold, overlap_add};

/// Storage limits of one decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Bytes of storage that depends on the stream: the setup header's codebook, floor
    /// and residue tables, the per-channel block buffers and the output frame the
    /// decoder fills. The default, 32 MiB, holds 93 channels of 8192-sample blocks
    /// (about 7 MiB) next to setup tables many times those of any encoder.
    pub live_storage_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            live_storage_bytes: 32 << 20,
        }
    }
}

/// The floor one channel decoded in the current packet.
#[derive(Clone, Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "preallocated scratch avoids packet allocations"
)]
enum ChannelFloor {
    Unused,
    Lsp {
        amplitude: u64,
        coefficients: Coefficients,
    },
    Linear(Points),
}

/// A Vorbis I decoder.
///
/// Each audio packet yields the samples from the centre of the previous block to the
/// centre of its own, `previous / 4 + current / 4` per channel; the first packet after
/// construction or [`Decoder::reset`] only primes the overlap and yields none.
/// Planes follow FFmpeg's native channel order.
#[derive(Debug)]
pub struct Decoder {
    sample_rate: u32,
    layout: ChannelLayout,
    /// Output plane of each coded channel.
    planes: [u8; ChannelLayout::CAPACITY],
    blocksizes: Blocks<usize>,
    setup: Setup,
    imdct: Blocks<Imdct>,
    slopes: Slopes,
    /// The spectrum of each channel in the current block.
    spectra: Spectra,
    /// The last output quarter of each channel's previous inverse MDCT, which with its
    /// reverse makes the right half the next block laps.
    overlap: Spectra,
    floors: BudgetVec<ChannelFloor>,
    /// The DCT-IV of one channel's spectrum.
    dct: BudgetVec<f32>,
    scratch: residue::Scratch,
    /// The block size of the previous packet; `None` until a packet primed the overlap.
    previous: Option<Block>,
    /// Charge of the output frame the last packet sized.
    output: Reservation,
    policy: Policy,
}

/// Scale of the inverse MDCT that gives output at full scale 1.0.
const IMDCT_SCALE: f64 = 1.0;

impl Decoder {
    /// A decoder for `configuration`, the identification, comment and setup headers
    /// Xiph-laced (Matroska `CodecPrivate`), with a pool of the default limit.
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
        let headers = VorbisHeaders::from_laced(configuration)
            .map_err(|error| header_error(error, "truncated Vorbis configuration"))?;
        Decoder::from_headers_in(
            headers.identification,
            headers.comment,
            headers.setup,
            budget,
        )
    }

    /// A decoder for the three separate header packets, with the default storage limit.
    /// Fails if a required header is invalid or its setup exceeds the storage limit.
    pub fn from_headers(
        identification: &[u8],
        comment: &[u8],
        setup: &[u8],
    ) -> Result<Decoder, DecodeError> {
        Decoder::from_headers_with_limits(identification, comment, setup, Limits::default())
    }

    /// As [`Decoder::from_headers`], with its own pool of `limits.live_storage_bytes`.
    /// A limit below the pool's own charge also fails.
    pub fn from_headers_with_limits(
        identification: &[u8],
        comment: &[u8],
        setup: &[u8],
        limits: Limits,
    ) -> Result<Decoder, DecodeError> {
        Decoder::from_headers_in(
            identification,
            comment,
            setup,
            &Budget::new(limits.live_storage_bytes)?,
        )
    }

    /// A decoder for the identification, comment and setup header packets as an Ogg
    /// stream carries them, charging the caller's pool.
    pub fn from_headers_in(
        identification: &[u8],
        comment: &[u8],
        setup: &[u8],
        budget: &Budget,
    ) -> Result<Decoder, DecodeError> {
        let id = VorbisIdentification::parse(identification)
            .map_err(|error| header_error(error, "truncated Vorbis identification header"))?;
        if !comment.starts_with(b"\x03vorbis") {
            return Err(DecodeError::Invalid("comment header"));
        }
        let channels = usize::from(id.channels);
        let blocksizes = id.blocksize.map(usize::from);
        let (layout, planes) = output_layout(channels).ok_or(DecodeError::Unsupported(
            "more channels than an output layout holds",
        ))?;
        let setup = Setup::parse(setup, channels, blocksizes, budget)?;

        let half = blocksizes[1] / 2;
        let imdct = [
            Imdct::new(blocksizes[0], IMDCT_SCALE, budget)?,
            Imdct::new(blocksizes[1], IMDCT_SCALE, budget)?,
        ];
        let interleaves = setup.residues.iter().any(residue::Residue::interleaves);
        let classes = setup
            .residues
            .iter()
            .map(|residue| residue.class_slots(channels, half))
            .max()
            .unwrap_or(0);
        Ok(Decoder {
            sample_rate: id.sample_rate,
            layout,
            planes,
            blocksizes: Blocks(blocksizes),
            imdct: Blocks(imdct),
            slopes: Slopes::new(blocksizes, budget)?,
            spectra: Spectra::new(channels, half, budget)?,
            overlap: Spectra::new(channels, half, budget)?,
            floors: BudgetVec::try_filled(budget, ChannelFloor::Unused, channels)?,
            dct: BudgetVec::try_filled(budget, 0.0, half)?,
            scratch: residue::Scratch {
                interleaved: BudgetVec::try_filled(
                    budget,
                    0.0,
                    if interleaves { channels * half } else { 0 },
                )?,
                classes: BudgetVec::try_filled(budget, 0, classes)?,
            },
            setup,
            previous: None,
            output: Reservation::empty(budget),
            policy: Policy::Specification,
        })
    }

    /// Selects the coupling convention and how subsequent packets handle exhaustion.
    #[must_use]
    pub fn with_policy(mut self, policy: Policy) -> Self {
        self.policy = policy;
        self
    }

    /// Output sample rate.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Output channel layout.
    pub fn layout(&self) -> ChannelLayout {
        self.layout
    }

    /// Decodes the samples from the centre of the previous block to the centre of the
    /// current block. The first packet after construction or reset primes the overlap.
    /// Replaces `out`; a refusal leaves `samples_per_channel == 0`.
    ///
    /// # Errors
    ///
    /// Refuses an invalid audio packet or a storage charge the pool cannot cover.
    pub fn decode(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<(), DecodeError> {
        self.decode_packet(au, out).map(drop)
    }

    fn decode_packet(
        &mut self,
        au: &[u8],
        out: &mut AudioFrame,
    ) -> Result<Concealment, DecodeError> {
        let r = &mut LsbReader::new(au);
        let mode = self.read_mode(r).inspect_err(|_| out.clear())?;
        let block = mode.block;
        let half = self.blocksizes[block] / 2;
        let Decoder {
            setup,
            spectra,
            floors,
            scratch,
            ..
        } = self;
        let mapping = &setup.mappings[usize::from(mode.mapping)];
        let floors_read = decode_floors(setup, mapping, r, floors);
        if r.overrun() && self.policy == Policy::Specification {
            for floor in floors.iter_mut() {
                *floor = ChannelFloor::Unused;
            }
            self.synthesize(block, out).inspect_err(|_| out.clear())?;
            return Ok(Concealment::INPUT_TRUNCATED);
        }
        floors_read.inspect_err(|_| out.clear())?;
        // Spectral lines past `coded` are zero in every channel until the transform.
        let residue_start = *r;
        let mut coded = decode_residues::<true>(setup, mapping, r, half, floors, spectra, scratch);
        let exhausted = r.overrun();
        if exhausted && self.policy == Policy::Specification {
            // Replay only an exhausted residue to remove vectors decoded from implied bits.
            // Checking every partition for exhaustion adds 1.542687% instructions on stereo.
            coded = decode_exhausted_residues(
                setup,
                mapping,
                residue_start,
                half,
                floors,
                spectra,
                scratch,
            );
        }
        for step in mapping.coupling.iter().rev() {
            let channels = [usize::from(step.magnitude), usize::from(step.angle)];
            let Some([magnitude, angle]) = spectra.disjoint_mut(channels) else {
                out.clear();
                return Err(DecodeError::Invalid("coupling channels"));
            };
            let (magnitude, angle) = (&mut magnitude[..coded], &mut angle[..coded]);
            match self.policy {
                Policy::Specification => decouple::<false>(magnitude, angle),
                Policy::Reference => decouple::<true>(magnitude, angle),
            }
        }
        apply_floors(setup, mapping, block, floors, spectra, coded);
        self.synthesize(block, out).inspect_err(|_| out.clear())?;
        Ok(if exhausted {
            Concealment::INPUT_TRUNCATED
        } else {
            Concealment::default()
        })
    }

    /// Clears the overlap after a discontinuity. The next packet primes it again.
    pub fn reset(&mut self) {
        self.previous = None;
    }

    /// Packet type, mode and window flags (section 4.3.1). The window shape follows from
    /// the sizes of this and the previous block, so the flags are read and not used.
    fn read_mode(&self, r: &mut LsbReader<'_>) -> Result<Mode, DecodeError> {
        if r.bit() {
            return Err(DecodeError::Invalid("not an audio packet"));
        }
        let modes = &self.setup.modes;
        let number = r.read(ilog(modes.len() as u32 - 1)) as usize;
        let mode = *modes
            .get(number)
            .ok_or(DecodeError::Invalid("mode number"))?;
        if mode.block == Block::Long {
            r.read(2);
        }
        if r.overrun() {
            return Err(DecodeError::Invalid("truncated audio packet"));
        }
        Ok(mode)
    }

    /// Inverse MDCT and overlap-add of every channel into `out` (sections 4.3.7, 4.3.8).
    fn synthesize(&mut self, block: Block, out: &mut AudioFrame) -> Result<(), DecodeError> {
        let half = self.blocksizes[block] / 2;
        let quarter = half / 2;
        let len = self
            .previous
            .map_or(0, |previous| self.blocksizes[previous] / 4 + quarter);
        out.try_resize(self.layout.channels(), len, &mut self.output)?;
        out.layout = self.layout;
        out.sample_rate = self.sample_rate;
        out.samples_per_channel = len;
        out.sample_format = SampleFormat::Float;
        let imdct = &mut self.imdct[block];
        let dct = &mut self.dct[..half];
        for ((spectrum, saved), (floor, &plane)) in self
            .spectra
            .channels_mut()
            .zip(self.overlap.channels_mut())
            .zip(self.floors.iter().zip(&self.planes))
        {
            let lapped = self.previous.map(|previous| {
                let len = self.blocksizes[previous] / 4;
                (&saved[..len], self.slopes.between(previous, block))
            });
            let out = &mut out.planes[usize::from(plane)];
            if matches!(floor, ChannelFloor::Unused) {
                if let Some((previous, slope)) = lapped {
                    fade_out(previous, slope, out);
                }
                saved[..quarter].fill(0.0);
            } else {
                imdct.dct4(&spectrum[..half], dct);
                if let Some((previous, slope)) = lapped {
                    overlap_add(previous, dct, slope, out);
                }
                fold(dct, &mut saved[..quarter]);
            }
        }
        self.previous = Some(block);
        Ok(())
    }
}

fn header_error(error: Error, truncated: &'static str) -> DecodeError {
    match error {
        Error::Invalid(detail) => DecodeError::Invalid(detail),
        Error::Unsupported(detail) => DecodeError::Unsupported(detail),
        Error::Truncated => DecodeError::Invalid(truncated),
        error => error.into(),
    }
}

/// Floor decode of every channel (section 4.3.2).
fn decode_floors(
    setup: &Setup,
    mapping: &Mapping,
    r: &mut LsbReader<'_>,
    floors: &mut [ChannelFloor],
) -> Result<(), DecodeError> {
    for (floor, &submap) in floors.iter_mut().zip(mapping.mux.iter()) {
        let number = mapping.submaps[usize::from(submap)].floor;
        *floor = match &setup.floors[usize::from(number)] {
            Floor::Lsp(lsp) => {
                let mut coefficients = [0.0; floor0::MAX_ORDER];
                match lsp.decode(r, &setup.codebooks, &mut coefficients)? {
                    Some(amplitude) => ChannelFloor::Lsp {
                        amplitude,
                        coefficients,
                    },
                    None => ChannelFloor::Unused,
                }
            }
            Floor::Linear(linear) => {
                let mut points = [0; floor1::MAX_POINTS];
                if linear.decode(r, &setup.codebooks, &mut points) {
                    ChannelFloor::Linear(points)
                } else {
                    ChannelFloor::Unused
                }
            }
        };
    }
    Ok(())
}

/// Residue decode by submap (sections 4.3.3, 4.3.4): a channel's residue is coded if
/// its floor is used or it is coupled with a channel whose floor is. Returns how many
/// leading spectral lines of any channel may be nonzero.
fn decode_residues<const ZERO_EXTEND: bool>(
    setup: &Setup,
    mapping: &Mapping,
    r: &mut LsbReader<'_>,
    half: usize,
    floors: &[ChannelFloor],
    spectra: &mut Spectra,
    scratch: &mut residue::Scratch,
) -> usize {
    let mut coded = [false; ChannelLayout::CAPACITY];
    for (coded, floor) in coded.iter_mut().zip(floors) {
        *coded = !matches!(floor, ChannelFloor::Unused);
    }
    for step in mapping.coupling.iter() {
        let (m, a) = (usize::from(step.magnitude), usize::from(step.angle));
        if coded[m] || coded[a] {
            coded[m] = true;
            coded[a] = true;
        }
    }
    let mut coded_lines = 0;
    let mut members = [Member::default(); ChannelLayout::CAPACITY];
    for (number, submap) in mapping.submaps.iter().enumerate() {
        let mut count = 0;
        for (channel, _) in mapping
            .mux
            .iter()
            .enumerate()
            .filter(|&(_, &s)| usize::from(s) == number)
        {
            members[count] = Member {
                channel: channel as u8,
                coded: coded[channel],
            };
            count += 1;
        }
        let lines = setup.residues[usize::from(submap.residue)].decode::<ZERO_EXTEND>(
            r,
            &setup.codebooks,
            half,
            &members[..count],
            spectra,
            scratch,
        );
        coded_lines = coded_lines.max(lines);
    }
    coded_lines
}

#[cold]
#[inline(never)]
fn decode_exhausted_residues(
    setup: &Setup,
    mapping: &Mapping,
    mut r: LsbReader<'_>,
    half: usize,
    floors: &[ChannelFloor],
    spectra: &mut Spectra,
    scratch: &mut residue::Scratch,
) -> usize {
    decode_residues::<false>(setup, mapping, &mut r, half, floors, spectra, scratch)
}

/// The dot product of each channel's floor curve and residue (section 4.3.6) over the
/// first `coded` lines; the floor leaves the zero lines after them zero.
fn apply_floors(
    setup: &Setup,
    mapping: &Mapping,
    block: Block,
    floors: &[ChannelFloor],
    spectra: &mut Spectra,
    coded: usize,
) {
    for ((spectrum, floor), &submap) in spectra.channels_mut().zip(floors).zip(mapping.mux.iter()) {
        let spectrum = &mut spectrum[..coded];
        let number = mapping.submaps[usize::from(submap)].floor;
        match (floor, &setup.floors[usize::from(number)]) {
            (
                ChannelFloor::Lsp {
                    amplitude,
                    coefficients,
                },
                Floor::Lsp(lsp),
            ) => {
                lsp.apply(block, *amplitude, coefficients, spectrum);
            }
            (ChannelFloor::Linear(points), Floor::Linear(linear)) => linear.apply(points, spectrum),
            _ => spectrum.fill(0.0),
        }
    }
}

/// FFmpeg's layout for `channels` coded channels and the output plane of each: the
/// Vorbis order mapped to native order up to 8 channels; beyond that, coded order
/// without positions.
fn output_layout(channels: usize) -> Option<(ChannelLayout, [u8; ChannelLayout::CAPACITY])> {
    if let Some(mapped) = vorbis_order(channels).and_then(native_order) {
        return Some(mapped);
    }
    let layout = ChannelLayout::unspecified(channels)?;
    Some((layout, core::array::from_fn(|i| i as u8)))
}

impl AudioDecoder for Decoder {
    type Error = DecodeError;

    fn decode(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<Decoded, DecodeError> {
        Ok(Decoded {
            downmix: None,
            concealment: self.decode_packet(au, out)?,
        })
    }

    fn reset(&mut self) {
        Decoder::reset(self);
    }
}
