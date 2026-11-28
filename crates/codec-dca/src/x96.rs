//! Core-embedded X96 frequency extension, DTS_BCCORE_X96 (ETSI TS 102 114 clause 6.2.4:
//! Tables 6-1, 6-4, 6-8, 6-9, 6-10).

use crate::DecodeError;
use crate::bits::BitReader;
use crate::books;
use crate::subframe::{
    HIST, SubBuf, SubframeParams, adpcm, joint_copy, read_indices, read_prediction, sat24,
};
use crate::tables::{JOINT_SCALE, SCALE_6BIT, STEP_LOSSLESS, STEP_LOSSY};
use crate::vq::HF_VQ;

/// SYNC96 (Table 6-1).
pub(crate) const X96_SYNC: u32 = 0x1D95_F262;
const MAX_CH: usize = 5;

/// X96 channel set header (Table 6-4, DTS_BCCORE_X96 form).
pub(crate) struct X96Header {
    pub nch: usize,
    pub highres: bool,
    pub sbs: usize,
    pub sbe: [usize; MAX_CH],
    pub joinx: [u8; MAX_CH],
    pub shuff: [u8; MAX_CH],
    pub bhuff: [u8; MAX_CH],
    /// SEL96 by ABITS96 - 2 (ABITS96 2..=11).
    pub sel: [[u8; 10]; MAX_CH],
}

