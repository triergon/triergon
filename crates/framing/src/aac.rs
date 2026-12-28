//! AAC: the AudioSpecificConfig and ADTS.
//!
//! | Need | Entry points |
//! |---|---|
//! | AudioSpecificConfig | [`AacAscParser`], [`AacAudioSpecificConfig`], [`AacAscFacts`] |
//! | The same record at its declared and its physical length | [`AacAscScopeParser`] |
//! | ADTS header | [`inspect_adts_header`], [`AacAdtsHeader`] |
//! | ADTS frames of a complete buffer or a stream | [`AacAdtsParser`], [`AacAdtsStreamReader`], [`AacAdtsCarrierReader`] |
//! | Raw access units wrapped in ADTS | [`AacAdtsParameters`], [`AacAdtsWriter`] |

mod adts;
mod config;
mod config_views;
mod program;

pub use adts::{
    AacAdtsCarrier, AacAdtsCarrierBoundary, AacAdtsCarrierLimits, AacAdtsCarrierReader,
    AacAdtsFrame, AacAdtsHeader, AacAdtsOutput, AacAdtsParameters, AacAdtsParser,
    AacAdtsStreamLimits, AacAdtsStreamReader, AacAdtsWriter, find_adts_frame, inspect_adts_header,
    parse_adts_header,
};
pub use config::{
    AacAscFacts, AacAscParser, AacAudioSpecificConfig, AacBitRange, AacConfigLimits,
    AacExtensionSignal, AacFrequency, AacGaSpecific, AacObjectType, AacPceElement,
    AacPceElementKind, AacPceFacts, AacProgramConfig, AacSource, fixed_channel_count,
    indexed_frequency,
};
pub use config_views::{AacAscScopeOutcome, AacAscScopeParser, AacAscScopeViews};
pub use program::AacProgramElement;
