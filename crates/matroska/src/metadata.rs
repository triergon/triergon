//! Bounded source chapters, tags and attachments from RFC 9559 §§5.1.6–8.
//!
//! A document owns its input once. Compact nodes index that shared storage;
//! neither binary attachment data nor strings are copied into each view.
use crate::ids::{
    ATTACHED_FILE, CHAP_COUNTRY, CHAP_LANGUAGE, CHAP_LANGUAGE_BCP_47, CHAP_PROCESS,
    CHAP_PROCESS_CODEC_ID, CHAP_PROCESS_COMMAND, CHAP_PROCESS_TIME, CHAP_STRING, CHAPTER_ATOM,
    CHAPTER_DISPLAY, CHAPTER_FLAG_ENABLED, CHAPTER_FLAG_HIDDEN, CHAPTER_PHYSICAL_EQUIV,
    CHAPTER_SEGMENT_EDITION_UID, CHAPTER_STRING_UID, CHAPTER_TIME_END, CHAPTER_TIME_START,
    CHAPTER_TRACK, CHAPTER_TRACK_UID, CHAPTER_UID, EDITION_ENTRY, EDITION_FLAG_DEFAULT,
    EDITION_FLAG_HIDDEN, EDITION_FLAG_ORDERED, EDITION_UID, FILE_DATA, FILE_DESCRIPTION,
    FILE_MEDIA_TYPE, FILE_NAME, FILE_UID, MUXING_APP, SIMPLE_TAG, TAG, TAG_DEFAULT, TAG_LANGUAGE,
    TAG_LANGUAGE_BCP_47, TAG_NAME, TAG_STRING, TARGET_TYPE, TARGET_TYPE_VALUE, TARGETS,
    TIMESTAMP_SCALE, TITLE, WRITING_APP,
};
use crate::{Error, Result, ebml, storage::SharedBytes};
use std::{mem::size_of, ops::Range, sync::Arc};
use triergon_core::{Budget, BudgetVec, Reservation};

pub use crate::ids::{ATTACHMENTS, CHAPTERS, INFO, TAGS};
pub(crate) use crate::ids::{CLUSTER, CUES, SEEK_HEAD, SEGMENT, TRACKS};
use crate::ids::{TAG_ATTACHMENT_UID, TAG_CHAPTER_UID, TAG_EDITION_UID, TAG_TRACK_UID};

/// The Segment children that carry metadata: every level-one element except Cluster.
pub(crate) fn is_segment_metadata(id: u64) -> bool {
    matches!(
        id,
        INFO | TRACKS | CUES | SEEK_HEAD | ATTACHMENTS | CHAPTERS | TAGS
    )
}

#[derive(Clone, Copy, Debug)]
struct Node {
    id: u32,
    header: u32,
    next: u16,
    parent: u16,
}

// EBML element IDs use at most 29 bits. The high bit excludes passed-over UIDs from validation.
const REPEATED_UID: u32 = 1 << 31;

/// One validated Info, Chapters, Tags or Attachments element: its payload and a
/// preorder arena of its nodes. Readers hand it out as a [`SharedDocument`].
#[derive(Debug)]
pub struct Document {
    raw: SharedBytes,
    nodes: BudgetVec<Node>,
    attachment_bytes: usize,
    source_offset: Option<u64>,
    // Reserve the enclosing Arc/object before Arc::new; release children first.
    _pool: Budget,
    owner_charge: Reservation,
}

/// Shared immutable source document. The private Arc prevents weak handles from
/// retaining an allocation after its document's capacity charge has been released.
#[derive(Clone, Debug)]
pub struct SharedDocument(Arc<Document>);

impl std::ops::Deref for SharedDocument {
    type Target = Document;

    fn deref(&self) -> &Document {
        &self.0
    }
}

impl SharedDocument {
    /// The AttachedFile entries of an Attachments document in source order; none for
    /// other kinds. Each handle keeps the document alive.
    pub fn attachments(&self) -> impl Iterator<Item = Attachment> + '_ {
        self.0.attachments()
    }
}

/// An immutable element view. Unknown extensions remain available as raw bytes.
#[derive(Clone, Copy, Debug)]
pub struct Element<'a> {
    doc: &'a Document,
    index: u16,
}

/// The direct children of an [`Element`] in source order.
#[derive(Debug)]
pub struct Children<'a> {
    doc: &'a Document,
    next: u16,
    end: u16,
}
impl<'a> Iterator for Children<'a> {
    type Item = Element<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.next >= self.end {
            return None;
        }
        let element = Element {
            doc: self.doc,
            index: self.next,
        };
        self.next = self.doc.nodes[self.next as usize].next;
        Some(element)
    }
}

