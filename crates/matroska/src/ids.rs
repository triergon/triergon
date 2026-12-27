//! EBML element identifiers used by the Matroska parser and metadata views.

// EBML envelope and Cluster children (RFC 8794 §11 and RFC 9559 §5.1.3).
pub(crate) const EBML: u64 = 0x1a45dfa3;
pub(crate) const VOID: u64 = 0xec;
pub(crate) const CRC32: u64 = 0xbf;
pub(crate) const TIMESTAMP: u64 = 0xe7;
pub(crate) const BLOCK_GROUP: u64 = 0xa0;
pub(crate) const SIMPLE_BLOCK: u64 = 0xa3;
pub(crate) const BLOCK: u64 = 0xa1;
pub(crate) const BLOCK_DURATION: u64 = 0x9b;
pub(crate) const REFERENCE_BLOCK: u64 = 0xfb;
pub(crate) const DISCARD_PADDING: u64 = 0x75a2;
pub(crate) const CODEC_STATE: u64 = 0xa4;
pub(crate) const BLOCK_ADDITIONS: u64 = 0x75a1;
pub(crate) const BLOCK_MORE: u64 = 0xa6;
pub(crate) const BLOCK_ADD_ID: u64 = 0xee;
pub(crate) const BLOCK_ADDITIONAL: u64 = 0xa5;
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
pub(crate) const MASTERING_METADATA: u64 = 0x55d0;
/// The first of the eight chromaticity coordinates: x and y of R, G, B and white.
pub(crate) const PRIMARY_R_CHROMATICITY_X: u64 = 0x55d1;
pub(crate) const WHITE_POINT_CHROMATICITY_Y: u64 = 0x55d8;
pub(crate) const LUMINANCE_MAX: u64 = 0x55d9;
pub(crate) const LUMINANCE_MIN: u64 = 0x55da;
/// EBML element ID of TagTrackUID.
pub const TAG_TRACK_UID: u64 = 0x63c5;
/// EBML element ID of TagEditionUID.
pub const TAG_EDITION_UID: u64 = 0x63c9;
/// EBML element ID of TagChapterUID.
pub const TAG_CHAPTER_UID: u64 = 0x63c4;
/// EBML element ID of TagAttachmentUID.
pub const TAG_ATTACHMENT_UID: u64 = 0x63c6;

pub(crate) const DOC_TYPE: u64 = 0x4282;
pub(crate) const DOC_TYPE_READ_VERSION: u64 = 0x4285;
pub(crate) const EBML_READ_VERSION: u64 = 0x42f7;
pub(crate) const EBML_MAX_ID_LENGTH: u64 = 0x42f2;
pub(crate) const EBML_MAX_SIZE_LENGTH: u64 = 0x42f3;
pub(crate) const SEEK: u64 = 0x4dbb;
pub(crate) const SEEK_ID: u64 = 0x53ab;
pub(crate) const SEEK_POSITION: u64 = 0x53ac;

pub(crate) const CUE_POINT: u64 = 0xbb;
pub(crate) const CUE_TIME: u64 = 0xb3;
pub(crate) const CUE_TRACK_POSITIONS: u64 = 0xb7;
pub(crate) const CUE_TRACK: u64 = 0xf7;
pub(crate) const CUE_CLUSTER_POSITION: u64 = 0xf1;
pub(crate) const CUE_RELATIVE_POSITION: u64 = 0xf0;
pub(crate) const CUE_BLOCK_NUMBER: u64 = 0x5378;
pub(crate) const CUE_CODEC_STATE: u64 = 0xea;

pub(crate) const MAX_BLOCK_ADDITION_ID: u64 = 0x55ee;
pub(crate) const BLOCK_ADDITION_MAPPING: u64 = 0x41e4;
pub(crate) const BLOCK_ADD_ID_VALUE: u64 = 0x41f0;
pub(crate) const BLOCK_ADD_ID_NAME: u64 = 0x41a4;
pub(crate) const BLOCK_ADD_ID_TYPE: u64 = 0x41e7;
pub(crate) const BLOCK_ADD_ID_EXTRA_DATA: u64 = 0x41ed;

