//! Syncframe header probing (syncinfo plus the leading bsi fields) used for framing.

use crate::error::{DecodeError, Feature};
use triergon_bitstream::BitReader;
use triergon_bitstream::crc::Crc16A52;

/// Bit position immediately after the leading header fields of each syntax.
pub(crate) const EAC3_BSI: usize = 45;

/// Nominal bit rates in kbit/s per frmsizecod/2 (A/52:2018 Table 5.18).
pub(crate) const BITRATE_KBPS: [u16; 19] = [
    32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
];

/// 44.1 kHz words/syncframe for even frmsizecod (A/52:2018 Table 5.18); odd codes add one word.
const WORDS_44K: [u16; 19] = [
    69, 87, 104, 121, 139, 174, 208, 243, 278, 348, 417, 487, 557, 696, 835, 975, 1114, 1253, 1393,
];

/// Sample rates for fscod (A/52:2018 Table 5.6 / Annex E Table E2.2).
pub(crate) const SAMPLE_RATES: [u32; 3] = [48000, 44100, 32000];
/// Reduced sample rates for fscod2 (Annex E Table E2.3).
pub(crate) const SAMPLE_RATES_HALF: [u32; 3] = [24000, 22050, 16000];

/// AC-3 syncframe size in 16-bit words (A/52:2018 Table 5.18).
pub(crate) fn ac3_frame_words(fscod: u8, frmsizecod: u8) -> Option<usize> {
    let idx = (frmsizecod >> 1) as usize;
    if fscod > 2 || idx >= BITRATE_KBPS.len() {
        return None;
    }
    let br = BITRATE_KBPS[idx] as usize;
    Some(match fscod {
        0 => 2 * br,
        1 => WORDS_44K[idx] as usize + (frmsizecod & 1) as usize,
        _ => 3 * br,
    })
}

/// Sample-rate shift of the AC-3 syntax for a bsid: 0 for bsid 0..=8, 1 for bsid 9
/// (half rate), 2 for bsid 10 (quarter rate). See [`Syntax::Ac3`].
pub(crate) fn ac3_rate_shift(bsid: u8) -> u32 {
    bsid.saturating_sub(8) as u32
}

// A/52 section 5.3.2: lfeon and dialnorm follow the optional mix and surround fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum AudioCodingMode {
    DualMono,
    Mono,
    Stereo,
    ThreeFront,
    StereoMonoSurround,
    ThreeFrontMonoSurround,
    StereoSurroundPair,
    ThreeFrontSurroundPair,
}

impl AudioCodingMode {
    pub(crate) fn from_bits(bits: u8) -> Self {
        use AudioCodingMode::{
            DualMono, Mono, Stereo, StereoMonoSurround, StereoSurroundPair, ThreeFront,
            ThreeFrontMonoSurround, ThreeFrontSurroundPair,
        };
        [
            DualMono,
            Mono,
            Stereo,
            ThreeFront,
            StereoMonoSurround,
            ThreeFrontMonoSurround,
            StereoSurroundPair,
            ThreeFrontSurroundPair,
        ][usize::from(bits & 7)]
    }

    pub(crate) fn has_center_mix(self) -> bool {
        self as u8 & 1 != 0 && self != Self::Mono
    }

    pub(crate) fn has_surround(self) -> bool {
        self as u8 & 4 != 0
    }

    pub(crate) fn has_surround_pair(self) -> bool {
        self as u8 >= Self::StereoSurroundPair as u8
    }

    pub(crate) fn has_front_pair(self) -> bool {
        self as u8 >= Self::Stereo as u8
    }

    pub(crate) fn is_multichannel(self) -> bool {
        self as u8 > Self::Stereo as u8
    }

    pub(crate) fn speakers(self) -> &'static [crate::Speaker] {
        use crate::Speaker::{BackCenter, FrontCenter, FrontLeft, FrontRight, SideLeft, SideRight};
        match self {
            Self::DualMono | Self::Stereo => &[FrontLeft, FrontRight],
            Self::Mono => &[FrontCenter],
            Self::ThreeFront => &[FrontLeft, FrontCenter, FrontRight],
            Self::StereoMonoSurround => &[FrontLeft, FrontRight, BackCenter],
            Self::ThreeFrontMonoSurround => &[FrontLeft, FrontCenter, FrontRight, BackCenter],
            Self::StereoSurroundPair => &[FrontLeft, FrontRight, SideLeft, SideRight],
            Self::ThreeFrontSurroundPair => {
                &[FrontLeft, FrontCenter, FrontRight, SideLeft, SideRight]
            }
        }
    }

    #[inline]
    fn lfe_bit(self) -> u32 {
        3 + 2
            * (u32::from(self.has_center_mix())
                + u32::from(self.has_surround())
                + u32::from(self == Self::Stereo))
    }
}

