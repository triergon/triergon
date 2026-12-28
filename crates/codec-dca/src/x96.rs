//! Core-embedded X96 frequency extension, DTS_BCCORE_X96 (ETSI TS 102 114 clause 6.2.4:
//! Tables 6-1, 6-4, 6-8, 6-9, 6-10).

use core::ops::Range;

use crate::DecodeError;
use crate::books;
use crate::header::SELECTOR_WIDTHS;
use crate::subframe::{
    HIST, Joint, Prediction, SubBuf, SubframeParams, adpcm, check_subsubframe_sync, read_hf_vq,
    read_indices, read_scale, sat24, write_samples,
};
use crate::tables::{STEP_LOSSLESS, STEP_LOSSY};
use triergon_bitstream::CachedBitReader as BitReader;

/// SYNC96 (Table 6-1).
pub(crate) const X96_SYNC: u32 = 0x1D95_F262;
pub(crate) const MAX_CH: usize = 5;

/// X96 coding parameters of one channel.
#[derive(Clone, Copy, Default)]
struct X96Channel {
    end_band: usize,
    joint_source: Option<usize>,
    scale_book: u8,
    allocation_book: u8,
    /// SEL96 by ABITS96 - 2 (ABITS96 2..=11).
    sample_books: [u8; 10],
}

/// X96 channel set header (Table 6-4, DTS_BCCORE_X96 form).
pub(crate) struct X96Header {
    count: usize,
    highres: bool,
    first_band: usize,
    channels: [X96Channel; MAX_CH],
}

impl X96Header {
    /// The coding parameters of every channel with its coded bands.
    fn channels(&self) -> impl Iterator<Item = (&X96Channel, Range<usize>)> {
        self.channels[..self.count]
            .iter()
            .map(|channel| (channel, self.first_band..channel.end_band))
    }

    /// Parses the frame header (after SYNC96) and the single channel set header.
    /// `Ok(None)`: the extension must be ignored (REVNO 0 or above 8; Table 6-2), and the
    /// core decodes at its own rate, as FFmpeg does.
    pub(crate) fn parse(
        br: &mut BitReader<'_>,
        count: usize,
        crc_present: bool,
    ) -> Result<Option<Self>, DecodeError> {
        let _fsize96 = br.read(12);
        let revno = br.read(4);
        if revno == 0 || revno > 8 {
            return Ok(None);
        }
        if count > MAX_CH {
            return Err(DecodeError::Unsupported("X96 with more than 5 channels"));
        }
        let highres = br.bit();
        let first_band = if revno < 8 {
            let v = br.read(5) as usize;
            if v > 27 {
                return Err(DecodeError::Invalid("X96 nSBS96"));
            }
            v
        } else {
            32
        };
        let mut header = X96Header {
            count,
            highres,
            first_band,
            channels: [X96Channel::default(); MAX_CH],
        };
        let channels = &mut header.channels[..count];
        for channel in &mut *channels {
            channel.end_band = br.read(6) as usize + 1;
            if channel.end_band < 32 {
                return Err(DecodeError::Invalid("X96 SBE96 below 31"));
            }
        }
        for (ch, channel) in channels.iter_mut().enumerate() {
            channel.joint_source = (br.read(3) as usize).checked_sub(1);
            if channel.joint_source.is_some_and(|source| source >= ch) {
                return Err(DecodeError::Invalid("X96 JOINX96 source channel"));
            }
        }
        for channel in &mut *channels {
            channel.scale_book = br.read(3) as u8;
            if channel.scale_book > 5 {
                return Err(DecodeError::Invalid("X96 SHUFF96"));
            }
        }
        for channel in &mut *channels {
            channel.allocation_book = br.read(3) as u8;
        }
        let classes = if highres { 10 } else { 6 };
        for (class, &width) in SELECTOR_WIDTHS[..classes].iter().enumerate() {
            for channel in &mut *channels {
                channel.sample_books[class] = br.read(width) as u8;
            }
        }
        if crc_present {
            let _ahcrc96 = br.read(16);
        }
        Ok(Some(header))
    }
}

/// Side information of one channel's subframe (Table 6-9).
#[derive(Debug)]
pub(crate) struct X96Side {
    prediction: Prediction<64>,
    allocation: [u8; 64],
    scale: [f32; 64],
    joint: Joint<64>,
}

impl X96Side {
    pub(crate) const NEW: Self = Self {
        prediction: Prediction::NEW,
        allocation: [0; 64],
        scale: [0.0; 64],
        joint: Joint::NEW,
    };
}

/// The side information of every channel the extension may carry.
pub(crate) type X96SetSide = [X96Side; MAX_CH];

/// A repeatable uniform source for zero-bit bands (Table 6-10).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Noise(u32);

impl Noise {
    pub(crate) const INITIAL: Self = Self(0x2545_f491);

    fn sample(&mut self) -> f32 {
        let mut bits = self.0;
        bits ^= bits << 13;
        bits ^= bits >> 17;
        bits ^= bits << 5;
        self.0 = bits;
        (bits >> 8) as f32 * (1.0 / 16_777_216.0) - 0.5
    }

    #[inline(never)]
    fn fill_zero_bit_bands(
        &mut self,
        h: &X96Header,
        side: &[X96Side],
        buf: &mut SubBuf,
        span: Range<usize>,
    ) {
        for (ch, ((_, bands), side)) in h.channels().zip(side).enumerate() {
            for band in bands {
                if side.allocation[band] == 0 {
                    for sample in &mut buf.row_mut(ch, band)[span.clone()] {
                        *sample = sat24(self.sample() * side.scale[band]);
                    }
                }
            }
        }
    }
}