impl<'a> Element<'a> {
    /// Index of this element in the document's preorder arena; the root is 0.
    pub fn ordinal(self) -> usize {
        self.index as usize
    }
    /// The ordinal one past this element's last descendant.
    pub fn subtree_end(self) -> usize {
        self.doc.nodes[self.index as usize].next as usize
    }
    /// The EBML element ID, marker bits included.
    pub fn id(self) -> u64 {
        u64::from(self.doc.nodes[self.index as usize].id & !REPEATED_UID)
    }
    /// Byte range of the payload within [`Document::raw`]; all of it for the root.
    pub fn range(self) -> Range<usize> {
        self.range_in(self.doc.raw.as_ref())
    }
    fn range_in(self, raw: &[u8]) -> Range<usize> {
        if self.index == 0 {
            return 0..raw.len();
        }
        // Headers were checked before insertion. A complete immutable preorder
        // arena gives the end from the first node after this subtree, keeping
        // nodes at twelve bytes. During construction, LEN remains authoritative:
        // a completed prefix tail need not be the final raw-source child yet.
        let n = self.doc.nodes[self.index as usize];
        let at = n.header as usize + ebml::id_len(n.id & !REPEATED_UID);
        let width = ebml::vint_width(raw[at]);
        let start = at + width;
        if n.next > self.index && self.doc.nodes[0].next as usize == self.doc.nodes.len() {
            let end = self
                .doc
                .nodes
                .get(n.next as usize)
                .map_or(raw.len(), |next| next.header as usize);
            return start..end;
        }
        start..start + ebml::size_at(raw, at, width)
    }
    /// The payload bytes.
    pub fn raw(self) -> &'a [u8] {
        let raw = self.doc.raw.as_ref();
        &raw[self.range_in(raw)]
    }
    /// The direct children in source order.
    pub fn children(self) -> Children<'a> {
        Children {
            doc: self.doc,
            next: self.index + 1,
            end: self.doc.nodes[self.index as usize].next,
        }
    }
    /// The first direct child with element ID `id`.
    pub fn field(self, id: u64) -> Option<Self> {
        self.children().find(|e| e.id() == id)
    }
    /// The payload as an unsigned integer. An empty payload reads as the schema
    /// default: 1000000 for TimestampScale, 1 for ChapterFlagEnabled and TagDefault,
    /// 50 for TargetTypeValue, otherwise 0. Wider than 8 bytes is [`Error::Invalid`].
    pub fn uint(self) -> Result<u64> {
        let raw = self.raw();
        if raw.is_empty() {
            return Ok(default_uint(self.id()));
        }
        ebml::uint(raw)
    }
    /// The payload as a signed integer; empty reads as 0, wider than 8 bytes is
    /// [`Error::Invalid`].
    pub fn sint(self) -> Result<i64> {
        ebml::sint(self.raw())
    }
    /// The payload as a big-endian IEEE 754 float of 4 or 8 bytes; empty reads as 0.
    /// Any other width is [`Error::Invalid`].
    pub fn float(self) -> Result<f64> {
        ebml::float(self.raw(), 0., "metadata float width")
    }
    /// The string before the first zero byte. An empty ChapLanguage
    /// reads as `eng` and an empty TagLanguage as `und`. Fails with
    /// [`Error::Invalid`] for invalid UTF-8 in the value or a byte outside printable
    /// ASCII in an ASCII value.
    pub fn text(self) -> Result<&'a str> {
        let raw = self.raw();
        if raw.is_empty() {
            match self.id() {
                CHAP_LANGUAGE => return Ok("eng"),
                TAG_LANGUAGE => return Ok("und"),
                _ => (),
            }
        }
        text(raw, ascii(self.id()))
    }
    /// [`uint`](Self::uint) of the first child `id`; `None` when absent.
    pub fn number(self, id: u64) -> Result<Option<u64>> {
        self.field(id).map(Self::uint).transpose()
    }
    /// [`text`](Self::text) of the first child `id`; `None` when absent.
    pub fn string(self, id: u64) -> Result<Option<&'a str>> {
        self.field(id).map(Self::text).transpose()
    }
    /// Whether the document reads this field as an unsigned integer.
    pub fn is_unsigned(self) -> bool {
        unsigned(self.id())
    }
    /// Whether the document reads this field as a UTF-8 or ASCII string.
    pub fn is_text(self) -> bool {
        utf8(self.id()) || ascii(self.id())
    }
    /// The enclosing element; `None` for the root.
    pub fn parent(self) -> Option<Self> {
        let p = self.doc.nodes[self.index as usize].parent;
        (p != u16::MAX).then_some(Self {
            doc: self.doc,
            index: p,
        })
    }
}

