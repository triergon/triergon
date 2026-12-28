//! DTS: core frame headers and frames, declared frame extents, header
//! inspection field by field, and the 14-bit and little-endian word packings.
//!
//! | Need | Entry points |
//! |---|---|
//! | Header of a core frame | [`probe_core_header`], [`DtsCoreHeader`] |
//! | Core frames of an aligned stream | [`DtsCoreFrameReader`] |
//! | Declared core and extension substream sizes | [`probe_frame_extent`], [`probe_extension_substream_extent`] |
//! | Every header field with its source bits | [`DtsHeaderInspector`], [`inspect_header_bits`] |
//! | Packed records as canonical bytes | [`DtsPackedPayloadJob`], [`DtsPacking`] |
//! | Frames of a packed stream | [`DtsPackedFrameReader`], [`DtsFraming`] |

use triergon_core::SourceId;

mod core_frame;
mod extent;
mod inspect;
mod inspector;
mod packed;
mod packed_frames;
mod packing;
pub(crate) mod reader;

pub use core_frame::{
    DtsCoreFrame, DtsCoreFrameFacts, DtsCoreFrameLimits, DtsCoreFrameReader, DtsCoreHeader,
    probe_core_header,
};
pub use extent::{
    DtsExtensionSubstreamExtent, DtsFrameExtent, DtsFrameExtentLimits,
    probe_extension_substream_extent, probe_frame_extent,
};
pub use inspect::{
    DtsCoreField, DtsInspectionIssues, DtsInspectionSourceStatus, DtsInspectionViews,
    DtsPackedHeader, FieldObservation, inspect_header_bits,
};
pub use inspector::{DtsHeaderInspector, DtsInspection};
pub use packed::{DtsPackedLimits, DtsPackedPayload, DtsPackedPayloadJob};
pub use packed_frames::{
    DtsCarrierTail, DtsExtentRelation, DtsFrameBoundary, DtsFraming, DtsPackedFrame,
    DtsPackedFrameFacts, DtsPackedFrameLimits, DtsPackedFrameReader,
};
pub use packing::{DtsPackedBitLocation, DtsPacking, DtsWordOrder};

/// Where a complete DTS record a caller owns came from. The readers carry it
/// through to their output unchanged; it is not checked against a transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtsSourceIdentity {
    /// The source the record was read from.
    pub source: SourceId,
    /// The generation of the input the record was read from, as
    /// [`triergon_core::InputToken::generation`] gives it.
    pub generation: u64,
    /// Offset of the record's first byte in `source`, in bytes.
    pub offset: u64,
}