/// Decodes one X96 subframe (residual subband samples of bands 0..64) into `buf` rows
/// `ch`, samples `t0 .. t0 + nssc * 8`.
pub(crate) fn decode_subframe(
    br: &mut BitReader<'_>,
    h: &X96Header,
    side: &mut X96SetSide,
    p: &SubframeParams,
    buf: &mut SubBuf,
    t0: usize,
    noise: Option<&mut Noise>,
) -> Result<(), DecodeError> {
    let side = &mut side[..h.count];
    let span = HIST + t0..HIST + t0 + p.nssc * 8;
    read_side_information(br, h, side, p)?;
    read_audio_arrays(br, h, side, p, buf, span.clone())?;
    if let Some(noise) = noise {
        noise.fill_zero_bit_bands(h, side, buf, span.clone());
    }
    // Inverse ADPCM over the subframe.
    for (ch, ((_, bands), side)) in h.channels().zip(&*side).enumerate() {
        for band in bands {
            if let Some(vector) = side.prediction.vector(band) {
                adpcm(buf.row_mut(ch, band), span.clone(), vector);
            }
        }
    }
    for (ch, ((channel, _), side)) in h.channels().zip(&*side).enumerate() {
        if let Some(source) = channel.joint_source {
            let bands = channel.end_band..h.channels[source].end_band;
            side.joint.apply(buf, source, ch, bands, span.clone());
        }
    }
    Ok(())
}

/// Reads X96 side information (Table 6-9).
#[inline(always)]
fn read_side_information(
    br: &mut BitReader<'_>,
    h: &X96Header,
    side: &mut [X96Side],
    p: &SubframeParams,
) -> Result<(), DecodeError> {
    let maxabits = if h.highres { 15 } else { 7 };
    for ((_, bands), side) in h.channels().zip(&mut *side) {
        side.prediction.read_flags(br, bands);
    }
    for ((_, bands), side) in h.channels().zip(&mut *side) {
        side.prediction.read_vectors(br, bands);
    }
    let books = if h.highres {
        &books::ABITS96_BOOKS_HI
    } else {
        &books::ABITS96_BOOKS_LO
    };
    for ((channel, bands), side) in h.channels().zip(&mut *side) {
        let book = books.get(usize::from(channel.allocation_book));
        let mut sum = 0i32;
        for allocation in &mut side.allocation[bands] {
            let v = if let Some(book) = book {
                sum += book.decode(br);
                sum
            } else {
                br.read(if h.highres { 4 } else { 3 }) as i32
            };
            if v < 0 || v > maxabits {
                return Err(DecodeError::Invalid("X96 ABITS96"));
            }
            *allocation = v as u8;
        }
    }
    for ((channel, bands), side) in h.channels().zip(&mut *side) {
        let mut sum = 0i32;
        for scale in &mut side.scale[bands] {
            *scale = read_scale::<true>(br, channel.scale_book, &mut sum)?;
        }
    }
    for ((channel, _), side) in h.channels().zip(&mut *side) {
        if channel.joint_source.is_some() {
            side.joint.read_book::<true>(br)?;
        }
    }
    for ((channel, _), side) in h.channels().zip(side) {
        if let Some(source) = channel.joint_source {
            let bands = channel.end_band..h.channels[source].end_band;
            side.joint.read_scales::<true>(br, bands)?;
        }
    }
    if p.crc_present {
        let _sicrc96 = br.read(16);
    }
    if br.overrun() {
        return Err(DecodeError::Invalid("X96 side information past frame end"));
    }

    Ok(())
}

/// Reads the extension audio data arrays (Table 6-10).
#[inline(always)]
fn read_audio_arrays(
    br: &mut BitReader<'_>,
    h: &X96Header,
    side: &[X96Side],
    p: &SubframeParams,
    buf: &mut SubBuf,
    span: Range<usize>,
) -> Result<(), DecodeError> {
    // Uncoded bands start at zero. VQ and scalar codes overwrite their full span.
    for (ch, ((_, coded), side)) in h.channels().zip(side).enumerate() {
        for band in 0..64 {
            let allocation = if coded.contains(&band) {
                side.allocation[band]
            } else {
                0
            };
            if allocation < 2 {
                let samples = &mut buf.row_mut(ch, band)[span.clone()];
                if allocation == 0 {
                    samples.fill(0.0);
                } else {
                    // One 10-bit high-frequency VQ index per 16 samples.
                    for chunk in samples.chunks_mut(16) {
                        read_hf_vq(br, side.scale[band], chunk);
                    }
                }
            }
        }
    }
    let steps: &[u32; 27] = if p.lossless {
        &STEP_LOSSLESS
    } else {
        &STEP_LOSSY
    };
    for ssf in 0..p.nssc {
        for (ch, ((channel, bands), side)) in h.channels().zip(side).enumerate() {
            for band in bands {
                // The core quantizer classes start at ABITS96 = 2.
                let Some(class @ 1..) = usize::from(side.allocation[band]).checked_sub(1) else {
                    continue;
                };
                let mut q = [0i32; 8];
                let sel = channel.sample_books.get(class - 1).copied().unwrap_or(0);
                read_indices::<true>(br, class as u32, sel.into(), &mut q)?;
                let scale = steps[class] as f32 * (1.0 / 4_194_304.0) * side.scale[band];
                let base = span.start + ssf * 8;
                write_samples(&mut buf.row_mut(ch, band)[base..base + 8], q, scale);
            }
        }
        check_subsubframe_sync::<true>(br, p, ssf)?;
    }
    if br.overrun() {
        return Err(DecodeError::Invalid("X96 audio data past frame end"));
    }
    Ok(())
}