/// AC-3 channel fields of the BSI prefix, interpreted once with the header.
#[derive(Clone, Copy)]
pub(crate) struct Ac3Prefix {
    pub(crate) center_mix: Option<u8>,
    pub(crate) surround_mix: Option<u8>,
    pub(crate) dialnorm: u8,
    pub(crate) end_bit: u8,
}

impl Ac3Prefix {
    fn read(word: u16, mode: AudioCodingMode) -> Self {
        let center = mode.has_center_mix();
        let lfe = mode.lfe_bit();
        Self {
            center_mix: center.then_some((word >> 11) as u8 & 3),
            surround_mix: mode
                .has_surround()
                .then_some((word >> (11 - 2 * u32::from(center))) as u8 & 3),
            dialnorm: (word >> (10 - lfe)) as u8 & 31,
            end_bit: (48 + lfe + 6) as u8,
        }
    }
}

/// BSI leading fields cached with a decoder's syncframe header.
#[derive(Clone, Copy)]
pub(crate) enum BsiPrefix {
    Ac3(Ac3Prefix),
    Eac3(Option<Eac3Prefix>),
}

/// Which syntax a syncframe uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Syntax {
    /// A/52 main-body syntax (bsid 0–8), including the Annex D metadata at bsid 6.
    /// The compatibility policy also decodes bsid 9 and 10 at half and quarter rate.
    Ac3,
    /// A/52 Annex E (bsid 11..=16).
    Eac3,
}

/// E-AC-3 stream type (Annex E Table E2.1); AC-3 frames report `Independent`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamType {
    /// Independent substream (strmtyp 0), or an AC-3 syncframe.
    Independent,
    /// Dependent substream (strmtyp 1), extending the preceding independent substream.
    Dependent,
    /// Independent substream converted from AC-3 (strmtyp 2).
    Converted,
}

impl StreamType {
    pub(crate) fn from_bits(bits: u8) -> Result<Self, DecodeError> {
        match bits {
            0 => Ok(Self::Independent),
            1 => Ok(Self::Dependent),
            2 => Ok(Self::Converted),
            _ => Err(DecodeError::Unsupported(Feature::ReservedStreamType)),
        }
    }
}

/// Leading header fields of one syncframe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameHeader {
    /// Syntax of the syncframe, from its bsid.
    pub syntax: Syntax,
    /// Bit stream identification (0..=16).
    pub bsid: u8,
    /// Total syncframe length in bytes.
    pub frame_bytes: usize,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Sample rate code (0..=2; E-AC-3 3 = reduced rate given by fscod2).
    pub fscod: u8,
    /// Audio blocks (of 256 samples) per syncframe.
    pub num_blocks: usize,
    /// Audio coding mode (A/52 Table 5.8).
    pub acmod: u8,
    /// The syncframe carries an LFE channel.
    pub lfeon: bool,
    /// E-AC-3 stream type; AC-3 syncframes are independent.
    pub stream_type: StreamType,
    /// E-AC-3 substream identification (0..=7); 0 for AC-3.
    pub substream_id: u8,
    /// AC-3 only: frmsizecod.
    pub frmsizecod: u8,
}

impl FrameHeader {
    /// Samples per channel produced by this syncframe.
    pub fn samples(&self) -> usize {
        self.num_blocks * 256
    }

    pub(crate) fn audio_coding_mode(&self) -> AudioCodingMode {
        AudioCodingMode::from_bits(self.acmod)
    }
}

/// Parse the header of the syncframe at the start of `data` (at least 8 bytes needed).
pub fn parse_header(data: &[u8]) -> Result<FrameHeader, DecodeError> {
    syncframe_header(data).map(|(header, _)| header)
}