/// An attachment handle retains exactly one shared document after reader teardown.
#[derive(Clone, Debug)]
pub struct Attachment {
    document: Arc<Document>,
    index: u16,
}
impl Attachment {
    /// The AttachedFile element.
    pub fn element(&self) -> Element<'_> {
        Element {
            doc: &self.document,
            index: self.index,
        }
    }
    /// FileUID. Fails with [`Error::Invalid`] when absent.
    pub fn uid(&self) -> Result<u64> {
        self.element()
            .number(FILE_UID)?
            .ok_or(Error::Invalid("attachment UID"))
    }
    /// FileName. Fails with [`Error::Invalid`] when absent.
    pub fn filename(&self) -> Result<&str> {
        self.element()
            .string(FILE_NAME)?
            .ok_or(Error::Invalid("attachment filename"))
    }
    /// FileMediaType, the attachment's media type. Fails with [`Error::Invalid`]
    /// when absent.
    pub fn media_type(&self) -> Result<&str> {
        self.element()
            .string(FILE_MEDIA_TYPE)?
            .ok_or(Error::Invalid("attachment media type"))
    }
    /// FileDescription; `None` when absent.
    pub fn description(&self) -> Result<Option<&str>> {
        self.element().string(FILE_DESCRIPTION)
    }
    /// The FileData payload, borrowed from the document. Fails with
    /// [`Error::Invalid`] when absent.
    pub fn data(&self) -> Result<&[u8]> {
        self.element()
            .field(FILE_DATA)
            .map(Element::raw)
            .ok_or(Error::Invalid("attachment data"))
    }
    /// Whether both attachments are held by the same document.
    pub fn shares_storage_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.document, &other.document)
    }
}

impl Document {
    /// The element ID of the document: [`INFO`], [`CHAPTERS`], [`TAGS`] or [`ATTACHMENTS`].
    pub fn kind(&self) -> u64 {
        u64::from(self.nodes[0].id)
    }
    /// The element payload as read.
    pub fn raw(&self) -> &[u8] {
        &self.raw
    }
    /// The level-one element itself, ordinal 0.
    pub fn root(&self) -> Element<'_> {
        Element {
            doc: self,
            index: 0,
        }
    }
    /// Absolute source payload offset when loaded by a container reader.
    pub fn source_offset(&self) -> Option<u64> {
        self.source_offset
    }
    /// Elements in the document, the root included.
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }
    /// An upper bound of the bytes this document keeps charged: source capacity,
    /// node arena and owner overhead.
    pub fn retained_bytes(&self) -> usize {
        self.raw.retained_capacity()
            + self.nodes.capacity() * size_of::<Node>()
            + size_of::<Self>()
            + 2 * size_of::<usize>()
            + self.raw.owner_overhead_bound()
    }
    fn attachments(self: &Arc<Self>) -> impl Iterator<Item = Attachment> + '_ {
        self.root()
            .children()
            .filter(|e| self.kind() == ATTACHMENTS && e.id() == ATTACHED_FILE)
            .map(|e| Attachment {
                document: Arc::clone(self),
                index: e.index,
            })
    }
    /// Every element in preorder, the root first.
    pub fn elements(&self) -> impl Iterator<Item = Element<'_>> {
        (0..self.nodes.len()).map(|i| Element {
            doc: self,
            index: i as u16,
        })
    }
    /// Test oracle entry: build one document through the typed document job.
    #[cfg(test)]
    pub(crate) fn parse(
        kind: u64,
        raw: Vec<u8>,
        node_limit: usize,
        depth_limit: usize,
        storage_limit: usize,
        attachment_limit: usize,
    ) -> Result<Self> {
        use crate::step::ParseStep;
        let capacity = storage_limit
            .checked_mul(3)
            .and_then(|n| n.checked_add(4096))
            .ok_or(Error::Overflow)?;
        let pool = Budget::new(capacity)?;
        let raw = SharedBytes::try_from_vec(&pool, raw)?;
        let limits = build::DocumentLimits {
            node_limit,
            depth_limit,
            storage_limit,
            attachment_limit,
        };
        let mut job = build::DocumentJob::new(kind, raw, limits, None, &pool)?;
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let document = loop {
            match job.step(&mut triergon_core::WorkBudget::new(u64::MAX), &cancel)? {
                ParseStep::Event(document) => break document,
                ParseStep::Yield => continue,
                other => panic!("unexpected document step {other:?}"),
            }
        };
        drop(job);
        Arc::try_unwrap(document.0).map_err(|_| Error::Invalid("test document is shared"))
    }
}

