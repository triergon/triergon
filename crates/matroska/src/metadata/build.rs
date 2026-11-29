//! Resumable parsing, validation and catalogue insertion for metadata documents.
use super::{
    ATTACHMENTS, CHAPTERS, Catalogue, Document, INFO, Node, SharedDocument, TAGS, ascii, boolean,
    default_uint, master, unsigned, utf8,
};
use crate::ebml::{ChildCursor, ChildStep, Occurrences};
use crate::ids::{
    ATTACHED_FILE, CHAP_PROCESS, CHAP_PROCESS_CODEC_ID, CHAP_PROCESS_COMMAND, CHAP_PROCESS_DATA,
    CHAP_PROCESS_PRIVATE, CHAP_PROCESS_TIME, CHAP_STRING, CHAPTER_ATOM, CHAPTER_DISPLAY,
    CHAPTER_FLAG_ENABLED, CHAPTER_FLAG_HIDDEN, CHAPTER_PHYSICAL_EQUIV, CHAPTER_SEGMENT_EDITION_UID,
    CHAPTER_SEGMENT_UUID, CHAPTER_STRING_UID, CHAPTER_TIME_END, CHAPTER_TIME_START, CHAPTER_TRACK,
    CHAPTER_UID, DATE_UTC, DURATION, EDITION_ENTRY, EDITION_FLAG_DEFAULT, EDITION_FLAG_HIDDEN,
    EDITION_FLAG_ORDERED, EDITION_UID, FILE_DATA, FILE_DESCRIPTION, FILE_MEDIA_TYPE, FILE_NAME,
    FILE_UID, MUXING_APP, NEXT_UUID, PREV_UUID, SEGMENT_UUID, SIMPLE_TAG, TAG, TAG_BINARY,
    TAG_DEFAULT, TAG_LANGUAGE, TAG_LANGUAGE_BCP_47, TAG_NAME, TAG_STRING, TARGET_TYPE,
    TARGET_TYPE_VALUE, TARGETS, TIMESTAMP_SCALE, TITLE, WRITING_APP,
};
use crate::step::check;
use crate::{
    Error, Result, ebml,
    step::ParseStep,
    storage::{SharedBytes, text::TextCheck},
};
use std::{
    mem::size_of,
    ops::Range,
    sync::{Arc, atomic::AtomicBool},
};
use triergon_core::{Budget, BudgetVec, Reservation, WorkBudget};

/// One level of the stack the parse and the validation share: a master being
/// parsed (its node and the cursor over its children), then an Edition or chapter
/// being validated (`end` is the node after its last descendant). The frame at
/// stack index `d` is at nesting depth `d`.
#[derive(Debug)]
enum Frame {
    Parse {
        node: u16,
        cursor: ChildCursor,
        uid: u64,
        seen_uid: bool,
    },
    Validate {
        end: u16,
        context: Context,
    },
}
/// The bounds a chapter's start must lie in: the chapter ancestors up to the
/// nearest Edition, and whether that Edition is ordered.
#[derive(Clone, Copy, Debug)]
struct Context {
    lower: u64,
    upper: u64,
    ordered: bool,
}
const NO_CONTEXT: Context = Context {
    lower: 0,
    upper: u64::MAX,
    ordered: false,
};
#[derive(Debug, Clone, Copy, Default)]
struct Fields {
    presence: Occurrences<u64>,
    start: Option<u64>,
    end: Option<u64>,
    ordered: Option<u64>,
}

#[inline]
const fn bit(id: u64) -> u64 {
    let index = match id {
        ATTACHED_FILE => 0,
        EDITION_ENTRY => 1,
        TAG => 2,
        FILE_UID => 3,
        FILE_NAME => 4,
        FILE_MEDIA_TYPE => 5,
        FILE_DATA => 6,
        CHAPTER_ATOM => 7,
        CHAPTER_UID => 8,
        CHAPTER_TIME_START => 9,
        CHAPTER_TIME_END => 10,
        CHAPTER_SEGMENT_EDITION_UID => 11,
        CHAPTER_SEGMENT_UUID => 12,
        CHAP_STRING => 13,
        SIMPLE_TAG => 14,
        TAG_NAME => 15,
        TAG_STRING => 16,
        TAG_BINARY => 17,
        CHAP_PROCESS_TIME => 18,
        CHAP_PROCESS_DATA => 19,
        TIMESTAMP_SCALE => 20,
        DURATION => 21,
        DATE_UTC => 22,
        TITLE => 23,
        MUXING_APP => 24,
        WRITING_APP => 25,
        SEGMENT_UUID => 26,
        PREV_UUID => 27,
        NEXT_UUID => 28,
        FILE_DESCRIPTION => 29,
        EDITION_UID => 30,
        EDITION_FLAG_HIDDEN => 31,
        EDITION_FLAG_DEFAULT => 32,
        EDITION_FLAG_ORDERED => 33,
        CHAPTER_STRING_UID => 34,
        CHAPTER_FLAG_HIDDEN => 35,
        CHAPTER_FLAG_ENABLED => 36,
        CHAPTER_PHYSICAL_EQUIV => 37,
        CHAPTER_TRACK => 38,
        TARGETS => 39,
        TARGET_TYPE_VALUE => 40,
        TARGET_TYPE => 41,
        TAG_LANGUAGE => 42,
        TAG_LANGUAGE_BCP_47 => 43,
        TAG_DEFAULT => 44,
        CHAP_PROCESS_CODEC_ID => 45,
        CHAP_PROCESS_PRIVATE => 46,
        _ => return 0,
    };
    1 << index
}

const fn field_mask(mut ids: &[u64]) -> u64 {
    let mut mask = 0;
    while let [id, rest @ ..] = ids {
        let field = bit(*id);
        assert!(field != 0 && mask & field == 0);
        mask |= field;
        ids = rest;
    }
    mask
}