pub(crate) const TRACK_NUMBER: u64 = 0xd7;
pub(crate) const TRACK_UID: u64 = 0x73c5;
pub(crate) const TRACK_TYPE: u64 = 0x83;
pub(crate) const CODEC_PRIVATE: u64 = 0x63a2;
pub(crate) const CODEC_ID: u64 = 0x86;
pub(crate) const TRACK_NAME: u64 = 0x536e;
pub(crate) const LANGUAGE: u64 = 0x22b59c;
pub(crate) const LANGUAGE_BCP_47: u64 = 0x22b59d;
pub(crate) const FLAG_ENABLED: u64 = 0xb9;
pub(crate) const FLAG_LACING: u64 = 0x9c;
pub(crate) const FLAG_DEFAULT: u64 = 0x88;
pub(crate) const FLAG_FORCED: u64 = 0x55aa;
pub(crate) const FLAG_HEARING_IMPAIRED: u64 = 0x55ab;
pub(crate) const FLAG_VISUAL_IMPAIRED: u64 = 0x55ac;
pub(crate) const FLAG_TEXT_DESCRIPTIONS: u64 = 0x55ad;
pub(crate) const FLAG_ORIGINAL: u64 = 0x55ae;
pub(crate) const FLAG_COMMENTARY: u64 = 0x55af;
pub(crate) const DEFAULT_DURATION: u64 = 0x23e383;
pub(crate) const CODEC_DELAY: u64 = 0x56aa;
pub(crate) const SEEK_PRE_ROLL: u64 = 0x56bb;
pub(crate) const TRACK_TIMESTAMP_SCALE: u64 = 0x23314f;
pub(crate) const CONTENT_ENCODINGS: u64 = 0x6d80;
pub(crate) const CONTENT_ENCODING: u64 = 0x6240;
pub(crate) const CONTENT_ENCODING_ORDER: u64 = 0x5031;
pub(crate) const CONTENT_ENCODING_SCOPE: u64 = 0x5032;
pub(crate) const CONTENT_ENCODING_TYPE: u64 = 0x5033;
pub(crate) const CONTENT_COMPRESSION: u64 = 0x5034;
pub(crate) const CONTENT_COMP_ALGORITHM: u64 = 0x4254;
pub(crate) const CONTENT_COMP_SETTINGS: u64 = 0x4255;
pub(crate) const AUDIO: u64 = 0xe1;
pub(crate) const PIXEL_WIDTH: u64 = 0xb0;
pub(crate) const PIXEL_HEIGHT: u64 = 0xba;
pub(crate) const CHANNELS: u64 = 0x9f;
pub(crate) const SAMPLING_FREQUENCY: u64 = 0xb5;
pub(crate) const TRACK_ENTRY: u64 = 0xae;

// Segment information.
pub(crate) const TIMESTAMP_SCALE: u64 = 0x2ad7b1;
/// EBML element ID of Duration, the Segment length in Segment ticks.
pub const DURATION: u64 = 0x4489;
/// EBML element ID of DateUTC, the Segment date in signed nanoseconds from the Matroska epoch.
pub const DATE_UTC: u64 = 0x4461;
pub(crate) const TITLE: u64 = 0x7ba9;
pub(crate) const MUXING_APP: u64 = 0x4d80;
pub(crate) const WRITING_APP: u64 = 0x5741;
pub(crate) const SEGMENT_UUID: u64 = 0x73a4;
pub(crate) const PREV_UUID: u64 = 0x3cb923;
pub(crate) const NEXT_UUID: u64 = 0x3eb923;

