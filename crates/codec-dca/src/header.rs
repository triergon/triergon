//! Core frame header (ETSI TS 102 114 clause 5.4.2, Table 5-1) and the primary audio
//! coding header shared by the core and the XCh channel set (Tables 5-21 and 6-18).

use crate::{DecodeError, Speaker};
use triergon_bitstream::CachedBitReader as BitReader;

/// Core sampling frequencies, Table 5-5 (0 = invalid).
const SFREQ_HZ: [u32; 16] = [
    0, 8000, 16000, 32000, 0, 0, 11025, 22050, 44100, 0, 0, 12000, 24000, 48000, 0, 0,
];

/// Channel arrangements of up to five coded channels (AMODE 0 to 9, Table 5-4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArrangementMode {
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
}

impl ArrangementMode {
    fn from_bits(bits: u32) -> Option<Self> {
        Some(match bits {
            0 => Self::Mono,
            1 => Self::DualMono,
            2 => Self::Stereo,
            3 => Self::SumDifference,
            4 => Self::TotalStereo,
            5 => Self::ThreeFront,
            6 => Self::StereoBackCenter,
            7 => Self::ThreeFrontBackCenter,
            8 => Self::StereoSurroundPair,
            9 => Self::ThreeFrontSurroundPair,
            _ => return None,
        })
    }

    /// The speaker of each coded channel.
    pub(crate) fn speakers(self) -> &'static [Speaker] {
        use Speaker::{BackCenter, FrontCenter, FrontLeft, FrontRight, SideLeft, SideRight};
        match self {
            Self::Mono => &[FrontCenter],
            Self::DualMono | Self::Stereo | Self::SumDifference | Self::TotalStereo => {
                &[FrontLeft, FrontRight]
            }
            Self::ThreeFront => &[FrontCenter, FrontLeft, FrontRight],
            Self::StereoBackCenter => &[FrontLeft, FrontRight, BackCenter],
            Self::ThreeFrontBackCenter => &[FrontCenter, FrontLeft, FrontRight, BackCenter],
            Self::StereoSurroundPair => &[FrontLeft, FrontRight, SideLeft, SideRight],
            Self::ThreeFrontSurroundPair => {
                &[FrontCenter, FrontLeft, FrontRight, SideLeft, SideRight]
            }
        }
    }

    /// Coded channels of the front left and right pair.
    pub(crate) fn front_pair(self) -> Option<(usize, usize)> {
        match self {
            Self::Mono | Self::DualMono => None,
            Self::Stereo
            | Self::SumDifference
            | Self::TotalStereo
            | Self::StereoBackCenter
            | Self::StereoSurroundPair => Some((0, 1)),
            Self::ThreeFront | Self::ThreeFrontBackCenter | Self::ThreeFrontSurroundPair => {
                Some((1, 2))
            }
        }
    }

    /// Coded channels of the surround left and right pair.
    pub(crate) fn surround_pair(self) -> Option<(usize, usize)> {
        match self {
            Self::StereoSurroundPair => Some((2, 3)),
            Self::ThreeFrontSurroundPair => Some((3, 4)),
            _ => None,
        }
    }
}

/// Interpolation factor of the decimated LFE samples (LFF).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LfeRate {
    By128,
    By64,
}

impl LfeRate {
    pub(crate) fn factor(self) -> usize {
        match self {
            Self::By128 => 128,
            Self::By64 => 64,
        }
    }

    /// Decimated samples in one subsubframe of 8 blocks of 32 samples.
    pub(crate) fn decimated_per_subsubframe(self) -> usize {
        match self {
            Self::By128 => 2,
            Self::By64 => 4,
        }
    }
}