fn singleton_mask(id: u64) -> u64 {
    match id {
        INFO => {
            const {
                field_mask(&[
                    TIMESTAMP_SCALE,
                    DURATION,
                    DATE_UTC,
                    TITLE,
                    MUXING_APP,
                    WRITING_APP,
                    SEGMENT_UUID,
                    PREV_UUID,
                    NEXT_UUID,
                ])
            }
        }
        ATTACHED_FILE => {
            const {
                field_mask(&[
                    FILE_UID,
                    FILE_NAME,
                    FILE_MEDIA_TYPE,
                    FILE_DESCRIPTION,
                    FILE_DATA,
                ])
            }
        }
        EDITION_ENTRY => {
            const {
                field_mask(&[
                    EDITION_UID,
                    EDITION_FLAG_HIDDEN,
                    EDITION_FLAG_DEFAULT,
                    EDITION_FLAG_ORDERED,
                ])
            }
        }
        CHAPTER_ATOM => {
            const {
                field_mask(&[
                    CHAPTER_UID,
                    CHAPTER_STRING_UID,
                    CHAPTER_TIME_START,
                    CHAPTER_TIME_END,
                    CHAPTER_FLAG_HIDDEN,
                    CHAPTER_FLAG_ENABLED,
                    CHAPTER_SEGMENT_UUID,
                    CHAPTER_SEGMENT_EDITION_UID,
                    CHAPTER_PHYSICAL_EQUIV,
                    CHAPTER_TRACK,
                ])
            }
        }
        CHAPTER_DISPLAY => const { field_mask(&[CHAP_STRING]) },
        TAG => const { field_mask(&[TARGETS]) },
        TARGETS => const { field_mask(&[TARGET_TYPE_VALUE, TARGET_TYPE]) },
        SIMPLE_TAG => {
            const {
                field_mask(&[
                    TAG_NAME,
                    TAG_LANGUAGE,
                    TAG_LANGUAGE_BCP_47,
                    TAG_DEFAULT,
                    TAG_STRING,
                    TAG_BINARY,
                ])
            }
        }
        CHAP_PROCESS => const { field_mask(&[CHAP_PROCESS_CODEC_ID, CHAP_PROCESS_PRIVATE]) },
        CHAP_PROCESS_COMMAND => const { field_mask(&[CHAP_PROCESS_TIME, CHAP_PROCESS_DATA]) },
        _ => 0,
    }
}
fn require(fields: Fields, ids: &[u64]) -> Result<()> {
    if ids.iter().any(|id| !fields.presence.contains_any(bit(*id))) {
        Err(Error::Invalid("missing metadata field"))
    } else {
        Ok(())
    }
}
#[derive(Debug, Clone, Copy)]
enum Phase {
    /// Reserve storage for the document owner.
    Owner,
    /// Reserve or grow the node arena.
    NodeReserve,
    /// Append the pending node to the arena.
    NodeAppend,
    /// Dispatch the node by its schema type.
    NodeKind,
    /// Validate a node's text payload.
    Text,
    /// Walk the next child and record its source extent.
    Parse,
    /// Select the next master to validate.
    ValidateStart,
    /// Collect fields and child counts for the current master.
    ValidateChildren,
    /// Enforce schema and value rules for the current master.
    ValidateRules,
    /// Validate the chapter's position within its ancestors.
    ValidateContext,
    /// Reserve scratch storage for UID validation.
    UidReserve,
    /// Collect the UIDs of one element type.
    UidFill,
    /// Sort collected UIDs for duplicate detection.
    UidSort,
    /// Check adjacent UIDs for equality.
    UidCheck,
    /// Publish the validated document.
    Finish,
    /// Report completion.
    Done,
}
#[derive(Debug)]
enum LeafCheck {
    Text(TextCheck),
    Repeated(DuplicateLeaf),
}
#[derive(Debug)]
struct DuplicateLeaf {
    next: usize,
    reason: &'static str,
}
impl DuplicateLeaf {
    #[cold]
    #[inline(never)]
    fn step(
        &mut self,
        nodes: &mut [Node],
        index: u16,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        let index = usize::from(index);
        while self.next < index {
            check(cancel)?;
            if !work.try_charge(1) {
                return Ok(false);
            }
            let sibling = nodes[self.next];
            if sibling.id == nodes[index].id {
                nodes[index].next = u16::try_from(nodes.len()).map_err(|_| Error::Overflow)?;
                return Ok(true);
            }
            let following = usize::from(sibling.next);
            if following <= self.next {
                return Err(Error::Invalid("incomplete metadata sibling"));
            }
            self.next = following;
        }
        Err(Error::Invalid(self.reason))
    }
}
#[derive(Debug)]
pub(crate) struct DocumentJob {
    raw: SharedBytes,
    pool: Budget,
    node_limit: usize,
    depth_limit: usize,
    storage_limit: usize,
    attachment_limit: usize,
    source_offset: Option<u64>,
    nodes: BudgetVec<Node>,
    owner: Reservation,
    /// The larger node arena and how many nodes it holds so far; the copy finishes
    /// before the phase goes on.
    growth: Option<(BudgetVec<Node>, usize)>,
    // The node being admitted, its payload and its index once appended.
    pending: Node,
    pending_range: Range<usize>,
    pending_index: u16,
    // Matching the top of a sliced live stack costs up to 1.007% more instructions.
    stack: [Option<Frame>; 65],
    stack_len: usize,
    attachment_bytes: usize,
    leaf: LeafCheck,
    // The context the Edition or chapter that ValidateRules passed opens.
    opened: Context,
    phase: Phase,
    validate: usize,
    child: usize,
    child_end: usize,
    fields: Fields,
    uid_count: usize,
    uid_kinds: u8,
    uids: BudgetVec<u64>,
    uid_kind: usize,
    uid_at: usize,
    heap: Heap,
    timestamp_scale: Option<u64>,
    failed: bool,
}
/// Bounds for metadata documents and attachment payloads.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DocumentLimits {
    pub node_limit: usize,
    pub depth_limit: usize,
    pub storage_limit: usize,
    pub attachment_limit: usize,
}
impl DocumentJob {
    pub(crate) fn new(
        kind: u64,
        raw: SharedBytes,
        limits: DocumentLimits,
        source_offset: Option<u64>,
        pool: &Budget,
    ) -> Result<Self> {
        let DocumentLimits {
            node_limit,
            depth_limit,
            storage_limit,
            attachment_limit,
        } = limits;
        if !matches!(kind, INFO | ATTACHMENTS | CHAPTERS | TAGS) {
            return Err(Error::Invalid("metadata document type"));
        }
        if !raw.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        u32::try_from(raw.len()).map_err(|_| Error::Overflow)?;
        let end = raw.len();
        Ok(Self {
            raw,
            pool: pool.clone(),
            node_limit: node_limit.min(u16::MAX as usize),
            depth_limit: depth_limit.min(64),
            storage_limit,
            attachment_limit,
            source_offset,
            nodes: BudgetVec::new(pool),
            owner: Reservation::empty(pool),
            growth: None,
            pending: Node {
                id: kind as u32,
                header: 0,
                next: 1,
                parent: u16::MAX,
            },
            pending_range: 0..end,
            pending_index: 0,
            stack: std::array::from_fn(|_| None),
            stack_len: 0,
            attachment_bytes: 0,
            leaf: LeafCheck::Text(TextCheck::default()),
            opened: NO_CONTEXT,
            phase: Phase::Owner,
            validate: 0,
            child: 0,
            child_end: 0,
            fields: Fields::default(),
            uid_count: 0,
            uid_kinds: 0,
            uids: BudgetVec::new(pool),
            uid_kind: 0,
            uid_at: 0,
            heap: Heap::new(0),
            timestamp_scale: None,
            failed: false,
        })
    }
    pub(crate) fn timestamp_scale(&self) -> Option<u64> {
        self.timestamp_scale
    }
    fn retained_with_capacity(&self, capacity: usize) -> Result<usize> {
        capacity
            .checked_mul(size_of::<Node>())
            .and_then(|n| n.checked_add(self.raw.retained_capacity()))
            .and_then(|n| n.checked_add(size_of::<Document>() + 2 * size_of::<usize>()))
            .and_then(|n| n.checked_add(self.raw.owner_overhead_bound()))
            .ok_or(Error::Overflow)
    }
    /// The payload of node `index` in `raw`, this job's source.
    fn range(&self, raw: &[u8], index: usize) -> Result<Range<usize>> {
        if index == 0 {
            return Ok(0..raw.len());
        }
        let at = self.nodes.as_slice()[index].header as usize;
        let head = ebml::header(&raw[at..])?;
        let Some(size) = head.size else {
            return Err(Error::Invalid("unknown metadata child size"));
        };
        let start = at.checked_add(head.len).ok_or(Error::Overflow)?;
        let end = start
            .checked_add(usize::try_from(size).map_err(|_| Error::Overflow)?)
            .ok_or(Error::Overflow)?;
        if end > raw.len() {
            return Err(Error::Truncated);
        }
        Ok(start..end)
    }
    fn uint(&self, raw: &[u8], index: usize) -> Result<u64> {
        let value = &raw[self.range(raw, index)?];
        if value.is_empty() {
            Ok(default_uint(u64::from(self.nodes.as_slice()[index].id)))
        } else {
            ebml::uint(value)
        }
    }
    fn collect(
        &self,
        raw: &[u8],
        singletons: u64,
        child: usize,
        fields: &mut Fields,
    ) -> Result<()> {
        let id = u64::from(self.nodes.as_slice()[child].id);
        let field = bit(id);
        // A child that may occur once counts at its first occurrence (RFC 8794 §12).
        if fields.presence.contains_any(singletons & field) {
            return Ok(());
        }
        fields.presence.insert(field);
        match id {
            CHAPTER_TIME_START => fields.start = Some(self.uint(raw, child)?),
            CHAPTER_TIME_END => fields.end = Some(self.uint(raw, child)?),
            EDITION_FLAG_ORDERED => fields.ordered = Some(self.uint(raw, child)?),
            _ => (),
        }
        Ok(())
    }
    /// The context of the innermost Edition or chapter being validated.
    fn validation_context(&self) -> Result<Context> {
        if self.stack_len == 0 {
            return Ok(NO_CONTEXT);
        }
        // Matching the top of a sliced live stack adds up to 0.61701% media instructions.
        let Some(Frame::Validate { context, .. }) = &self.stack[self.stack_len - 1] else {
            return Err(Error::Invalid("missing metadata validation context"));
        };
        Ok(*context)
    }
    pub(crate) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<SharedDocument>> {
        if self.failed {
            return Err(Error::Invalid(
                "metadata job requires replacement after error",
            ));
        }
        crate::step::finish_job_step!(self, ParseStep, self.advance(work, cancel))
    }
    /// Runs the phases from a local copy of the phase, so that one node's
    /// transitions dispatch from a register, and stores it on every return.
    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<SharedDocument>> {
        let mut phase = self.phase;
        let result = self.run(&mut phase, work, cancel);
        self.phase = phase;
        match result {
            Err(Error::Invalid(reason))
                if matches!(phase, Phase::NodeKind)
                    || matches!(phase, Phase::Text) && matches!(self.leaf, LeafCheck::Text(_)) =>
            {
                self.try_repeated_leaf(reason, work, cancel)
            }
            other => other,
        }
    }

