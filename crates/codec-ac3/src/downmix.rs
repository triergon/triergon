//! Linear downmix gains derived from transmitted mix level codes.

use crate::DownmixCodes;
use crate::compat::ffmpeg::Policy;
use crate::header::AudioCodingMode;
use triergon_codec::{DownmixLevels, SurroundEncoding};

/// Preferred stereo downmix (dmixmod, Annex D Table D2.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DownmixType {
    /// Not indicated.
    Unknown,
    /// Lo/Ro (left-only/right-only) stereo.
    LoRo,
    /// Lt/Rt (left-total/right-total) matrix-surround stereo.
    LtRt,
    /// Dolby Pro Logic II.
    DplII,
}

/// Linear gains for the stereo downmixes of a multichannel frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DownmixInfo {
    /// Stereo downmix the stream prefers.
    pub preferred_downmix_type: DownmixType,
    /// Lo/Ro center mix level.
    pub center_mix_level: f64,
    /// Lt/Rt center mix level.
    pub center_mix_level_ltrt: f64,
    /// Lo/Ro surround mix level.
    pub surround_mix_level: f64,
    /// Lt/Rt surround mix level.
    pub surround_mix_level_ltrt: f64,
    /// LFE mix level (0 when the stream disables LFE mixing).
    pub lfe_mix_level: f64,
}

impl DownmixInfo {
    /// The stream’s preferred stereo downmix, using Lo/Ro when it has no preference.
    pub fn levels(&self) -> DownmixLevels {
        let (center, surround, encoding) = match self.preferred_downmix_type {
            DownmixType::LtRt => (
                self.center_mix_level_ltrt,
                self.surround_mix_level_ltrt,
                SurroundEncoding::Dolby,
            ),
            DownmixType::DplII => (
                self.center_mix_level_ltrt,
                self.surround_mix_level_ltrt,
                SurroundEncoding::ProLogicII,
            ),
            _ => (
                self.center_mix_level,
                self.surround_mix_level,
                SurroundEncoding::None,
            ),
        };
        DownmixLevels {
            center: center as f32,
            surround: surround as f32,
            lfe: self.lfe_mix_level as f32,
            encoding,
        }
    }
}

/// Annex D Tables D2.3-D2.6 gains for the 3-bit mix level codes (+3 dB .. -6 dB, -inf),
/// i.e. powers of 2^(1/4); FFmpeg 9.0.2 also uses this table for the reserved
/// surround codes 0..2.
const MIX_GAINS: [f64; 8] = [
    core::f64::consts::SQRT_2,
    1.189_207_115_002_721,
    1.0,
    0.840_896_415_253_714_5,
    core::f64::consts::FRAC_1_SQRT_2,
    0.594_603_557_501_360_5,
    0.5,
    0.0,
];

/// Derives linear downmix gains from one syncframe's metadata.
pub(crate) fn downmix_info(
    policy: Policy,
    eac3: bool,
    mode: AudioCodingMode,
    c: &DownmixCodes,
) -> Option<DownmixInfo> {
    if !mode.is_multichannel() {
        return None;
    }
    let g = |code: u8| MIX_GAINS[(code & 7) as usize];
    if !eac3 && (policy == Policy::Reference || c.dmixmod.is_none()) {
        // Tables 5.9 / 5.10 (reserved codes as the intermediate -4.5 / -6 dB values);
        // absent fields default to -4.5 dB / -6 dB. Lt/Rt levels are not carried by the
        // main-body syntax (FFmpeg ignores the Annex D xbsi1 fields) and report -3 dB.
        let clev = match c.cmixlev {
            Some(0) => g(4),
            Some(2) => g(6),
            _ => g(5),
        };
        let slev = match c.surmixlev {
            Some(0) => g(4),
            Some(2) => g(7),
            _ => g(6),
        };
        return Some(DownmixInfo {
            preferred_downmix_type: DownmixType::Unknown,
            center_mix_level: clev,
            center_mix_level_ltrt: g(4),
            surround_mix_level: slev,
            surround_mix_level_ltrt: g(4),
            lfe_mix_level: 0.0,
        });
    }
    let pref = match c.dmixmod {
        Some(1) => DownmixType::LtRt,
        Some(2) => DownmixType::LoRo,
        Some(3) if policy == Policy::Reference => DownmixType::DplII,
        _ => DownmixType::Unknown,
    };
    let surround = |code: u8| {
        if policy == Policy::Specification && code < 3 {
            g(3)
        } else {
            g(code)
        }
    };
    Some(DownmixInfo {
        preferred_downmix_type: pref,
        center_mix_level: g(c.lorocmixlev.unwrap_or(5)),
        center_mix_level_ltrt: g(c.ltrtcmixlev.unwrap_or(0)),
        surround_mix_level: c.lorosurmixlev.map_or_else(|| g(6), surround),
        surround_mix_level_ltrt: c.ltrtsurmixlev.map_or_else(|| g(0), surround),
        // Annex E 2.3.1.11: LFE mix level (dB) = 10 - lfemixlevcod; absent = disabled.
        lfe_mix_level: match c.lfemixlevcod {
            Some(code) => 10f64.powf((10.0 - code as f64) / 20.0),
            None => 0.0,
        },
    })
}