#[inline]
pub(crate) fn syncframe_header(data: &[u8]) -> Result<(FrameHeader, BsiPrefix), DecodeError> {
    if data.is_empty() {
        return Err(DecodeError::Empty);
    }
    if data.len() < 8 {
        return Err(DecodeError::Truncated {
            needed: 8,
            available: data.len(),
        });
    }
    if data[0] != 0x0B || data[1] != 0x77 {
        return Err(DecodeError::NoSync);
    }
    let bsid = data[5] >> 3;
    if bsid <= 10 {
        let fscod = data[4] >> 6;
        let frmsizecod = data[4] & 0x3f;
        if fscod == 3 {
            return Err(DecodeError::Invalid("reserved fscod"));
        }
        let words = ac3_frame_words(fscod, frmsizecod).ok_or(DecodeError::Invalid("frmsizecod"))?;
        let acmod = data[6] >> 5;
        let w = u16::from_be_bytes([data[6], data[7]]);
        let mode = AudioCodingMode::from_bits(acmod);
        let lfeon = (w >> (15 - mode.lfe_bit())) & 1 != 0;
        return Ok((
            FrameHeader {
                syntax: Syntax::Ac3,
                bsid,
                frame_bytes: words * 2,
                sample_rate: SAMPLE_RATES[fscod as usize] >> ac3_rate_shift(bsid),
                fscod,
                num_blocks: 6,
                acmod,
                lfeon,
                stream_type: StreamType::Independent,
                substream_id: 0,
                frmsizecod,
            },
            BsiPrefix::Ac3(Ac3Prefix::read(w, mode)),
        ));
    }
    if bsid > 16 {
        return Err(DecodeError::Unsupported(Feature::BitstreamId(bsid)));
    }
    let strmtyp = data[2] >> 6;
    let substream_id = (data[2] >> 3) & 7;
    let frmsiz = (((data[2] & 7) as usize) << 8) | data[3] as usize;
    let fscod = data[4] >> 6;
    let code2 = (data[4] >> 4) & 3;
    let (sample_rate, num_blocks) = if fscod == 3 {
        if code2 == 3 {
            return Err(DecodeError::Unsupported(Feature::ReservedSampleRate));
        }
        (SAMPLE_RATES_HALF[code2 as usize], 6)
    } else {
        (SAMPLE_RATES[fscod as usize], [1, 2, 3, 6][code2 as usize])
    };
    let stream_type = StreamType::from_bits(strmtyp)?;
    let acmod = (data[4] >> 1) & 7;
    let lfeon = data[4] & 1 != 0;
    let frame_bytes = (frmsiz + 1) * 2;
    if frame_bytes < 8 {
        return Err(DecodeError::Invalid("frmsiz too small"));
    }
    Ok((
        FrameHeader {
            syntax: Syntax::Eac3,
            bsid,
            frame_bytes,
            sample_rate,
            fscod,
            num_blocks,
            acmod,
            lfeon,
            stream_type,
            substream_id,
            frmsizecod: 0,
        },
        BsiPrefix::Eac3(None),
    ))
}

/// Split the leading access unit off `data`: one AC-3 syncframe, or one E-AC-3
/// independent syncframe together with all following dependent/other-program syncframes
/// up to the next independent substream 0.
/// Returns the AU length in bytes (may exceed `data.len()` for a truncated final frame).
pub fn access_unit_len(data: &[u8]) -> Result<usize, DecodeError> {
    let first = parse_header(data)?;
    let mut len = first.frame_bytes;
    // An AC-3 syncframe acts as independent substream 0 and may be followed by E-AC-3
    // dependent substreams (A/52:2018 Annex E 2.3.1.2).
    while len < data.len() {
        let Ok(h) = parse_header(&data[len..]) else {
            break;
        };
        if h.syntax == Syntax::Eac3 && h.stream_type != StreamType::Dependent && h.substream_id == 0
        {
            break;
        }
        if h.syntax == Syntax::Ac3 {
            break;
        }
        len += h.frame_bytes;
    }
    Ok(len)
}

pub(crate) struct SyncframeCrc {
    pub(crate) crc1_ok: bool,
    pub(crate) crc2_ok: bool,
}

/// Checks both AC-3 CRCs. E-AC-3 reports its single CRC in both fields.
pub(crate) fn check_crc(frame: &[u8], h: &FrameHeader) -> SyncframeCrc {
    let words = frame.len() / 2;
    match h.syntax {
        Syntax::Ac3 => {
            let five8 = (words >> 1) + (words >> 3);
            SyncframeCrc {
                crc1_ok: Crc16A52::of(&frame[2..five8 * 2]) == 0,
                crc2_ok: Crc16A52::of(&frame[2..]) == 0,
            }
        }
        Syntax::Eac3 => {
            let crc2_ok = Crc16A52::of(&frame[2..]) == 0;
            SyncframeCrc {
                crc1_ok: crc2_ok,
                crc2_ok,
            }
        }
    }
}