    // Check sibling occurrences only when a leaf value cannot be decoded.
    // A per-child occurrence mask adds up to 5.27697% media instructions.
    #[cold]
    #[inline(never)]
    fn try_repeated_leaf(
        &mut self,
        reason: &'static str,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<SharedDocument>> {
        let node = self.nodes.as_slice()[usize::from(self.pending_index)];
        let parent = usize::from(node.parent);
        if let Some(container) = self.nodes.as_slice().get(parent)
            && singleton_mask(u64::from(container.id)) & bit(u64::from(node.id)) != 0
        {
            let mut proof = DuplicateLeaf {
                next: parent + 1,
                reason,
            };
            if proof.step(self.nodes.as_mut_slice(), self.pending_index, work, cancel)? {
                self.phase = Phase::Parse;
            } else {
                self.leaf = LeafCheck::Repeated(proof);
                self.phase = Phase::Text;
            }
            return Ok(ParseStep::Yield);
        }
        Err(Error::Invalid(reason))
    }

    // Extracting the node-kind and rule phases into inline functions costs up to 15.064% more instructions.
    fn run(
        &mut self,
        phase: &mut Phase,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<SharedDocument>> {
        let raw: &[u8] = &self.raw;
        'document: loop {
            if let Some((replacement, copied)) = &mut self.growth {
                check(cancel)?;
                if *copied < self.nodes.len() {
                    let count = work.take((self.nodes.len() - *copied).min(64) as u64) as usize;
                    if count == 0 {
                        return Ok(ParseStep::Yield);
                    }
                    replacement
                        .try_extend_from_slice(&self.nodes.as_slice()[*copied..*copied + count])?;
                    *copied += count;
                    continue;
                }
                if let Some((replacement, _)) = self.growth.take() {
                    self.nodes = replacement;
                }
            }
            loop {
                check(cancel)?;
                match *phase {
                    Phase::Owner => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        self.owner
                            .resize_to(size_of::<Document>() + 2 * size_of::<usize>())?;
                        *phase = Phase::NodeReserve;
                    }
                    Phase::NodeReserve => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        if self.nodes.len() >= self.node_limit {
                            return Err(Error::Policy("metadata nodes"));
                        }
                        if self.nodes.len() < self.nodes.capacity() {
                            *phase = Phase::NodeAppend;
                            continue;
                        }
                        let initial = (raw.len() / 2 + 1).min(8);
                        let target = self
                            .nodes
                            .len()
                            .saturating_mul(2)
                            .max(initial)
                            .min(self.node_limit);
                        let lower = target
                            .checked_mul(size_of::<Node>())
                            .and_then(|n| n.checked_add(self.raw.retained_capacity()))
                            .and_then(|n| {
                                n.checked_add(size_of::<Document>() + 2 * size_of::<usize>())
                            })
                            .ok_or(Error::Overflow)?;
                        crate::step::check_metadata_bytes(lower, self.storage_limit)?;
                        let mut replacement = BudgetVec::new(&self.pool);
                        replacement.try_reserve_exact(target)?;
                        crate::step::check_metadata_bytes(
                            self.retained_with_capacity(replacement.capacity())?,
                            self.storage_limit,
                        )?;
                        self.growth = Some((replacement, 0));
                        *phase = Phase::NodeAppend;
                        continue 'document;
                    }
                    Phase::NodeAppend => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        self.pending_index =
                            u16::try_from(self.nodes.len()).map_err(|_| Error::Overflow)?;
                        self.nodes
                            .try_push(self.pending)
                            .map_err(|error| error.error)?;
                        *phase = Phase::NodeKind;
                    }
                    Phase::NodeKind => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        let index = usize::from(self.pending_index);
                        let id = u64::from(self.nodes.as_slice()[index].id);
                        if master(id) {
                            // The new frame's depth is its stack index.
                            if self.stack_len > self.depth_limit {
                                return Err(Error::Policy("metadata nesting"));
                            }
                            self.stack[self.stack_len] = Some(Frame::Parse {
                                node: self.pending_index,
                                cursor: ChildCursor::new(self.pending_range.clone()),
                                uid: match id {
                                    ATTACHED_FILE => FILE_UID,
                                    CHAPTER_ATOM => CHAPTER_UID,
                                    EDITION_ENTRY => EDITION_UID,
                                    _ => 0,
                                },
                                seen_uid: false,
                            });
                            self.stack_len += 1;
                            *phase = Phase::Parse;
                            continue;
                        }
                        let payload = &raw[self.pending_range.clone()];
                        if unsigned(id) {
                            let value = if payload.is_empty() {
                                default_uint(id)
                            } else {
                                ebml::uint(payload)?
                            };
                            if id == TIMESTAMP_SCALE
                                && self.timestamp_scale.is_none()
                                && self.nodes.as_slice()[index].parent == 0
                                && u64::from(self.nodes.as_slice()[0].id) == INFO
                            {
                                self.timestamp_scale = Some(value);
                            }
                            if boolean(id) && value > 1 {
                                return Err(Error::Invalid("metadata boolean"));
                            }
                            if matches!(
                                id,
                                FILE_UID
                                    | CHAPTER_UID
                                    | EDITION_UID
                                    | CHAPTER_SEGMENT_EDITION_UID
                                    | TARGET_TYPE_VALUE
                            ) && value == 0
                            {
                                return Err(Error::Invalid("zero metadata UID/type"));
                            }
                            if id == CHAP_PROCESS_TIME && value > 2 {
                                return Err(Error::Invalid("chapter process time"));
                            }
                        }
                        // Count the UID namespaces that need duplicate validation.
                        let uid_kind = match id {
                            FILE_UID => 1,
                            CHAPTER_UID => 2,
                            EDITION_UID => 4,
                            _ => 0,
                        };
                        if uid_kind != 0 {
                            self.uid_count =
                                self.uid_count.checked_add(1).ok_or(Error::Overflow)?;
                            self.uid_kinds |= uid_kind;
                        }
                        if id == DURATION {
                            let value = ebml::float(payload, 0., "metadata float width")?;
                            if !value.is_finite() || value <= 0. {
                                return Err(Error::Invalid("Segment duration range"));
                            }
                        }
                        if id == DATE_UTC && !matches!(payload.len(), 0 | 8) {
                            return Err(Error::Invalid("DateUTC width"));
                        }
                        if id == CHAPTER_SEGMENT_UUID && payload.len() != 16 {
                            return Err(Error::Invalid("chapter SegmentUUID length"));
                        }
                        if id == FILE_DATA {
                            self.attachment_bytes = self
                                .attachment_bytes
                                .checked_add(payload.len())
                                .ok_or(Error::Overflow)?;
                            crate::step::check_metadata_bytes(
                                self.attachment_bytes,
                                self.attachment_limit,
                            )?;
                        }
                        if utf8(id) || ascii(id) {
                            self.leaf = LeafCheck::Text(TextCheck::new(
                                raw,
                                self.pending_range.clone(),
                                ascii(id),
                            )?);
                            *phase = Phase::Text;
                        } else {
                            let next =
                                u16::try_from(self.nodes.len()).map_err(|_| Error::Overflow)?;
                            self.nodes.as_mut_slice()[index].next = next;
                            *phase = Phase::Parse;
                        }
                    }
                    Phase::Text => match &mut self.leaf {
                        LeafCheck::Text(text) => match text.step(raw, work, cancel)? {
                            ParseStep::Event(_) => {
                                let next =
                                    u16::try_from(self.nodes.len()).map_err(|_| Error::Overflow)?;
                                self.nodes.as_mut_slice()[usize::from(self.pending_index)].next =
                                    next;
                                *phase = Phase::Parse;
                            }
                            other => return crate::step::pending(other),
                        },
                        LeafCheck::Repeated(proof) => {
                            if !proof.step(
                                self.nodes.as_mut_slice(),
                                self.pending_index,
                                work,
                                cancel,
                            )? {
                                return Ok(ParseStep::Yield);
                            }
                            *phase = Phase::Parse;
                        }
                    },
                    Phase::Parse => {
                        // Matching the top of a sliced live stack adds up to 0.61701% media instructions.
                        let Some(Frame::Parse {
                            node,
                            cursor,
                            uid,
                            seen_uid,
                        }) = &mut self.stack[self.stack_len - 1]
                        else {
                            return Err(Error::Invalid("missing metadata parse frame"));
                        };
                        match cursor.step(raw, work, cancel) {
                            Err(Error::Invalid("unknown size inside metadata")) => {
                                return Err(Error::Invalid("unknown metadata child size"));
                            }
                            Err(error) => return Err(error),
                            Ok(ChildStep::Yield) => return Ok(ParseStep::Yield),
                            Ok(ChildStep::End) => {
                                if !work.try_charge(1) {
                                    return Ok(ParseStep::Yield);
                                }
                                let node = *node;
                                let next =
                                    u16::try_from(self.nodes.len()).map_err(|_| Error::Overflow)?;
                                self.nodes.as_mut_slice()[usize::from(node)].next = next;
                                self.stack_len -= 1;
                                self.stack[self.stack_len] = None;
                                if self.stack_len == 0 {
                                    *phase = Phase::ValidateStart;
                                }
                            }
                            Ok(ChildStep::Child(child)) => {
                                let mut id = child.id as u32;
                                if child.id == *uid && std::mem::replace(seen_uid, true) {
                                    id |= super::REPEATED_UID;
                                }
                                self.pending = Node {
                                    id,
                                    header: child.header as u32,
                                    next: 0,
                                    parent: *node,
                                };
                                self.pending_range = child.payload;
                                *phase = Phase::NodeReserve;
                            }
                        }
                    }
                    Phase::ValidateStart => {
                        if self.validate == self.nodes.len() {
                            self.uid_at = 0;
                            *phase = if self.uid_count == 0 {
                                Phase::Finish
                            } else {
                                Phase::UidReserve
                            };
                            continue;
                        }
                        if self.stack_len != 0 {
                            // Matching the top of a sliced live stack adds up to 0.61701% media instructions.
                            let Some(Frame::Validate { end, .. }) = &self.stack[self.stack_len - 1]
                            else {
                                return Err(Error::Invalid("missing metadata validation context"));
                            };
                            if usize::from(*end) <= self.validate {
                                if !work.try_charge(1) {
                                    return Ok(ParseStep::Yield);
                                }
                                self.stack_len -= 1;
                                self.stack[self.stack_len] = None;
                                continue;
                            }
                        }
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        // Scalar and opaque nodes have no parsed children or
                        // parent-field rules. NodeKind has already checked every
                        // scalar value. Keep one charged visit, the context-pop
                        // order above and the later complete UID validation.
                        if !master(u64::from(self.nodes.as_slice()[self.validate].id)) {
                            self.validate += 1;
                            continue;
                        }
                        self.fields = Fields::default();
                        self.child = self.validate + 1;
                        self.child_end = usize::from(self.nodes.as_slice()[self.validate].next);
                        *phase = Phase::ValidateChildren;
                    }
                    Phase::ValidateChildren => {
                        // One charged visit and one cancellation check per child, as
                        // one outer iteration per child would do, without re-dispatch.
                        let mut fields = self.fields;
                        let singletons =
                            singleton_mask(u64::from(self.nodes.as_slice()[self.validate].id));
                        let mut first = true;
                        while self.child < self.child_end {
                            if !first {
                                check(cancel)?;
                            }
                            first = false;
                            if !work.try_charge(1) {
                                self.fields = fields;
                                return Ok(ParseStep::Yield);
                            }
                            let result = self.collect(raw, singletons, self.child, &mut fields);
                            self.fields = fields;
                            result?;
                            self.child = usize::from(self.nodes.as_slice()[self.child].next);
                        }
                        if !first {
                            check(cancel)?;
                        }
                        *phase = Phase::ValidateRules;
                    }
                    Phase::ValidateRules => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        let id = u64::from(self.nodes.as_slice()[self.validate].id);
                        let fields = self.fields;
                        match id {
                            ATTACHMENTS => require(fields, &[ATTACHED_FILE])?,
                            CHAPTERS => require(fields, &[EDITION_ENTRY])?,
                            TAGS => require(fields, &[TAG])?,
                            ATTACHED_FILE => {
                                require(
                                    fields,
                                    &[FILE_UID, FILE_NAME, FILE_MEDIA_TYPE, FILE_DATA],
                                )?;
                            }
                            EDITION_ENTRY => {
                                require(fields, &[CHAPTER_ATOM])?;
                                self.opened = Context {
                                    ordered: fields.ordered == Some(1),
                                    ..NO_CONTEXT
                                };
                            }
                            CHAPTER_ATOM => {
                                require(fields, &[CHAPTER_UID])?;
                                let Some(start) = fields.start else {
                                    return Err(Error::Invalid("missing metadata field"));
                                };
                                if fields.end.is_some_and(|end| end < start) {
                                    return Err(Error::Invalid("chapter time range"));
                                }
                                if fields
                                    .presence
                                    .contains_any(bit(CHAPTER_SEGMENT_EDITION_UID))
                                {
                                    require(fields, &[CHAPTER_SEGMENT_UUID])?;
                                }
                                let context = self.validation_context()?;
                                if start < context.lower || start > context.upper {
                                    return Err(Error::Invalid("nested chapter time range"));
                                }
                                if context.ordered
                                    && !fields.presence.contains_any(bit(CHAPTER_ATOM))
                                {
                                    require(fields, &[CHAPTER_TIME_END])?;
                                }
                                self.opened = Context {
                                    lower: context.lower.max(start),
                                    upper: context.upper.min(fields.end.unwrap_or(u64::MAX)),
                                    ordered: context.ordered,
                                };
                            }
                            CHAPTER_DISPLAY => require(fields, &[CHAP_STRING])?,
                            TAG => require(fields, &[SIMPLE_TAG])?,
                            SIMPLE_TAG => {
                                require(fields, &[TAG_NAME])?;
                                if fields.presence.contains_any(bit(TAG_STRING))
                                    && fields.presence.contains_any(bit(TAG_BINARY))
                                {
                                    return Err(Error::Invalid("text and binary tag"));
                                }
                            }
                            CHAP_PROCESS_COMMAND => {
                                require(fields, &[CHAP_PROCESS_TIME, CHAP_PROCESS_DATA])?;
                            }
                            _ => (),
                        }
                        if matches!(id, EDITION_ENTRY | CHAPTER_ATOM)
                            && usize::from(self.nodes.as_slice()[self.validate].next)
                                > self.validate + 1
                        {
                            *phase = Phase::ValidateContext;
                        } else {
                            self.validate += 1;
                            *phase = Phase::ValidateStart;
                        }
                    }
                    Phase::ValidateContext => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        let node = self.nodes.as_slice()[self.validate];
                        if self.stack_len == self.stack.len() {
                            return Err(Error::Policy("metadata nesting"));
                        }
                        self.stack[self.stack_len] = Some(Frame::Validate {
                            end: node.next,
                            context: self.opened,
                        });
                        self.stack_len += 1;
                        self.validate += 1;
                        *phase = Phase::ValidateStart;
                    }
                    Phase::UidReserve => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        let workspace = self
                            .uid_count
                            .checked_mul(size_of::<u64>())
                            .ok_or(Error::Overflow)?;
                        crate::step::check_metadata_bytes(
                            self.retained_with_capacity(self.nodes.capacity())?
                                .checked_add(workspace)
                                .ok_or(Error::Overflow)?,
                            self.storage_limit,
                        )?;
                        self.uids.try_reserve_exact(self.uid_count)?;
                        // Start with the first populated UID namespace.
                        self.uid_kind = self.uid_kinds.trailing_zeros() as usize;
                        self.uid_at = 0;
                        *phase = Phase::UidFill;
                    }
                    Phase::UidFill => {
                        // One charged visit and one cancellation check per node, as
                        // one outer iteration per node would do, without re-dispatch.
                        let kind = [FILE_UID, CHAPTER_UID, EDITION_UID][self.uid_kind];
                        let mut first = true;
                        while self.uid_at < self.nodes.len() {
                            if !first {
                                check(cancel)?;
                            }
                            first = false;
                            if !work.try_charge(1) {
                                return Ok(ParseStep::Yield);
                            }
                            if u64::from(self.nodes.as_slice()[self.uid_at].id) == kind {
                                let value = self.uint(raw, self.uid_at)?;
                                self.uids.try_push(value).map_err(|e| e.error)?;
                            }
                            self.uid_at += 1;
                        }
                        if !first {
                            check(cancel)?;
                        }
                        self.heap = Heap::new(self.uids.len());
                        *phase = Phase::UidSort;
                    }
                    Phase::UidSort => {
                        if !self.heap.step(self.uids.as_mut_slice(), work, cancel)? {
                            return Ok(ParseStep::Yield);
                        }
                        self.uid_at = 0;
                        *phase = Phase::UidCheck;
                    }
                    Phase::UidCheck => {
                        if self.uid_at + 1 >= self.uids.len() {
                            self.uid_kinds &= !(1_u8 << self.uid_kind);
                            if self.uid_kinds == 0 {
                                self.uids = BudgetVec::new(&self.pool);
                                *phase = Phase::Finish;
                            } else {
                                self.uid_kind = self.uid_kinds.trailing_zeros() as usize;
                                self.uid_at = 0;
                                self.uids.clear();
                                *phase = Phase::UidFill;
                            }
                            continue;
                        }
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        if self.uids.as_slice()[self.uid_at]
                            == self.uids.as_slice()[self.uid_at + 1]
                        {
                            return Err(Error::Invalid("duplicate metadata UID"));
                        }
                        self.uid_at += 1;
                    }
                    Phase::Finish => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        let nodes = std::mem::replace(&mut self.nodes, BudgetVec::new(&self.pool));
                        let charge =
                            std::mem::replace(&mut self.owner, Reservation::empty(&self.pool));
                        let document = Document {
                            raw: self.raw.clone(),
                            nodes,
                            attachment_bytes: self.attachment_bytes,
                            source_offset: self.source_offset,
                            _pool: self.pool.clone(),
                            owner_charge: charge,
                        };
                        *phase = Phase::Done;
                        return Ok(ParseStep::Event(SharedDocument(Arc::new(document))));
                    }
                    Phase::Done => return Ok(ParseStep::Finished),
                }
            }
        }
    }
}

