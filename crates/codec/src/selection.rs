//! Software decoder selection from a neutral container codec identifier.

use triergon_core::{Error, container::CodecId};

pub use triergon_framing::nal::Codec as VideoCodec;

macro_rules! audio_codecs {
    ($($(#[$doc:meta])* $variant:ident),+ $(,)?) => {
        /// An audio codec with a software decoder.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum AudioCodec {
            $($(#[$doc])* $variant),+
        }

        impl From<AudioCodec> for CodecId {
            fn from(codec: AudioCodec) -> Self {
                match codec {
                    $(AudioCodec::$variant => Self::$variant),+
                }
            }
        }

        impl TryFrom<CodecId> for AudioCodec {
            type Error = Error;

            fn try_from(codec: CodecId) -> Result<Self, Error> {
                match codec {
                    $(CodecId::$variant => Ok(Self::$variant),)+
                    _ => Err(Error::Unsupported("track codec")),
                }
            }
        }
    };
}

audio_codecs! {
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
