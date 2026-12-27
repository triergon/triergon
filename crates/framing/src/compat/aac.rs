//! The output channels FFmpeg's AAC decoder chooses for an AudioSpecificConfig, and
//! whether a decoder with given limits takes the configuration. The specification's
//! reading is [`AacAscFacts::signalled_render_channels`].
//!
//! Reference: FFmpeg git revision `d32b387f` on the 9.0 branch.
use crate::aac::{AacAscFacts, AacAudioSpecificConfig, AacExtensionSignal};
use triergon_core::{Error, Result};

/// Where the channel count of an [`AacDecoderChannelView`] comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AacDecoderChannelReason {
    /// The configuration signals it ([`AacAscFacts::signalled_render_channels`]).
    Signalled,
    /// The core is mono, SBR is signalled present and the record carries no signal
    /// for PS: the decoder outputs two channels.
    SbrMonoDecoderChoice,
}
/// The channels a decoder outputs for a configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AacDecoderChannelView {
    /// Channels the decoder would output for the parsed record.
    pub channels: u16,
    /// Whether the count is signalled or follows the mono SBR decoder rule.
    pub reason: AacDecoderChannelReason,
}
/// What a decoder accepts, for [`decoder_configuration_view`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AacDecoderConfigPolicy {
    /// Whether a core sampling frequency coded as a 24-bit value
    /// (`samplingFrequencyIndex` 15) is accepted.
    pub allow_explicit_core_frequency: bool,
    /// Most output channels accepted. Zero is refused as [`Error::Invalid`].
    pub maximum_channels: u16,
}
/// Why a configuration is outside an [`AacDecoderConfigPolicy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AacDecoderConfigRefusal {
    /// The core sampling frequency is coded as a 24-bit value and the policy does
    /// not accept that.
    ExplicitFrequency,
    /// The decoder would output more channels than the policy accepts.
    Channels {
        /// Channels the decoder would output ([`decoder_channel_view`]).
        declared: u16,
        /// The policy's `maximum_channels`.
        maximum: u16,
    },
}
/// Whether a configuration is within an [`AacDecoderConfigPolicy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AacDecoderConfigDecision {
    /// The policy accepts the coded core frequency and derived channel count.
    Eligible(AacDecoderChannelView),
    /// The first policy rule that fails, with frequency checked before channels.
    Refused(AacDecoderConfigRefusal),
}
/// Decides whether `config` is within `policy`: first its core frequency coding,
/// then the channel count of [`decoder_channel_view`].
///
/// The decision applies the caller's statement of what a decoder supports to the
/// parsed fields. It does not validate the record's syntax and does not promise
/// that a decoder opens or decodes the audio.
///
/// Fails when `policy.maximum_channels` is zero.
pub fn decoder_configuration_view(
    config: &AacAudioSpecificConfig,
    policy: AacDecoderConfigPolicy,
) -> Result<AacDecoderConfigDecision> {
    if policy.maximum_channels == 0 {
        return Err(Error::Invalid("zero AAC decoder channel policy"));
    }
    let f = config.facts();
    if !policy.allow_explicit_core_frequency && f.core_frequency.explicit_hz.is_some() {
        return Ok(AacDecoderConfigDecision::Refused(
            AacDecoderConfigRefusal::ExplicitFrequency,
        ));
    }
    let channels = decoder_channel_view(f);
    if channels.channels > policy.maximum_channels {
        return Ok(AacDecoderConfigDecision::Refused(
            AacDecoderConfigRefusal::Channels {
                declared: channels.channels,
                maximum: policy.maximum_channels,
            },
        ));
    }
    Ok(AacDecoderConfigDecision::Eligible(channels))
}
/// The channels a decoder outputs for `f`: two for a mono core with SBR signalled
/// present and no signal for PS, otherwise
/// [`AacAscFacts::signalled_render_channels`].
///
/// This is the decoder's choice, taken only when the caller asks for it; it changes
/// nothing the record signals. PS coded as absent is a signal, unlike PS not coded:
/// such a configuration stays mono.
pub fn decoder_channel_view(f: AacAscFacts) -> AacDecoderChannelView {
    if f.core_channels == 1 && f.sbr.is_present() && matches!(f.ps, AacExtensionSignal::Unsignalled)
    {
        AacDecoderChannelView {
            channels: 2,
            reason: AacDecoderChannelReason::SbrMonoDecoderChoice,
        }
    } else {
        AacDecoderChannelView {
            channels: f.signalled_render_channels(),
            reason: AacDecoderChannelReason::Signalled,
        }
    }
}