/// Leading fields reused by the layout and BSI readers of a dependent syncframe.
#[derive(Clone, Copy)]
pub(crate) struct Eac3Prefix {
    pub(crate) dialnorm: u8,
    pub(crate) channel_map: Option<u16>,
    pub(crate) end_bit: u8,
}

/// Reads a dependent substream's prefix from unpadded input.
pub(crate) fn peek_eac3_prefix(frame: &[u8], header: &FrameHeader) -> Eac3Prefix {
    let mut bytes = [0u8; 24];
    let len = frame.len().min(16);
    bytes[..len].copy_from_slice(&frame[..len]);
    let mut reader = BitReader::at(&bytes, EAC3_BSI);
    read_eac3_prefix(&mut reader, header.audio_coding_mode(), header.stream_type)
}

/// Reads dialnorm through the optional dependent channel map (Annex E Table E1.2).
#[inline]
pub(crate) fn read_eac3_prefix(
    r: &mut BitReader<'_>,
    mode: AudioCodingMode,
    stream_type: StreamType,
) -> Eac3Prefix {
    let dialnorm = r.read(5) as u8;
    if r.bit() {
        r.skip(8);
    }
    if mode == AudioCodingMode::DualMono {
        r.skip(5);
        if r.bit() {
            r.skip(8);
        }
    }
    let chanmap = if stream_type == StreamType::Dependent && r.bit() {
        Some(r.read(16) as u16)
    } else {
        None
    };
    Eac3Prefix {
        dialnorm,
        channel_map: chanmap,
        end_bit: r.position() as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_size_table_matches_spot_values() {
        // A/52:2018 Table 5.18 rows.
        assert_eq!(ac3_frame_words(0, 0), Some(64));
        assert_eq!(ac3_frame_words(1, 0), Some(69));
        assert_eq!(ac3_frame_words(1, 1), Some(70));
        assert_eq!(ac3_frame_words(2, 1), Some(96));
        assert_eq!(ac3_frame_words(1, 30), Some(975));
        assert_eq!(ac3_frame_words(1, 31), Some(976));
        assert_eq!(ac3_frame_words(0, 37), Some(1280));
        assert_eq!(ac3_frame_words(1, 37), Some(1394));
        assert_eq!(ac3_frame_words(2, 36), Some(1920));
        assert_eq!(ac3_frame_words(0, 38), None);
        assert_eq!(ac3_frame_words(3, 0), None);
    }

    #[test]
    fn header_rejects_bad_sync_and_short_input() {
        assert_eq!(parse_header(&[]), Err(DecodeError::Empty));
        assert!(matches!(
            parse_header(&[0x0b, 0x77, 0]),
            Err(DecodeError::Truncated { .. })
        ));
        assert_eq!(
            parse_header(&[0x0b, 0x78, 0, 0, 0, 0, 0, 0]),
            Err(DecodeError::NoSync)
        );
        // fscod = 3 is reserved for AC-3.
        assert!(matches!(
            parse_header(&[0x0b, 0x77, 0, 0, 0xc0, 0x40, 0, 0]),
            Err(DecodeError::Invalid(_))
        ));
        // frmsizecod 38 does not exist.
        assert!(matches!(
            parse_header(&[0x0b, 0x77, 0, 0, 38, 0x40, 0, 0]),
            Err(DecodeError::Invalid(_))
        ));
        // bsid 17.
        assert_eq!(
            parse_header(&[0x0b, 0x77, 0, 0, 0, 17 << 3, 0, 0]),
            Err(DecodeError::Unsupported(Feature::BitstreamId(17)))
        );
    }

    #[test]
    fn ac3_header_lfe_position_depends_on_acmod() {
        // acmod 7 (3/2): cmixlev + surmixlev precede lfeon.
        // byte6 = acmod(3)=111, cmix(2)=00, surmix(2)=00, lfeon=1 -> 1110_0001
        let h = parse_header(&[0x0b, 0x77, 0, 0, 0x1c, 0x40, 0xe1, 0]).unwrap();
        assert_eq!((h.acmod, h.lfeon, h.frame_bytes), (7, true, 1536));
        // acmod 2: dsurmod precedes lfeon. byte6 = 010 00 1xx
        let h = parse_header(&[0x0b, 0x77, 0, 0, 0x1c, 0x40, 0x44, 0]).unwrap();
        assert_eq!((h.acmod, h.lfeon), (2, true));
    }
}