/// The extension a core frame announces (EXT_AUDIO_ID, with EXT_AUDIO set).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ExtensionAudio {
    Xch,
    X96,
    Xxch,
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
    /// SHORT is not 31: the frame holds fewer samples than its blocks.
    pub deficit_samples: bool,
    pub crc_present: bool,
    /// NBLKS + 1: number of 32-sample blocks (= subband samples per band).
    pub blocks: usize,
    /// FSIZE + 1 bytes.
    pub frame_bytes: usize,
    /// `None` for AMODE 10 and above, user-defined or more than five channels.
    pub audio_mode: Option<ArrangementMode>,
    pub sample_rate: u32,
    /// RATE signals lossless coding, which selects the finer step sizes.
    pub lossless: bool,
    pub dynamic_range_present: bool,
    pub timestamp_present: bool,
    pub auxiliary_data_present: bool,
    pub extension_type: ExtensionAudio,
    pub sync_each_subsubframe: bool,
    pub lfe_rate: Option<LfeRate>,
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
            deficit_samples: br.read(5) != 31,
            crc_present: br.bit(),
            blocks: br.read(7) as usize + 1,
            frame_bytes: br.read(14) as usize + 1,
            audio_mode: ArrangementMode::from_bits(br.read(6)),
            ..Default::default()
        };
        let sfreq = br.read(4) as usize;
        h.sample_rate = SFREQ_HZ[sfreq];
        h.lossless = br.read(5) == 31;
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
        let lff = br.read(2);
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
        h.lfe_rate = match lff {
            0 => None,
            1 => Some(LfeRate::By128),
            2 => Some(LfeRate::By64),
            _ => return Err(DecodeError::Invalid("LFF = 3")),
        };
        Ok(h)
    }
}

/// Maximum primary channels carried by one channel set.
pub(crate) const MAX_SET_CH: usize = 8;

/// Coding parameters of one channel of a set.
#[derive(Clone, Copy, Default)]
pub(crate) struct ChannelHeader {
    /// End of the coded subbands (SUBS), at most 32.
    pub end_band: usize,
    /// First vector-quantized subband (VQSUB), at most 32.
    pub first_vq_band: usize,
    /// Slot that supplies the subbands from `end_band` up (JOINX).
    pub joint_source: Option<usize>,
    pub transition_book: u8,
    pub scale_book: u8,
    pub allocation_book: u8,
    /// SEL by ABITS-1 (ABITS 1..=10).
    pub sample_books: [u8; 10],
    /// Scale factor adjustment by ABITS-1 (Table 5-27).
    pub scale_adjustments: [f32; 10],
}

/// Primary audio coding header of a channel set (Table 5-21 / 6-18).
pub(crate) struct SetHeader {
    pub count: usize,
    channels: [ChannelHeader; MAX_SET_CH],
}

/// Table 5-27.
const ADJ_TABLE: [f32; 4] = [1.0, 1.125, 1.25, 1.4375];

impl SetHeader {
    pub(crate) fn channels(&self) -> &[ChannelHeader] {
        &self.channels[..self.count]
    }

    /// Parses from PCHS onwards (`SUBFS` is read by the caller for the core). Every field
    /// is sent for all channels before the next.
    pub(crate) fn parse(br: &mut BitReader<'_>, crc_present: bool) -> Result<Self, DecodeError> {
        let count = br.read(3) as usize + 1;
        let mut set = SetHeader {
            count,
            channels: [ChannelHeader::default(); MAX_SET_CH],
        };
        let channels = &mut set.channels[..count];
        for channel in &mut *channels {
            channel.end_band = br.read(5) as usize + 2;
            if channel.end_band > 32 {
                return Err(DecodeError::Invalid("SUBS above 32 subbands"));
            }
        }
        for channel in &mut *channels {
            channel.first_vq_band = br.read(5) as usize + 1;
        }
        for channel in &mut *channels {
            channel.joint_source = (br.read(3) as usize).checked_sub(1);
        }
        for channel in &mut *channels {
            channel.transition_book = br.read(2) as u8;
        }
        for channel in &mut *channels {
            channel.scale_book = br.read(3) as u8;
            if channel.scale_book == 7 {
                return Err(DecodeError::Invalid("SHUFF = 7"));
            }
        }
        for channel in &mut *channels {
            channel.allocation_book = br.read(3) as u8;
            if channel.allocation_book == 7 {
                return Err(DecodeError::Invalid("BHUFF = 7"));
            }
        }
        for (class, width) in SELECTOR_WIDTHS.into_iter().enumerate() {
            for channel in &mut *channels {
                channel.sample_books[class] = br.read(width) as u8;
            }
        }
        for (class, width) in SELECTOR_WIDTHS.into_iter().enumerate() {
            let limit = (1 << width) - 1;
            for channel in &mut *channels {
                channel.scale_adjustments[class] = if channel.sample_books[class] < limit {
                    ADJ_TABLE[br.read(2) as usize]
                } else {
                    1.0
                };
            }
        }
        if crc_present {
            let _ahcrc = br.read(16);
        }
        Ok(set)
    }
}

/// Selector bits of the first ten quantizer classes (Tables 5-22 and 6-6).
pub(crate) const SELECTOR_WIDTHS: [u32; 10] = [1, 2, 2, 2, 2, 3, 3, 3, 3, 3];
