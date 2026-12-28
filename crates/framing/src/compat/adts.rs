//! ADTS packet boundaries from FFmpeg's AAC parser at revision `d32b387f`.

use crate::aac::{
    AacAdtsCarrierLimits, AacAdtsCarrierReader, AacAdtsStreamLimits, AacAdtsStreamReader,
};
use triergon_core::{Budget, Result, SourceCapabilities, SourceId};

/// A reader of `source` whose units follow the packets of FFmpeg's AAC parser.
/// Bytes before a header found by scanning become a unit of their own
/// ([`FollowingEnvelope`](crate::aac::AacAdtsCarrierBoundary::FollowingEnvelope)) once the seven bytes of
/// that header are read; a reader made by [`AacAdtsCarrierReader::new`] keeps them in one
/// unit with the header's frame. A header whose `layer` is not 0 also
/// delimits a unit ([`ParserLengthCandidate`](crate::aac::AacAdtsCarrierBoundary::ParserLengthCandidate)): the
/// unit keeps [`triergon_core::Error::Invalid`] as its diagnostic, and its syntax is not
/// validated.
///
/// Fails when a limit is zero.
pub fn for_parser_packets(
    pool: &Budget,
    source: SourceId,
    capabilities: SourceCapabilities,
    limits: AacAdtsCarrierLimits,
) -> Result<AacAdtsCarrierReader> {
    Ok(AacAdtsCarrierReader {
        inner: AacAdtsStreamReader::new_parser_packets(
            pool,
            source,
            capabilities,
            AacAdtsStreamLimits {
                maximum_frame_bytes: limits.maximum_packet_bytes,
                maximum_frames: limits.maximum_packets,
                maximum_input_window: limits.maximum_input_window,
            },
        )?,
    })
}