// Attachments.
/// EBML element ID of AttachedFile, the description and payload of one attachment.
pub const ATTACHED_FILE: u64 = 0x61a7;
/// EBML element ID of FileUID, the attachment identifier within the Segment.
pub const FILE_UID: u64 = 0x46ae;
/// EBML element ID of FileName, the attachment filename.
pub const FILE_NAME: u64 = 0x466e;
/// EBML element ID of FileMediaType, the attachment media type.
pub const FILE_MEDIA_TYPE: u64 = 0x4660;
/// EBML element ID of FileDescription, the attachment description.
pub const FILE_DESCRIPTION: u64 = 0x467e;
/// EBML element ID of FileData, the attachment payload.
pub const FILE_DATA: u64 = 0x465c;

// Chapters.
pub(crate) const EDITION_ENTRY: u64 = 0x45b9;
pub(crate) const EDITION_UID: u64 = 0x45bc;
pub(crate) const EDITION_FLAG_HIDDEN: u64 = 0x45bd;
pub(crate) const EDITION_FLAG_DEFAULT: u64 = 0x45db;
pub(crate) const EDITION_FLAG_ORDERED: u64 = 0x45dd;
pub(crate) const CHAPTER_ATOM: u64 = 0xb6;
pub(crate) const CHAPTER_UID: u64 = 0x73c4;
pub(crate) const CHAPTER_STRING_UID: u64 = 0x5654;
pub(crate) const CHAPTER_TIME_START: u64 = 0x91;
pub(crate) const CHAPTER_TIME_END: u64 = 0x92;
pub(crate) const CHAPTER_FLAG_HIDDEN: u64 = 0x98;
pub(crate) const CHAPTER_FLAG_ENABLED: u64 = 0x4598;
pub(crate) const CHAPTER_SEGMENT_UUID: u64 = 0x6e67;
pub(crate) const CHAPTER_SEGMENT_EDITION_UID: u64 = 0x6ebc;
pub(crate) const CHAPTER_PHYSICAL_EQUIV: u64 = 0x63c3;
pub(crate) const CHAPTER_TRACK: u64 = 0x8f;
pub(crate) const CHAPTER_TRACK_UID: u64 = 0x89;
pub(crate) const CHAPTER_DISPLAY: u64 = 0x80;
pub(crate) const CHAP_STRING: u64 = 0x85;
pub(crate) const CHAP_LANGUAGE: u64 = 0x437c;
pub(crate) const CHAP_LANGUAGE_BCP_47: u64 = 0x437d;
pub(crate) const CHAP_COUNTRY: u64 = 0x437e;
pub(crate) const CHAP_PROCESS: u64 = 0x6944;
pub(crate) const CHAP_PROCESS_COMMAND: u64 = 0x6911;
pub(crate) const CHAP_PROCESS_CODEC_ID: u64 = 0x6955;
pub(crate) const CHAP_PROCESS_PRIVATE: u64 = 0x450d;
pub(crate) const CHAP_PROCESS_TIME: u64 = 0x6922;
pub(crate) const CHAP_PROCESS_DATA: u64 = 0x6933;

// Tags.
pub(crate) const TAG: u64 = 0x7373;
pub(crate) const TARGETS: u64 = 0x63c0;
pub(crate) const TARGET_TYPE_VALUE: u64 = 0x68ca;
pub(crate) const TARGET_TYPE: u64 = 0x63ca;
pub(crate) const SIMPLE_TAG: u64 = 0x67c8;
pub(crate) const TAG_NAME: u64 = 0x45a3;
/// EBML element ID of TagLanguage, the ISO 639-2 language of a SimpleTag.
pub const TAG_LANGUAGE: u64 = 0x447a;
pub(crate) const TAG_LANGUAGE_BCP_47: u64 = 0x447b;
pub(crate) const TAG_DEFAULT: u64 = 0x4484;
pub(crate) const TAG_STRING: u64 = 0x4487;
pub(crate) const TAG_BINARY: u64 = 0x4485;
