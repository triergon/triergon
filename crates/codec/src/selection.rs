//! Software decoder selection from a neutral container codec identifier.

use triergon_core::{Error, container::CodecId};

/// A video codec with a software decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    /// H.264 / AVC.
    H264,
    /// H.265 / HEVC.
    Hevc,
}

/// An audio codec with a software decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioCodec {
    /// AC-3 (Dolby Digital).
    Ac3,
    /// E-AC-3 (Dolby Digital Plus).
    Eac3,
    /// AAC.
    Aac,
    /// DTS (the core substream).
    Dts,
    /// FLAC.
    Flac,
    /// Opus.
    Opus,
    /// Vorbis.
    Vorbis,
    /// MPEG-1/2 audio Layer I, II or III.
    MpegAudio,
}

impl TryFrom<CodecId> for VideoCodec {
    type Error = Error;

    fn try_from(codec: CodecId) -> Result<Self, Error> {
        match codec {
            CodecId::H264 => Ok(Self::H264),
            CodecId::Hevc => Ok(Self::Hevc),
            _ => Err(Error::Unsupported("track codec")),
        }
    }
}

impl TryFrom<CodecId> for AudioCodec {
    type Error = Error;

    fn try_from(codec: CodecId) -> Result<Self, Error> {
        Ok(match codec {
            CodecId::Ac3 => Self::Ac3,
            CodecId::Eac3 => Self::Eac3,
            CodecId::Aac => Self::Aac,
            CodecId::Dts => Self::Dts,
            CodecId::Flac => Self::Flac,
            CodecId::Opus => Self::Opus,
            CodecId::Vorbis => Self::Vorbis,
            CodecId::MpegAudio => Self::MpegAudio,
            _ => return Err(Error::Unsupported("track codec")),
        })
    }
}