fn master(id: u64) -> bool {
    matches!(
        id,
        INFO | ATTACHMENTS
            | CHAPTERS
            | TAGS
            | ATTACHED_FILE
            | EDITION_ENTRY
            | CHAPTER_ATOM
            | CHAPTER_DISPLAY
            | CHAPTER_TRACK
            | CHAP_PROCESS
            | CHAP_PROCESS_COMMAND
            | TAG
            | TARGETS
            | SIMPLE_TAG
    )
}
fn unsigned(id: u64) -> bool {
    matches!(
        id,
        TIMESTAMP_SCALE
            | FILE_UID
            | CHAPTER_UID
            | EDITION_UID
            | EDITION_FLAG_HIDDEN
            | EDITION_FLAG_DEFAULT
            | EDITION_FLAG_ORDERED
            | CHAPTER_TIME_START
            | CHAPTER_TIME_END
            | CHAPTER_FLAG_HIDDEN
            | CHAPTER_FLAG_ENABLED
            | CHAPTER_SEGMENT_EDITION_UID
            | CHAPTER_PHYSICAL_EQUIV
            | CHAPTER_TRACK_UID
            | CHAP_PROCESS_CODEC_ID
            | CHAP_PROCESS_TIME
            | TARGET_TYPE_VALUE
            | TAG_TRACK_UID
            | TAG_EDITION_UID
            | TAG_CHAPTER_UID
            | TAG_ATTACHMENT_UID
            | TAG_DEFAULT
    )
}
fn boolean(id: u64) -> bool {
    matches!(
        id,
        EDITION_FLAG_HIDDEN
            | EDITION_FLAG_DEFAULT
            | EDITION_FLAG_ORDERED
            | CHAPTER_FLAG_HIDDEN
            | CHAPTER_FLAG_ENABLED
            | TAG_DEFAULT
    )
}
fn default_uint(id: u64) -> u64 {
    match id {
        TIMESTAMP_SCALE => 1_000_000,
        CHAPTER_FLAG_ENABLED | TAG_DEFAULT => 1,
        TARGET_TYPE_VALUE => 50,
        _ => 0,
    }
}
fn utf8(id: u64) -> bool {
    matches!(
        id,
        TITLE
            | MUXING_APP
            | WRITING_APP
            | FILE_DESCRIPTION
            | FILE_NAME
            | CHAPTER_STRING_UID
            | CHAP_STRING
            | TAG_NAME
            | TAG_STRING
    )
}
fn ascii(id: u64) -> bool {
    matches!(
        id,
        FILE_MEDIA_TYPE
            | CHAP_LANGUAGE
            | CHAP_LANGUAGE_BCP_47
            | CHAP_COUNTRY
            | TARGET_TYPE
            | TAG_LANGUAGE
            | TAG_LANGUAGE_BCP_47
    )
}
fn text(data: &[u8], ascii_only: bool) -> Result<&str> {
    let end = data.iter().position(|v| *v == 0).unwrap_or(data.len());
    let text = std::str::from_utf8(&data[..end]).map_err(|_| Error::Invalid("UTF-8 metadata"))?;
    if ascii_only && !text.bytes().all(|v| (0x20..=0x7e).contains(&v)) {
        return Err(Error::Invalid("ASCII metadata"));
    }
    Ok(text)
}

/// A reader's cumulative metadata arena. Clones retain shared documents, not copies.
#[derive(Debug)]
pub(crate) struct Catalogue {
    pool: Budget,
    documents: BudgetVec<SharedDocument>,
    retained: usize,
    nodes: usize,
    attachments: usize,
}
impl Catalogue {
    pub(crate) fn new(pool: &Budget) -> Self {
        Self {
            pool: pool.clone(),
            documents: BudgetVec::new(pool),
            retained: 0,
            nodes: 0,
            attachments: 0,
        }
    }
    pub(crate) fn documents(&self) -> &[SharedDocument] {
        &self.documents
    }
    pub(crate) fn retained_bytes(&self) -> usize {
        self.retained + self.documents.capacity() * size_of::<SharedDocument>()
    }
    pub(crate) fn attachment_bytes(&self) -> usize {
        self.attachments
    }
    /// Test entry: commit one document through the typed catalogue job.
    #[cfg(test)]
    pub(crate) fn add(
        &mut self,
        kind: u64,
        raw: Vec<u8>,
        structural_limit: usize,
        source_offset: Option<u64>,
        limits: crate::Limits,
    ) -> Result<usize> {
        use crate::step::ParseStep;
        let raw = SharedBytes::try_from_vec(&self.pool, raw)?;
        let pool = self.pool.clone();
        let mut job =
            build::CatalogueJob::new(kind, raw, structural_limit, source_offset, limits, &pool)?;
        let cancel = std::sync::atomic::AtomicBool::new(false);
        loop {
            match job.step(self, &mut triergon_core::WorkBudget::new(u64::MAX), &cancel)? {
                ParseStep::Event(commit) => return Ok(commit.structural_bytes),
                ParseStep::Yield => continue,
                other => panic!("unexpected catalogue step {other:?}"),
            }
        }
    }
}

mod views;
pub use views::{
    Chapter, ChapterDisplay, Edition, SegmentInfo, SimpleTag, Tag, TagTarget, Targets,
};

#[cfg(test)]
mod tests;

pub(crate) mod build;
