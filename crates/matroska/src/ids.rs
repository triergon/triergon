//! IDs of the EBML and Matroska elements the reader knows, under their RFC 9559 names:
//! what [`ElementHeader::id`](crate::ElementHeader::id) and
//! [`Element::id`](crate::metadata::Element::id) return.
#![expect(missing_docs, reason = "each constant carries the name of its element")]

// EBML envelope and Cluster children (RFC 8794 §11 and RFC 9559 §5.1.3).
pub const EBML: u64 = 0x1a45dfa3;
pub const VOID: u64 = 0xec;
pub const CRC32: u64 = 0xbf;
pub const TIMESTAMP: u64 = 0xe7;
pub const BLOCK_GROUP: u64 = 0xa0;
pub const SIMPLE_BLOCK: u64 = 0xa3;
pub const BLOCK: u64 = 0xa1;
pub const BLOCK_DURATION: u64 = 0x9b;
pub const REFERENCE_BLOCK: u64 = 0xfb;
pub const DISCARD_PADDING: u64 = 0x75a2;
pub const CODEC_STATE: u64 = 0xa4;
pub const BLOCK_ADDITIONS: u64 = 0x75a1;
pub const BLOCK_MORE: u64 = 0xa6;
pub const BLOCK_ADD_ID: u64 = 0xee;
pub const BLOCK_ADDITIONAL: u64 = 0xa5;
/// EBML element ID of Info, the [`crate::metadata::Document::kind`] of segment information.
pub const INFO: u64 = 0x1549a966;
/// EBML element ID of Attachments, the [`crate::metadata::Document::kind`] of attached files.
pub const ATTACHMENTS: u64 = 0x1941a469;
/// EBML element ID of Chapters, the [`crate::metadata::Document::kind`] of editions and chapters.
pub const CHAPTERS: u64 = 0x1043a770;
/// EBML element ID of Tags, the [`crate::metadata::Document::kind`] of tags.
pub const TAGS: u64 = 0x1254c367;
pub const SEGMENT: u64 = 0x18538067;
pub const CLUSTER: u64 = 0x1f43b675;
pub const TRACKS: u64 = 0x1654ae6b;
pub const CUES: u64 = 0x1c53bb6b;
pub const SEEK_HEAD: u64 = 0x114d9b74;
pub const VIDEO: u64 = 0xe0;
pub const COLOUR: u64 = 0x55b0;
pub const MATRIX_COEFFICIENTS: u64 = 0x55b1;
pub const BITS_PER_CHANNEL: u64 = 0x55b2;
pub const CHROMA_SUBSAMPLING_HORZ: u64 = 0x55b3;
pub const CHROMA_SUBSAMPLING_VERT: u64 = 0x55b4;
pub const CB_SUBSAMPLING_HORZ: u64 = 0x55b5;
pub const CB_SUBSAMPLING_VERT: u64 = 0x55b6;
pub const CHROMA_SITING_HORZ: u64 = 0x55b7;
pub const CHROMA_SITING_VERT: u64 = 0x55b8;
pub const RANGE: u64 = 0x55b9;
pub const TRANSFER_CHARACTERISTICS: u64 = 0x55ba;
pub const PRIMARIES: u64 = 0x55bb;
pub const MAX_CLL: u64 = 0x55bc;
pub const MAX_FALL: u64 = 0x55bd;
pub const MASTERING_METADATA: u64 = 0x55d0;
/// The first of the eight chromaticity coordinates: x and y of R, G, B and white.
pub const PRIMARY_R_CHROMATICITY_X: u64 = 0x55d1;
pub const WHITE_POINT_CHROMATICITY_Y: u64 = 0x55d8;
pub const LUMINANCE_MAX: u64 = 0x55d9;
pub const LUMINANCE_MIN: u64 = 0x55da;
pub const TAG_TRACK_UID: u64 = 0x63c5;
pub const TAG_EDITION_UID: u64 = 0x63c9;
pub const TAG_CHAPTER_UID: u64 = 0x63c4;
pub const TAG_ATTACHMENT_UID: u64 = 0x63c6;