/// Resumable heapsort for duplicate UID detection. Each work unit covers at
/// most one heap move and two comparisons.
#[derive(Debug, Clone, Copy)]
enum HeapPhase {
    Build,
    Sift {
        root: usize,
        end: usize,
        building: bool,
    },
    Extract,
    Done,
}
#[derive(Clone, Copy, Debug)]
pub(crate) struct Heap {
    build: usize,
    end: usize,
    phase: HeapPhase,
}
impl Heap {
    pub(crate) fn new(len: usize) -> Self {
        Self {
            build: len / 2,
            end: len,
            phase: HeapPhase::Build,
        }
    }
    pub(crate) fn step(
        &mut self,
        values: &mut [u64],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        // The phase stays local while the sort runs and is stored on every return.
        let mut phase = self.phase;
        let result = self.run(&mut phase, values, work, cancel);
        self.phase = phase;
        result
    }
    fn run(
        &mut self,
        phase: &mut HeapPhase,
        values: &mut [u64],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        loop {
            check(cancel)?;
            match *phase {
                HeapPhase::Build => {
                    if self.build == 0 {
                        *phase = HeapPhase::Extract;
                        continue;
                    }
                    if !work.try_charge(1) {
                        return Ok(false);
                    }
                    self.build -= 1;
                    *phase = HeapPhase::Sift {
                        root: self.build,
                        end: values.len(),
                        building: true,
                    };
                }
                HeapPhase::Sift {
                    root,
                    end,
                    building,
                } => {
                    let left = root
                        .checked_mul(2)
                        .and_then(|n| n.checked_add(1))
                        .ok_or(Error::Overflow)?;
                    if left >= end {
                        *phase = if building {
                            HeapPhase::Build
                        } else {
                            HeapPhase::Extract
                        };
                        continue;
                    }
                    if !work.try_charge(1) {
                        return Ok(false);
                    }
                    let child = if left + 1 < end && values[left + 1] > values[left] {
                        left + 1
                    } else {
                        left
                    };
                    if values[child] > values[root] {
                        values.swap(root, child);
                        *phase = HeapPhase::Sift {
                            root: child,
                            end,
                            building,
                        };
                    } else {
                        *phase = if building {
                            HeapPhase::Build
                        } else {
                            HeapPhase::Extract
                        };
                    }
                }
                HeapPhase::Extract => {
                    if self.end <= 1 {
                        *phase = HeapPhase::Done;
                        continue;
                    }
                    if !work.try_charge(1) {
                        return Ok(false);
                    }
                    self.end -= 1;
                    values.swap(0, self.end);
                    *phase = HeapPhase::Sift {
                        root: 0,
                        end: self.end,
                        building: false,
                    };
                }
                HeapPhase::Done => return Ok(true),
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CatalogueCommit {
    pub document: SharedDocument,
    pub structural_bytes: usize,
    pub timestamp_scale: Option<u64>,
}

/// The next catalogue capacity, if inserting requires an allocation.
#[inline(always)]
fn catalogue_growth(catalogue: &Catalogue, storage_limit: usize) -> Result<Option<usize>> {
    const MAX_DOCUMENTS: usize = 256;
    let documents = catalogue.documents.len();
    if documents >= MAX_DOCUMENTS {
        return Err(Error::Policy("metadata documents"));
    }
    if documents < catalogue.documents.capacity() {
        return Ok(None);
    }
    let target = documents.checked_add(1).ok_or(Error::Overflow)?;
    let pointers = target
        .checked_mul(size_of::<SharedDocument>())
        .ok_or(Error::Overflow)?;
    crate::step::check_metadata_bytes(
        catalogue
            .retained
            .checked_add(pointers)
            .ok_or(Error::Overflow)?,
        storage_limit,
    )?;
    Ok(Some(target))
}

#[derive(Debug)]
pub(crate) struct CataloguePrepareJob {
    replacement: Option<BudgetVec<SharedDocument>>,
    at: usize,
    ready: bool,
}
impl CataloguePrepareJob {
    pub(crate) fn new() -> Self {
        Self {
            replacement: None,
            at: 0,
            ready: false,
        }
    }
    pub(crate) fn step(
        &mut self,
        catalogue: &mut Catalogue,
        limits: crate::Limits,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<usize>> {
        loop {
            check(cancel)?;
            if self.ready {
                return Ok(ParseStep::Event(crate::step::byte_allowance(
                    limits.metadata_storage_bytes,
                    catalogue.retained_bytes(),
                )?));
            }
            let copied = self.at == catalogue.documents.len();
            if let Some(replacement) = self.replacement.take_if(|_| copied) {
                catalogue.documents = replacement;
                self.ready = true;
                continue;
            }
            if let Some(replacement) = &mut self.replacement {
                if !work.try_charge(1) {
                    return Ok(ParseStep::Yield);
                }
                replacement
                    .try_push(catalogue.documents[self.at].clone())
                    .map_err(|e| e.error)?;
                self.at += 1;
                continue;
            }
            if !work.try_charge(1) {
                return Ok(ParseStep::Yield);
            }
            let Some(target) = catalogue_growth(catalogue, limits.metadata_storage_bytes)? else {
                self.ready = true;
                continue;
            };
            let mut replacement = BudgetVec::new(&catalogue.pool);
            replacement.try_reserve_exact(target)?;
            self.replacement = Some(replacement);
        }
    }
}
/// Where the commit of a document to the catalogue stands. The document job
/// runs in `CatalogueJob::job` between Copy and Commit.
#[derive(Debug)]
enum CommitPhase {
    /// Refusing a second Attachments document.
    Duplicate,
    /// Making room in the catalogue for one more document.
    Prepare,
    /// Copying the catalogue into the larger `replacement`.
    Copy,
    /// Adding the validated document to the catalogue.
    Commit(SharedDocument),
    Done,
}
#[derive(Debug)]
pub(crate) struct CatalogueJob {
    kind: u64,
    raw: SharedBytes,
    structural_limit: usize,
    source_offset: Option<u64>,
    limits: crate::Limits,
    pool: Budget,
    phase: CommitPhase,
    at: usize,
    // Reusing the entire preparation job adds up to 2.129% instructions when reading many chapters.
    replacement: BudgetVec<SharedDocument>,
    /// The document job; it finishes before the phase goes on.
    job: Option<DocumentJob>,
    timestamp_scale: Option<u64>,
    failed: bool,
}
impl CatalogueJob {
    pub(crate) fn new(
        kind: u64,
        raw: SharedBytes,
        structural_limit: usize,
        source_offset: Option<u64>,
        limits: crate::Limits,
        pool: &Budget,
    ) -> Result<Self> {
        if !raw.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        Ok(Self {
            kind,
            raw,
            structural_limit,
            source_offset,
            limits,
            pool: pool.clone(),
            phase: CommitPhase::Duplicate,
            at: 0,
            replacement: BudgetVec::new(pool),
            job: None,
            timestamp_scale: None,
            failed: false,
        })
    }
    pub(crate) fn step(
        &mut self,
        catalogue: &mut Catalogue,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<CatalogueCommit>> {
        if self.failed {
            return Err(Error::Invalid(
                "catalogue job requires replacement after error",
            ));
        }
        if !catalogue.pool.same_pool(&self.pool) {
            return Err(Error::ForeignPool);
        }
        crate::step::finish_job_step!(self, ParseStep, self.advance(catalogue, work, cancel))
    }
    fn advance(
        &mut self,
        catalogue: &mut Catalogue,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<CatalogueCommit>> {
        loop {
            check(cancel)?;
            if let Some(job) = &mut self.job {
                match job.step(work, cancel)? {
                    ParseStep::Event(document) => {
                        self.timestamp_scale = job.timestamp_scale();
                        self.job = None;
                        self.phase = CommitPhase::Commit(document);
                        continue;
                    }
                    other => return crate::step::pending(other),
                }
            }
            match &mut self.phase {
                CommitPhase::Duplicate => {
                    if self.at == catalogue.documents.len() {
                        self.phase = CommitPhase::Prepare;
                        continue;
                    }
                    if !work.try_charge(1) {
                        return Ok(ParseStep::Yield);
                    }
                    if self.kind == ATTACHMENTS
                        && catalogue.documents[self.at].kind() == ATTACHMENTS
                    {
                        return Err(Error::Invalid("duplicate Attachments"));
                    }
                    self.at += 1;
                }
                CommitPhase::Prepare => {
                    if !work.try_charge(1) {
                        return Ok(ParseStep::Yield);
                    }
                    if let Some(target) =
                        catalogue_growth(catalogue, self.limits.metadata_storage_bytes)?
                    {
                        self.replacement.try_reserve_exact(target)?;
                        self.at = 0;
                        self.phase = CommitPhase::Copy;
                        continue;
                    }
                    self.start_document(catalogue)?;
                }
                CommitPhase::Copy => {
                    if self.at == catalogue.documents.len() {
                        // Old shared handles have fixed-size drop; document/data
                        // owners stay retained by the copied handles. At most the
                        // explicit 256-document policy can be present here.
                        let replacement =
                            std::mem::replace(&mut self.replacement, BudgetVec::new(&self.pool));
                        catalogue.documents = replacement;
                        self.start_document(catalogue)?;
                        continue;
                    }
                    if !work.try_charge(1) {
                        return Ok(ParseStep::Yield);
                    }
                    self.replacement
                        .try_push(catalogue.documents[self.at].clone())
                        .map_err(|e| e.error)?;
                    self.at += 1;
                }
                CommitPhase::Commit(document) => {
                    if !work.try_charge(1) {
                        return Ok(ParseStep::Yield);
                    }
                    let structural_bytes = document
                        .raw
                        .len()
                        .checked_sub(document.attachment_bytes)
                        .ok_or(Error::Overflow)?;
                    crate::step::check_metadata_bytes(structural_bytes, self.structural_limit)?;
                    let nodes = catalogue
                        .nodes
                        .checked_add(document.node_count())
                        .ok_or(Error::Overflow)?;
                    let attachments = catalogue
                        .attachments
                        .checked_add(document.attachment_bytes)
                        .ok_or(Error::Overflow)?;
                    let retained = catalogue
                        .retained
                        .checked_add(document.retained_bytes())
                        .ok_or(Error::Overflow)?;
                    catalogue
                        .documents
                        .try_push(document.clone())
                        .map_err(|error| error.error)?;
                    catalogue.nodes = nodes;
                    catalogue.attachments = attachments;
                    catalogue.retained = retained;
                    let result = CatalogueCommit {
                        document: document.clone(),
                        structural_bytes,
                        timestamp_scale: self.timestamp_scale,
                    };
                    self.phase = CommitPhase::Done;
                    return Ok(ParseStep::Event(result));
                }
                CommitPhase::Done => return Ok(ParseStep::Finished),
            }
        }
    }
    fn start_document(&mut self, catalogue: &Catalogue) -> Result<()> {
        let storage = crate::step::byte_allowance(
            self.limits.metadata_storage_bytes,
            catalogue.retained_bytes(),
        )?;
        let nodes = self
            .limits
            .metadata_nodes
            .checked_sub(catalogue.nodes)
            .ok_or(Error::Policy("metadata nodes"))?;
        let attachments =
            crate::step::byte_allowance(self.limits.attachment_bytes, catalogue.attachments)?;
        self.job = Some(DocumentJob::new(
            self.kind,
            self.raw.clone(),
            DocumentLimits {
                node_limit: nodes,
                depth_limit: self.limits.metadata_depth,
                storage_limit: storage,
                attachment_limit: attachments,
            },
            self.source_offset,
            &self.pool,
        )?);
        Ok(())
    }
}

impl SharedDocument {
    pub(crate) fn shares_owner_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub(crate) fn structure_storage_bytes(&self) -> Result<usize> {
        self.nodes
            .capacity()
            .checked_mul(size_of::<Node>())
            .and_then(|bytes| bytes.checked_add(self.owner_charge.bytes()))
            .ok_or(Error::Overflow)
    }
}
impl crate::storage::usage::Storage for SharedDocument {
    fn storage_slots(&self) -> Result<usize> {
        Ok(2)
    }
    fn storage_owner(&self, index: usize) -> Result<Option<crate::storage::usage::Owner>> {
        match index {
            0 => Ok(Some(crate::storage::usage::Owner::Document(self.clone()))),
            1 => crate::storage::usage::Storage::storage_owner(&self.raw, 0),
            _ => Ok(None),
        }
    }
}
crate::storage::usage::storage!(Catalogue, |s| [
    s.documents,
    crate::storage::usage::Documents(&s.documents)
]);
crate::storage::usage::storage!(DocumentJob, |s| [
    s.raw,
    s.nodes,
    s.owner,
    s.growth.as_ref().map(|(buffer, _)| buffer),
    s.uids
]);
crate::storage::usage::storage!(CataloguePrepareJob, |s| [
    s.replacement,
    crate::storage::usage::Documents(s.replacement.as_ref().map_or(&[][..], BudgetVec::as_slice))
]);
crate::storage::usage::storage!(CatalogueCommit, |s| [s.document]);
crate::storage::usage::storage!(CatalogueJob, |s| [
    s.raw,
    s.replacement,
    crate::storage::usage::Documents(s.replacement.as_slice()),
    s.job,
    s.phase
]);
/// The validated document waiting for its commit.
impl crate::storage::usage::Storage for CommitPhase {
    fn storage_slots(&self) -> Result<usize> {
        match self {
            Self::Commit(document) => document.storage_slots(),
            _ => Ok(0),
        }
    }
    fn storage_owner(&self, index: usize) -> Result<Option<crate::storage::usage::Owner>> {
        match self {
            Self::Commit(document) => document.storage_owner(index),
            _ => Ok(None),
        }
    }
}