impl X96Header {
    /// Parse the frame header (after SYNC96) and the single channel set header.
    /// `Ok(None)`: the extension must be ignored (REVNO 0 or above 8; Table 6-2), and the
    /// core decodes at its own rate, as FFmpeg does.
    pub(crate) fn parse(
        br: &mut BitReader<'_>,
        nch: usize,
        crc_present: bool,
    ) -> Result<Option<Self>, DecodeError> {
        let _fsize96 = br.read(12);
        let revno = br.read(4);
        if revno == 0 || revno > 8 {
            return Ok(None);
        }
        if nch > MAX_CH {
            return Err(DecodeError::Unsupported("X96 with more than 5 channels"));
        }
        let highres = br.bit();
        let sbs = if revno < 8 {
            let v = br.read(5) as usize;
            if v > 27 {
                return Err(DecodeError::Invalid("X96 nSBS96"));
            }
            v
        } else {
            32
        };
        let mut h = X96Header {
            nch,
            highres,
            sbs,
            sbe: [0; MAX_CH],
            joinx: [0; MAX_CH],
            shuff: [0; MAX_CH],
            bhuff: [0; MAX_CH],
            sel: [[0; 10]; MAX_CH],
        };
        for ch in 0..nch {
            h.sbe[ch] = br.read(6) as usize + 1;
            if h.sbe[ch] < 32 {
                return Err(DecodeError::Invalid("X96 SBE96 below 31"));
            }
        }
        for ch in 0..nch {
            h.joinx[ch] = br.read(3) as u8;
            let j = h.joinx[ch] as usize;
            if j > ch {
                return Err(DecodeError::Invalid("X96 JOINX96 source channel"));
            }
        }
        for ch in 0..nch {
            h.shuff[ch] = br.read(3) as u8;
            if h.shuff[ch] > 5 {
                return Err(DecodeError::Invalid("X96 SHUFF96"));
            }
        }
        for ch in 0..nch {
            h.bhuff[ch] = br.read(3) as u8;
        }
        // SEL96: ABITS96 2 -> 1 bit, 3..=6 -> 2 bits, 7 -> 3 bits, 8..=11 (high res) -> 3 bits.
        let count = if highres { 10 } else { 6 };
        for n in 0..count {
            let w = match n {
                0 => 1,
                1..=4 => 2,
                _ => 3,
            };
            for ch in 0..nch {
                h.sel[ch][n] = br.read(w) as u8;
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
    pmode: [[bool; 64]; MAX_CH],
    pvq: [[u16; 64]; MAX_CH],
    abits: [[u8; 64]; MAX_CH],
    scale: [[f32; 64]; MAX_CH],
    jscale: [[f32; 64]; MAX_CH],
}

impl X96Side {
    pub(crate) fn new() -> Self {
        Self {
            pmode: [[false; 64]; MAX_CH],
            pvq: [[0; 64]; MAX_CH],
            abits: [[0; 64]; MAX_CH],
            scale: [[0.0; 64]; MAX_CH],
            jscale: [[0.0; 64]; MAX_CH],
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
        for ch in 0..h.nch {
            for band in h.sbs..h.sbe[ch] {
                if side.abits[ch][band] == 0 {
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
    let nch = h.nch;
    if let Some(noise) = noise {
        noise.fill_zero_bit_bands(h, side, buf, HIST + t0..HIST + t0 + nsamp);
    }
    // Inverse ADPCM over the subframe.
    for ch in 0..nch {
        for n in h.sbs..h.sbe[ch] {
            if side.pmode[ch][n] {
                adpcm(
                    buf.row_mut(ch, n),
                    HIST + t0..HIST + t0 + nsamp,
                    side.pvq[ch][n],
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
    let nch = h.nch;
    let maxabits = if h.highres { 15 } else { 7 };
    read_prediction(
        br,
        &mut side.pmode[..nch],
        &mut side.pvq[..nch],
        h.sbs,
        |ch| h.sbe[ch],
    );
    for ch in 0..nch {
        side.abits[ch] = [0; 64];
        let sel = h.bhuff[ch] as usize;
        let mut sum = 0i32;
        for n in h.sbs..h.sbe[ch] {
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
            side.abits[ch][n] = v as u8;
        }
    }
    for ch in 0..nch {
        side.scale[ch] = [0.0; 64];
        let shuff = h.shuff[ch];
        let mut sum = 0i32;
        for n in h.sbs..h.sbe[ch] {
            if shuff < 5 {
                sum += br.huff(books::SCALE_BOOKS[shuff as usize]);
            } else {
                sum = br.read(6) as i32;
            }
            if !(0..63).contains(&sum) {
                return Err(DecodeError::Invalid("X96 scale factor index"));
            }
            side.scale[ch][n] = SCALE_6BIT[sum as usize] as f32;
        }
    }
    let mut join_shuff = [0u8; MAX_CH];
    for ch in 0..nch {
        if h.joinx[ch] > 0 {
            join_shuff[ch] = br.read(3) as u8;
        }
    }
    for ch in 0..nch {
        if h.joinx[ch] > 0 {
            let src = h.joinx[ch] as usize - 1;
            let js = join_shuff[ch];
            for n in h.sbe[ch]..h.sbe[src] {
                let v = if js < 5 {
                    br.huff(books::SCALE_BOOKS[js as usize])
                } else {
                    br.read(6) as i32
                } + 64;
                if !(0..=128).contains(&v) {
                    return Err(DecodeError::Invalid("X96 joint scale index"));
                }
                side.jscale[ch][n] = JOINT_SCALE[v as usize];
            }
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
    side: &X96Side,
    p: &SubframeParams,
    buf: &mut SubBuf,
    t0: usize,
) -> Result<(), DecodeError> {
    let nch = h.nch;
    let nssc = p.nssc;
    let nsamp = nssc * 8;
    // Clear the subframe span of every band.
    for ch in 0..nch {
        for b in 0..64 {
            let row = buf.row_mut(ch, b);
            row[HIST + t0..HIST + t0 + nsamp].fill(0.0);
        }
    }
    // High-frequency VQ (ABITS96 = 1): one 10-bit index per 16 samples; elements 0..16.
    for ch in 0..nch {
        for n in h.sbs..h.sbe[ch] {
            if side.abits[ch][n] == 1 {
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
        for ch in 0..nch {
            for n in h.sbs..h.sbe[ch] {
                let a96 = u32::from(side.abits[ch][n]);
                if a96 < 2 {
                    continue;
                }
                let a = a96 - 1; // core quantizer group
                let mut q = [0i32; 8];
                let sel = if a96 <= 11 {
                    u32::from(h.sel[ch][a96 as usize - 2])
                } else {
                    0
                };
                read_indices(br, a, sel, &mut q, "X96 codebook", "X96 block code")?;
                let scale = steps[a as usize] as f32 * (1.0 / 4_194_304.0) * side.scale[ch][n];
                let row = buf.row_mut(ch, n);
                let base = HIST + t0 + ssf * 8;
                for m in 0..8 {
                    row[base + m] = sat24(q[m] as f32 * scale);
                }
            }
        }
        if (ssf == nssc - 1 || p.sync_each_subsubframe) && br.read(16) != 0xFFFF {
            return Err(DecodeError::Invalid("X96 DSYNC"));
        }
    }
    if br.overrun() {
        return Err(DecodeError::Invalid("X96 audio data past frame end"));
    }
    Ok(())
}

#[inline(always)]
fn apply_joint(h: &X96Header, side: &X96Side, buf: &mut SubBuf, t0: usize, nsamp: usize) {
    let nch = h.nch;
    for ch in 0..nch {
        if h.joinx[ch] > 0 {
            let src = h.joinx[ch] as usize - 1;
            for n in h.sbe[ch]..h.sbe[src] {
                joint_copy(buf, src, ch, n, side.jscale[ch][n], t0, nsamp);
            }
        }
    }
}