pub const DOC_TYPE: u64 = 0x4282;
pub const DOC_TYPE_READ_VERSION: u64 = 0x4285;
pub const EBML_READ_VERSION: u64 = 0x42f7;
pub const EBML_MAX_ID_LENGTH: u64 = 0x42f2;
pub const EBML_MAX_SIZE_LENGTH: u64 = 0x42f3;
pub const SEEK: u64 = 0x4dbb;
pub const SEEK_ID: u64 = 0x53ab;
pub const SEEK_POSITION: u64 = 0x53ac;

pub const CUE_POINT: u64 = 0xbb;
pub const CUE_TIME: u64 = 0xb3;
pub const CUE_TRACK_POSITIONS: u64 = 0xb7;
pub const CUE_TRACK: u64 = 0xf7;
pub const CUE_CLUSTER_POSITION: u64 = 0xf1;
pub const CUE_RELATIVE_POSITION: u64 = 0xf0;
pub const CUE_BLOCK_NUMBER: u64 = 0x5378;
pub const CUE_CODEC_STATE: u64 = 0xea;

pub const MAX_BLOCK_ADDITION_ID: u64 = 0x55ee;
pub const BLOCK_ADDITION_MAPPING: u64 = 0x41e4;
pub const BLOCK_ADD_ID_VALUE: u64 = 0x41f0;
pub const BLOCK_ADD_ID_NAME: u64 = 0x41a4;
pub const BLOCK_ADD_ID_TYPE: u64 = 0x41e7;
pub const BLOCK_ADD_ID_EXTRA_DATA: u64 = 0x41ed;

pub const TRACK_NUMBER: u64 = 0xd7;
pub const TRACK_UID: u64 = 0x73c5;
pub const TRACK_TYPE: u64 = 0x83;
pub const CODEC_PRIVATE: u64 = 0x63a2;
pub const CODEC_ID: u64 = 0x86;
pub const TRACK_NAME: u64 = 0x536e;
pub const LANGUAGE: u64 = 0x22b59c;
pub const LANGUAGE_BCP_47: u64 = 0x22b59d;
pub const FLAG_ENABLED: u64 = 0xb9;
pub const FLAG_LACING: u64 = 0x9c;
pub const FLAG_DEFAULT: u64 = 0x88;
pub const FLAG_FORCED: u64 = 0x55aa;
pub const FLAG_HEARING_IMPAIRED: u64 = 0x55ab;
pub const FLAG_VISUAL_IMPAIRED: u64 = 0x55ac;
pub const FLAG_TEXT_DESCRIPTIONS: u64 = 0x55ad;
pub const FLAG_ORIGINAL: u64 = 0x55ae;
pub const FLAG_COMMENTARY: u64 = 0x55af;
pub const DEFAULT_DURATION: u64 = 0x23e383;
pub const CODEC_DELAY: u64 = 0x56aa;
pub const SEEK_PRE_ROLL: u64 = 0x56bb;
pub const TRACK_TIMESTAMP_SCALE: u64 = 0x23314f;
pub const CONTENT_ENCODINGS: u64 = 0x6d80;
pub const CONTENT_ENCODING: u64 = 0x6240;
pub const CONTENT_ENCODING_ORDER: u64 = 0x5031;
pub const CONTENT_ENCODING_SCOPE: u64 = 0x5032;
pub const CONTENT_ENCODING_TYPE: u64 = 0x5033;
pub const CONTENT_COMPRESSION: u64 = 0x5034;
pub const CONTENT_COMP_ALGORITHM: u64 = 0x4254;
pub const CONTENT_COMP_SETTINGS: u64 = 0x4255;
pub const AUDIO: u64 = 0xe1;
pub const PIXEL_WIDTH: u64 = 0xb0;
pub const PIXEL_HEIGHT: u64 = 0xba;
pub const CHANNELS: u64 = 0x9f;
pub const SAMPLING_FREQUENCY: u64 = 0xb5;
pub const TRACK_ENTRY: u64 = 0xae;

