//! EBML element identifiers used by the Matroska parser and metadata views.

// EBML envelope and Cluster children (RFC 8794 §11 and RFC 9559 §5.1.3).
pub(crate) const EBML: u64 = 0x1a45dfa3;
pub(crate) const VOID: u64 = 0xec;
pub(crate) const CRC32: u64 = 0xbf;
pub(crate) const TIMESTAMP: u64 = 0xe7;
pub(crate) const BLOCK_GROUP: u64 = 0xa0;
pub(crate) const SIMPLE_BLOCK: u64 = 0xa3;
/// EBML element ID of Info, the [`crate::metadata::Document::kind`] of segment information.
pub const INFO: u64 = 0x1549a966;
/// EBML element ID of Attachments, the [`crate::metadata::Document::kind`] of attached files.
pub const ATTACHMENTS: u64 = 0x1941a469;
/// EBML element ID of Chapters, the [`crate::metadata::Document::kind`] of editions and chapters.
pub const CHAPTERS: u64 = 0x1043a770;
/// EBML element ID of Tags, the [`crate::metadata::Document::kind`] of tags.
pub const TAGS: u64 = 0x1254c367;
pub(crate) const SEGMENT: u64 = 0x18538067;
pub(crate) const CLUSTER: u64 = 0x1f43b675;
pub(crate) const TRACKS: u64 = 0x1654ae6b;
pub(crate) const CUES: u64 = 0x1c53bb6b;
pub(crate) const SEEK_HEAD: u64 = 0x114d9b74;
pub(crate) const VIDEO: u64 = 0xe0;
pub(crate) const COLOUR: u64 = 0x55b0;
pub(crate) const MATRIX_COEFFICIENTS: u64 = 0x55b1;
pub(crate) const BITS_PER_CHANNEL: u64 = 0x55b2;
pub(crate) const CHROMA_SUBSAMPLING_HORZ: u64 = 0x55b3;
pub(crate) const CHROMA_SUBSAMPLING_VERT: u64 = 0x55b4;
pub(crate) const CB_SUBSAMPLING_HORZ: u64 = 0x55b5;
pub(crate) const CB_SUBSAMPLING_VERT: u64 = 0x55b6;
pub(crate) const CHROMA_SITING_HORZ: u64 = 0x55b7;
pub(crate) const CHROMA_SITING_VERT: u64 = 0x55b8;
pub(crate) const RANGE: u64 = 0x55b9;
pub(crate) const TRANSFER_CHARACTERISTICS: u64 = 0x55ba;
pub(crate) const PRIMARIES: u64 = 0x55bb;
pub(crate) const MAX_CLL: u64 = 0x55bc;
pub(crate) const MAX_FALL: u64 = 0x55bd;
/// EBML element ID of TagTrackUID.
pub const TAG_TRACK_UID: u64 = 0x63c5;
/// EBML element ID of TagEditionUID.
pub const TAG_EDITION_UID: u64 = 0x63c9;
/// EBML element ID of TagChapterUID.
pub const TAG_CHAPTER_UID: u64 = 0x63c4;
/// EBML element ID of TagAttachmentUID.
pub const TAG_ATTACHMENT_UID: u64 = 0x63c6;
