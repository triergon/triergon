//! Core frame header (ETSI TS 102 114 clause 5.4.2, Table 5-1) and the primary audio
//! coding header shared by the core and the XCh channel set (Tables 5-21 and 6-18).

use crate::DecodeError;
use triergon_bitstream::CachedBitReader as BitReader;

/// Core sampling frequencies, Table 5-5 (0 = invalid).
const SFREQ_HZ: [u32; 16] = [
    0, 8000, 16000, 32000, 0, 0, 11025, 22050, 44100, 0, 0, 12000, 24000, 48000, 0, 0,
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ArrangementMode {
    #[default]
    Mono,
    DualMono,
    Stereo,
    SumDifference,
    TotalStereo,
    ThreeFront,
    StereoBackCenter,
    ThreeFrontBackCenter,
    StereoSurroundPair,
    ThreeFrontSurroundPair,
    Unsupported,
}

impl ArrangementMode {
    fn from_bits(bits: u8) -> Self {
        use ArrangementMode::{
            DualMono, Mono, Stereo, StereoBackCenter, StereoSurroundPair, SumDifference,
            ThreeFront, ThreeFrontBackCenter, ThreeFrontSurroundPair, TotalStereo, Unsupported,
        };
        [
            Mono,
            DualMono,
            Stereo,
            SumDifference,
            TotalStereo,
            ThreeFront,
            StereoBackCenter,
            ThreeFrontBackCenter,
            StereoSurroundPair,
            ThreeFrontSurroundPair,
            Unsupported,
        ][usize::from(bits.min(10))]
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum LfeInterpolation {
    #[default]
    Off,
    By128,
    By64,
    Reserved,
}

impl LfeInterpolation {
    fn from_bits(bits: u8) -> Self {
        [Self::Off, Self::By128, Self::By64, Self::Reserved][usize::from(bits & 3)]
    }

    pub(crate) fn decimated_per_subsubframe(self) -> usize {
        2 * self as usize
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ExtensionAudio {
    Xch = 0,
    X96 = 2,
    Xxch = 6,
    Other,
    #[default]
    Absent,
}

impl ExtensionAudio {
    fn from_bits(bits: u8) -> Self {
        match bits {
            0 => Self::Xch,
            2 => Self::X96,
            6 => Self::Xxch,
            _ => Self::Other,
        }
    }
}

/// Decoded core frame header fields (Table 5-1).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FrameHeader {
    pub deficit_samples_minus_one: u8,
    pub crc_present: bool,
    /// NBLKS + 1: number of 32-sample blocks (= subband samples per band).
    pub blocks: usize,
    /// FSIZE + 1 bytes.
    pub frame_bytes: usize,
    pub audio_mode: ArrangementMode,
    pub sample_rate: u32,
    pub rate: u8,
    pub dynamic_range_present: bool,
    pub timestamp_present: bool,
    pub auxiliary_data_present: bool,
    pub extension_type: ExtensionAudio,
    pub sync_each_subsubframe: bool,
    pub lfe_mode: LfeInterpolation,
    pub predictor_history: bool,
    pub perfect_reconstruction: bool,
    pub front_sum_difference: bool,
    pub surround_sum_difference: bool,
}

impl FrameHeader {
    pub(crate) fn parse(br: &mut BitReader<'_>) -> Result<Self, DecodeError> {
        if br.read(32) != 0x7FFE_8001 {
            return Err(DecodeError::Invalid("core sync word"));
        }
        // FTYPE: termination frames decode like normal ones.
        let _ftype = br.bit();
        let mut h = FrameHeader {
            deficit_samples_minus_one: br.read(5) as u8,
            crc_present: br.bit(),
            blocks: br.read(7) as usize + 1,
            frame_bytes: br.read(14) as usize + 1,
            audio_mode: ArrangementMode::from_bits(br.read(6) as u8),
            ..Default::default()
        };
        let sfreq = br.read(4) as usize;
        h.sample_rate = SFREQ_HZ[sfreq];
        h.rate = br.read(5) as u8;
        let _fixed = br.bit();
        h.dynamic_range_present = br.bit();
        h.timestamp_present = br.bit();
        h.auxiliary_data_present = br.bit();
        let _hdcd = br.bit();
        let extension = ExtensionAudio::from_bits(br.read(3) as u8);
        if br.bit() {
            h.extension_type = extension;
        }
        h.sync_each_subsubframe = br.bit();
        h.lfe_mode = LfeInterpolation::from_bits(br.read(2) as u8);
        h.predictor_history = br.bit();
        if h.crc_present {
            let _hcrc = br.read(16);
        }
        h.perfect_reconstruction = br.bit();
        let _vernum = br.read(4);
        let _chist = br.read(2);
        let _pcmr = br.read(3);
        h.front_sum_difference = br.bit();
        h.surround_sum_difference = br.bit();
        let _dialnorm = br.read(4);

        if h.sample_rate == 0 {
            return Err(DecodeError::Invalid("core sampling frequency"));
        }
        if h.blocks < 6 {
            return Err(DecodeError::Invalid("NBLKS below 5"));
        }
        if h.frame_bytes < 96 {
            return Err(DecodeError::Invalid("FSIZE below 95"));
        }
        if h.lfe_mode == LfeInterpolation::Reserved {
            return Err(DecodeError::Invalid("LFF = 3"));
        }
        Ok(h)
    }
}

/// Maximum primary channels carried by one channel set.
pub(crate) const MAX_SET_CH: usize = 8;

/// Primary audio coding header of a channel set (Table 5-21 / 6-18).
#[derive(Clone, Copy)]
pub(crate) struct SetHeader {
    pub channels: usize,
    pub coded_bands: [u8; MAX_SET_CH],
    pub first_vq_band: [u8; MAX_SET_CH],
    pub joint_sources: [u8; MAX_SET_CH],
    pub transition_books: [u8; MAX_SET_CH],
    pub scale_books: [u8; MAX_SET_CH],
    pub allocation_books: [u8; MAX_SET_CH],
    /// SEL by ABITS-1 (ABITS 1..=10).
    pub sample_books: [[u8; 10]; MAX_SET_CH],
    /// Scale factor adjustment by ABITS-1 (Table 5-27).
    pub scale_adjustments: [[f32; 10]; MAX_SET_CH],
}

/// Table 5-27.
const ADJ_TABLE: [f32; 4] = [1.0, 1.125, 1.25, 1.4375];

impl SetHeader {
    /// Parse from PCHS onwards (`SUBFS` is read by the caller for the core).
    pub(crate) fn parse(br: &mut BitReader<'_>, crc_present: bool) -> Result<Self, DecodeError> {
        let channels = br.read(3) as usize + 1;
        let mut h = SetHeader {
            channels,
            coded_bands: [0; MAX_SET_CH],
            first_vq_band: [0; MAX_SET_CH],
            joint_sources: [0; MAX_SET_CH],
            transition_books: [0; MAX_SET_CH],
            scale_books: [0; MAX_SET_CH],
            allocation_books: [0; MAX_SET_CH],
            sample_books: [[0; 10]; MAX_SET_CH],
            scale_adjustments: [[1.0; 10]; MAX_SET_CH],
        };
        for ch in 0..channels {
            h.coded_bands[ch] = br.read(5) as u8 + 2;
            if h.coded_bands[ch] > 32 {
                return Err(DecodeError::Invalid("SUBS above 32 subbands"));
            }
        }
        for ch in 0..channels {
            h.first_vq_band[ch] = br.read(5) as u8 + 1;
        }
        for ch in 0..channels {
            h.joint_sources[ch] = br.read(3) as u8;
        }
        for ch in 0..channels {
            h.transition_books[ch] = br.read(2) as u8;
        }
        for ch in 0..channels {
            h.scale_books[ch] = br.read(3) as u8;
            if h.scale_books[ch] == 7 {
                return Err(DecodeError::Invalid("SHUFF = 7"));
            }
        }
        for ch in 0..channels {
            h.allocation_books[ch] = br.read(3) as u8;
            if h.allocation_books[ch] == 7 {
                return Err(DecodeError::Invalid("BHUFF = 7"));
            }
        }
        read_quantizer_selectors(br, &mut h.sample_books[..channels], SELECTOR_WIDTHS.len());
        for (n, width) in SELECTOR_WIDTHS.into_iter().enumerate() {
            let limit = (1 << width) - 1;
            for ch in 0..channels {
                if h.sample_books[ch][n] < limit {
                    h.scale_adjustments[ch][n] = ADJ_TABLE[br.read(2) as usize];
                }
            }
        }
        if crc_present {
            let _ahcrc = br.read(16);
        }
        Ok(h)
    }
}

// Number of selector bits for the first ten quantizer classes (Tables 5-22 and 6-6).
const SELECTOR_WIDTHS: [u32; 10] = [1, 2, 2, 2, 2, 3, 3, 3, 3, 3];

pub(crate) fn read_quantizer_selectors(
    br: &mut BitReader<'_>,
    channels: &mut [[u8; 10]],
    count: usize,
) {
    for (n, &width) in SELECTOR_WIDTHS[..count].iter().enumerate() {
        for channel in &mut *channels {
            channel[n] = br.read(width) as u8;
        }
    }
}