// Segment information.
pub const TIMESTAMP_SCALE: u64 = 0x2ad7b1;
/// EBML element ID of Duration, the Segment length in Segment ticks.
pub const DURATION: u64 = 0x4489;
/// EBML element ID of DateUTC, the Segment date in signed nanoseconds from the Matroska epoch.
pub const DATE_UTC: u64 = 0x4461;
pub const TITLE: u64 = 0x7ba9;
pub const MUXING_APP: u64 = 0x4d80;
pub const WRITING_APP: u64 = 0x5741;
pub const SEGMENT_UUID: u64 = 0x73a4;
pub const PREV_UUID: u64 = 0x3cb923;
pub const NEXT_UUID: u64 = 0x3eb923;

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
pub const EDITION_ENTRY: u64 = 0x45b9;
pub const EDITION_UID: u64 = 0x45bc;
pub const EDITION_FLAG_HIDDEN: u64 = 0x45bd;
pub const EDITION_FLAG_DEFAULT: u64 = 0x45db;
pub const EDITION_FLAG_ORDERED: u64 = 0x45dd;
pub const CHAPTER_ATOM: u64 = 0xb6;
pub const CHAPTER_UID: u64 = 0x73c4;
pub const CHAPTER_STRING_UID: u64 = 0x5654;
pub const CHAPTER_TIME_START: u64 = 0x91;
pub const CHAPTER_TIME_END: u64 = 0x92;
pub const CHAPTER_FLAG_HIDDEN: u64 = 0x98;
pub const CHAPTER_FLAG_ENABLED: u64 = 0x4598;
pub const CHAPTER_SEGMENT_UUID: u64 = 0x6e67;
pub const CHAPTER_SEGMENT_EDITION_UID: u64 = 0x6ebc;
pub const CHAPTER_PHYSICAL_EQUIV: u64 = 0x63c3;
pub const CHAPTER_TRACK: u64 = 0x8f;
pub const CHAPTER_TRACK_UID: u64 = 0x89;
pub const CHAPTER_DISPLAY: u64 = 0x80;
pub const CHAP_STRING: u64 = 0x85;
pub const CHAP_LANGUAGE: u64 = 0x437c;
pub const CHAP_LANGUAGE_BCP_47: u64 = 0x437d;
pub const CHAP_COUNTRY: u64 = 0x437e;
pub const CHAP_PROCESS: u64 = 0x6944;
pub const CHAP_PROCESS_COMMAND: u64 = 0x6911;
pub const CHAP_PROCESS_CODEC_ID: u64 = 0x6955;
pub const CHAP_PROCESS_PRIVATE: u64 = 0x450d;
pub const CHAP_PROCESS_TIME: u64 = 0x6922;
pub const CHAP_PROCESS_DATA: u64 = 0x6933;

// Tags.
pub const TAG: u64 = 0x7373;
pub const TARGETS: u64 = 0x63c0;
pub const TARGET_TYPE_VALUE: u64 = 0x68ca;
pub const TARGET_TYPE: u64 = 0x63ca;
pub const SIMPLE_TAG: u64 = 0x67c8;
pub const TAG_NAME: u64 = 0x45a3;
/// EBML element ID of TagLanguage, the ISO 639-2 language of a SimpleTag.
pub const TAG_LANGUAGE: u64 = 0x447a;
pub const TAG_LANGUAGE_BCP_47: u64 = 0x447b;
pub const TAG_DEFAULT: u64 = 0x4484;
pub const TAG_STRING: u64 = 0x4487;
pub const TAG_BINARY: u64 = 0x4485;
