//! Core-embedded X96 frequency extension, DTS_BCCORE_X96 (ETSI TS 102 114 clause 6.2.4:
//! Tables 6-1, 6-4, 6-8, 6-9, 6-10).

use crate::DecodeError;
use crate::bits::BitReader;
use crate::books;
use crate::subframe::{
    HIST, SubBuf, SubframeParams, adpcm, check_subsubframe_sync, joint_copy, read_indices,
    read_joint_information, read_prediction, sat24,
};
use crate::tables::{SCALE_6BIT, STEP_LOSSLESS, STEP_LOSSY};
use crate::vq::HF_VQ;

/// SYNC96 (Table 6-1).
pub(crate) const X96_SYNC: u32 = 0x1D95_F262;
const MAX_CH: usize = 5;

/// X96 channel set header (Table 6-4, DTS_BCCORE_X96 form).
pub(crate) struct X96Header {
    pub channels: usize,
    pub highres: bool,
    pub first_band: usize,
    pub end_bands: [usize; MAX_CH],
    pub joint_sources: [u8; MAX_CH],
    pub scale_books: [u8; MAX_CH],
    pub allocation_books: [u8; MAX_CH],
    /// SEL96 by ABITS96 - 2 (ABITS96 2..=11).
    pub sample_books: [[u8; 10]; MAX_CH],
}

impl X96Header {
    /// Parse the frame header (after SYNC96) and the single channel set header.
    /// `Ok(None)`: the extension must be ignored (REVNO 0 or above 8; Table 6-2), and the
    /// core decodes at its own rate, as FFmpeg does.
    pub(crate) fn parse(
        br: &mut BitReader<'_>,
        channels: usize,
        crc_present: bool,
    ) -> Result<Option<Self>, DecodeError> {
        let _fsize96 = br.read(12);
        let revno = br.read(4);
        if revno == 0 || revno > 8 {
            return Ok(None);
        }
        if channels > MAX_CH {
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
        let mut h = X96Header {
            channels,
            highres,
            first_band,
            end_bands: [0; MAX_CH],
            joint_sources: [0; MAX_CH],
            scale_books: [0; MAX_CH],
            allocation_books: [0; MAX_CH],
            sample_books: [[0; 10]; MAX_CH],
        };
        for ch in 0..channels {
            h.end_bands[ch] = br.read(6) as usize + 1;
            if h.end_bands[ch] < 32 {
                return Err(DecodeError::Invalid("X96 SBE96 below 31"));
            }
        }
        for ch in 0..channels {
            h.joint_sources[ch] = br.read(3) as u8;
            let j = h.joint_sources[ch] as usize;
            if j > ch {
                return Err(DecodeError::Invalid("X96 JOINX96 source channel"));
            }
        }
        for ch in 0..channels {
            h.scale_books[ch] = br.read(3) as u8;
            if h.scale_books[ch] > 5 {
                return Err(DecodeError::Invalid("X96 SHUFF96"));
            }
        }
        for ch in 0..channels {
            h.allocation_books[ch] = br.read(3) as u8;
        }
        // SEL96: ABITS96 2 -> 1 bit, 3..=6 -> 2 bits, 7 -> 3 bits, 8..=11 (high res) -> 3 bits.
        let count = if highres { 10 } else { 6 };
        for n in 0..count {
            let w = match n {
                0 => 1,
                1..=4 => 2,
                _ => 3,
            };
            for ch in 0..channels {
                h.sample_books[ch][n] = br.read(w) as u8;
            }
        }
        if crc_present {
            let _ahcrc96 = br.read(16);
        }
        Ok(Some(h))
    }
}

#[derive(Debug)]
pub(crate) struct X96Side {
    prediction: [[bool; 64]; MAX_CH],
    predictors: [[u16; 64]; MAX_CH],
    allocation: [[u8; 64]; MAX_CH],
    scale: [[f32; 64]; MAX_CH],
    joint_scale: [[f32; 64]; MAX_CH],
}

impl X96Side {
    pub(crate) fn new() -> Self {
        Self {
            prediction: [[false; 64]; MAX_CH],
            predictors: [[0; 64]; MAX_CH],
            allocation: [[0; 64]; MAX_CH],
            scale: [[0.0; 64]; MAX_CH],
            joint_scale: [[0.0; 64]; MAX_CH],
        }
    }
}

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
        side: &X96Side,
        buf: &mut SubBuf,
        span: core::ops::Range<usize>,
    ) {
        for ch in 0..h.channels {
            for band in h.first_band..h.end_bands[ch] {
                if side.allocation[ch][band] == 0 {
                    let scale = side.scale[ch][band];
                    for sample in &mut buf.row_mut(ch, band)[span.clone()] {
                        *sample = sat24(self.sample() * scale);
                    }
                }
            }
        }
    }
}

/// Decode one X96 subframe (residual subband samples of bands 0..64) into `buf`
/// rows `ch`, samples `t0 .. t0 + nssc * 8`.
pub(crate) fn decode_subframe(
    br: &mut BitReader<'_>,
    h: &X96Header,
    side: &mut X96Side,
    p: &SubframeParams,
    buf: &mut SubBuf,
    t0: usize,
    noise: Option<&mut Noise>,
) -> Result<(), DecodeError> {
    read_side_information(br, h, side, p)?;
    read_audio_arrays(br, h, side, p, buf, t0)?;
    let nsamp = p.nssc * 8;
    let channels = h.channels;
    if let Some(noise) = noise {
        noise.fill_zero_bit_bands(h, side, buf, HIST + t0..HIST + t0 + nsamp);
    }
    // Inverse ADPCM over the subframe.
    for ch in 0..channels {
        for n in h.first_band..h.end_bands[ch] {
            if side.prediction[ch][n] {
                adpcm(
                    buf.row_mut(ch, n),
                    HIST + t0..HIST + t0 + nsamp,
                    side.predictors[ch][n],
                );
            }
        }
    }
    apply_joint(h, side, buf, t0, nsamp);
    Ok(())
}

/// Reads X96 side information (Table 6-9).
#[inline(always)]
fn read_side_information(
    br: &mut BitReader<'_>,
    h: &X96Header,
    side: &mut X96Side,
    p: &SubframeParams,
) -> Result<(), DecodeError> {
    let channels = h.channels;
    let maxabits = if h.highres { 15 } else { 7 };
    read_prediction(
        br,
        &mut side.prediction[..channels],
        &mut side.predictors[..channels],
        h.first_band,
        |ch| h.end_bands[ch],
    );
    for ch in 0..channels {
        side.allocation[ch] = [0; 64];
        let sel = h.allocation_books[ch] as usize;
        let mut sum = 0i32;
        for n in h.first_band..h.end_bands[ch] {
            let v = if sel < 7 {
                let book = if h.highres {
                    books::ABITS96_BOOKS_HI[sel]
                } else {
                    books::ABITS96_BOOKS_LO[sel]
                };
                sum += br.huff(book);
                sum
            } else if h.highres {
                br.read(4) as i32
            } else {
                br.read(3) as i32
            };
            if v < 0 || v > maxabits {
                return Err(DecodeError::Invalid("X96 ABITS96"));
            }
            side.allocation[ch][n] = v as u8;
        }
    }
    for ch in 0..channels {
        side.scale[ch] = [0.0; 64];
        let scale_book = h.scale_books[ch];
        let mut sum = 0i32;
        for n in h.first_band..h.end_bands[ch] {
            if scale_book < 5 {
                sum += br.huff(books::SCALE_BOOKS[scale_book as usize]);
            } else {
                sum = br.read(6) as i32;
            }
            if !(0..63).contains(&sum) {
                return Err(DecodeError::Invalid("X96 scale factor index"));
            }
            side.scale[ch][n] = SCALE_6BIT[sum as usize] as f32;
        }
    }
    read_joint_information::<64, true>(
        br,
        &h.joint_sources[..channels],
        &mut side.joint_scale,
        |ch| h.end_bands[ch],
        |src| h.end_bands[src],
    )?;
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
    side: &X96Side,
    p: &SubframeParams,
    buf: &mut SubBuf,
    t0: usize,
) -> Result<(), DecodeError> {
    let channels = h.channels;
    let nssc = p.nssc;
    let nsamp = nssc * 8;
    // Clear the subframe span of every band.
    for ch in 0..channels {
        for b in 0..64 {
            let row = buf.row_mut(ch, b);
            row[HIST + t0..HIST + t0 + nsamp].fill(0.0);
        }
    }
    // High-frequency VQ (ABITS96 = 1): one 10-bit index per 16 samples; elements 0..16.
    for ch in 0..channels {
        for n in h.first_band..h.end_bands[ch] {
            if side.allocation[ch][n] == 1 {
                let s = side.scale[ch][n] * (1.0 / 16.0);
                let row = buf.row_mut(ch, n);
                let mut m = 0;
                while m < nsamp {
                    let idx = br.read(10) as usize;
                    let cnt = (nsamp - m).min(16);
                    for k in 0..cnt {
                        row[HIST + t0 + m + k] = sat24(s * f32::from(HF_VQ[idx][k]));
                    }
                    m += 16;
                }
            }
        }
    }
    let steps: &[u32; 27] = if p.lossless {
        &STEP_LOSSLESS
    } else {
        &STEP_LOSSY
    };
    for ssf in 0..nssc {
        for ch in 0..channels {
            for n in h.first_band..h.end_bands[ch] {
                let a96 = u32::from(side.allocation[ch][n]);
                if a96 < 2 {
                    continue;
                }
                let a = a96 - 1; // core quantizer group
                let mut q = [0i32; 8];
                let sel = if a96 <= 11 {
                    u32::from(h.sample_books[ch][a96 as usize - 2])
                } else {
                    0
                };
                read_indices::<true>(br, a, sel, &mut q)?;
                let scale = steps[a as usize] as f32 * (1.0 / 4_194_304.0) * side.scale[ch][n];
                let row = buf.row_mut(ch, n);
                let base = HIST + t0 + ssf * 8;
                for m in 0..8 {
                    row[base + m] = sat24(q[m] as f32 * scale);
                }
            }
        }
        check_subsubframe_sync::<true>(br, p, ssf)?;
    }
    if br.overrun() {
        return Err(DecodeError::Invalid("X96 audio data past frame end"));
    }
    Ok(())
}

#[inline(always)]
fn apply_joint(h: &X96Header, side: &X96Side, buf: &mut SubBuf, t0: usize, nsamp: usize) {
    let channels = h.channels;
    for ch in 0..channels {
        if h.joint_sources[ch] > 0 {
            let src = h.joint_sources[ch] as usize - 1;
            for n in h.end_bands[ch]..h.end_bands[src] {
                joint_copy(buf, src, ch, n, side.joint_scale[ch][n], t0, nsamp);
            }
        }
    }
}
