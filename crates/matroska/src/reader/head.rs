//! Bounded EBML document and SeekHead syntax. No blocking parser calls.
use crate::ebml::{self, ChildCursor, ChildStep, Occurrences};
use crate::ids::{
    DOC_TYPE, DOC_TYPE_READ_VERSION, EBML_MAX_ID_LENGTH, EBML_MAX_SIZE_LENGTH, EBML_READ_VERSION,
    SEEK, SEEK_ID, SEEK_POSITION,
};
use crate::step::{ParseStep, check};
use crate::storage::{SharedBytes, copy_vec::CopyVec};
use crate::{Error, Result};
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, BudgetVec, WorkBudget};

const MAX_METADATA_SEEK_TARGETS: usize = 256;

const TYPE_SEEN: u16 = 1;
const DOC_READ_VERSION_SEEN: u16 = 1 << 1;
const EBML_READ_VERSION_SEEN: u16 = 1 << 2;
const ID_LENGTH_SEEN: u16 = 1 << 3;
const SIZE_LENGTH_SEEN: u16 = 1 << 4;

/// The document type an EBML header declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocType {
    /// `matroska`.
    Matroska,
    /// `webm`, the subset of Matroska for the Web.
    WebM,
}

impl DocType {
    fn from_element(bytes: &[u8]) -> Option<Self> {
        // Inspect at most the supported name and its terminator (RFC 8794 §13).
        let matches = |name: &[u8]| matches!(bytes.strip_prefix(name), Some([] | [0, ..]));
        if matches(b"matroska") {
            Some(Self::Matroska)
        } else if matches(b"webm") {
            Some(Self::WebM)
        } else {
            None
        }
    }
}

#[derive(Debug)]
pub(super) struct EbmlJob {
    source: SharedBytes,
    cursor: ChildCursor,
    doctype: Option<DocType>,
    // The single-occurrence children read so far, one bit each.
    seen: Occurrences,
}
impl EbmlJob {
    /// The EBML header element's data.
    pub(super) fn source(&self) -> &SharedBytes {
        &self.source
    }
    pub(super) fn new(source: SharedBytes) -> Self {
        let end = source.len();
        Self {
            source,
            cursor: ChildCursor::new(0..end),
            doctype: None,
            seen: Occurrences::default(),
        }
    }
    pub(super) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<DocType>> {
        // The occurrence bits stay in a register while the children are read.
        let mut seen = self.seen;
        let result = self.read(&mut seen, work, cancel);
        self.seen = seen;
        result
    }
    fn read(
        &mut self,
        seen: &mut Occurrences,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<DocType>> {
        loop {
            check(cancel)?;
            match self.cursor.step(&self.source, work, cancel)? {
                ChildStep::Yield => return Ok(ParseStep::Yield),
                ChildStep::End => {
                    return Ok(ParseStep::Event(
                        self.doctype.ok_or(Error::Unsupported("document type"))?,
                    ));
                }
                ChildStep::Child(child) => {
                    let bytes = &self.source[child.payload];
                    match child.id {
                        DOC_TYPE if seen.first(TYPE_SEEN) => {
                            self.doctype = DocType::from_element(bytes);
                        }
                        DOC_TYPE_READ_VERSION
                            if seen.first(DOC_READ_VERSION_SEEN) && ebml::uint(bytes)? > 4 =>
                        {
                            return Err(Error::Unsupported("DocTypeReadVersion"));
                        }
                        EBML_READ_VERSION
                            if seen.first(EBML_READ_VERSION_SEEN) && ebml::uint(bytes)? > 1 =>
                        {
                            return Err(Error::Unsupported("EBMLReadVersion"));
                        }
                        EBML_MAX_ID_LENGTH
                            if seen.first(ID_LENGTH_SEEN) && ebml::uint(bytes)? > 4 =>
                        {
                            return Err(Error::Unsupported("EBML ID width"));
                        }
                        EBML_MAX_SIZE_LENGTH
                            if seen.first(SIZE_LENGTH_SEEN) && ebml::uint(bytes)? > 8 =>
                        {
                            return Err(Error::Unsupported("EBML size width"));
                        }
                        _ => (),
                    }
                }
            }
        }
    }
}
#[derive(Debug)]
enum Phase {
    Root,
    Entry {
        cursor: ChildCursor,
        identifier: Option<u64>,
        position: Option<u64>,
    },
    Push,
    Done,
}
#[derive(Debug)]
pub(crate) struct SeekHeadJob {
    source: SharedBytes,
    root: ChildCursor,
    segment: u64,
    old_count: usize,
    output: CopyVec<(u64, u64)>,
    phase: Phase,
}
impl SeekHeadJob {
    /// The SeekHead element's data.
    pub(crate) fn source(&self) -> &SharedBytes {
        &self.source
    }
    pub(crate) fn new(source: SharedBytes, segment: u64, old_count: usize, pool: &Budget) -> Self {
        let end = source.len();
        Self {
            source,
            root: ChildCursor::new(0..end),
            segment,
            old_count,
            output: CopyVec::new(pool),
            phase: Phase::Root,
        }
    }
    pub(crate) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<BudgetVec<(u64, u64)>>> {
        loop {
            check(cancel)?;
            match &mut self.phase {
                Phase::Root => match self.root.step(&self.source, work, cancel)? {
                    ChildStep::Yield => return Ok(ParseStep::Yield),
                    ChildStep::End => {
                        let output = self.output.take()?;
                        self.phase = Phase::Done;
                        return Ok(ParseStep::Event(output));
                    }
                    ChildStep::Child(child) => {
                        if child.id == SEEK {
                            self.phase = Phase::Entry {
                                cursor: ChildCursor::new(child.payload),
                                identifier: None,
                                position: None,
                            };
                        }
                    }
                },
                Phase::Entry {
                    cursor,
                    identifier,
                    position,
                } => match cursor.step(&self.source, work, cancel)? {
                    ChildStep::Yield => return Ok(ParseStep::Yield),
                    ChildStep::Child(child) => match child.id {
                        // A repeated SeekID or SeekPosition is passed over (RFC 8794 §12).
                        SEEK_ID if identifier.is_none() => {
                            let bytes = (&self.source[child.payload])
                                .try_into()
                                .map_err(|_| Error::Invalid("SeekID width"))?;
                            *identifier = Some(u64::from(u32::from_be_bytes(bytes)));
                        }
                        SEEK_POSITION if position.is_none() => {
                            *position = Some(ebml::uint(&self.source[child.payload])?);
                        }
                        _ => (),
                    },
                    ChildStep::End => {
                        let (id, relative) = identifier
                            .zip(*position)
                            .ok_or(Error::Invalid("incomplete Seek entry"))?;
                        if crate::metadata::is_segment_metadata(id) {
                            if self
                                .old_count
                                .checked_add(self.output.len())
                                .ok_or(Error::Overflow)?
                                >= MAX_METADATA_SEEK_TARGETS
                            {
                                return Err(Error::Policy("metadata seek targets"));
                            }
                            self.output.push((
                                id,
                                self.segment.checked_add(relative).ok_or(Error::Overflow)?,
                            ))?;
                            self.phase = Phase::Push;
                        } else {
                            self.phase = Phase::Root;
                        }
                    }
                },
                Phase::Push => match self.output.step(work, cancel)? {
                    ParseStep::Event(()) => self.phase = Phase::Root,
                    other => return crate::step::pending(other),
                },
                Phase::Done => return Ok(ParseStep::Finished),
            }
        }
    }
}

crate::storage::usage::storage!(EbmlJob, |s| [s.source]);
crate::storage::usage::storage!(SeekHeadJob, |s| [s.source, s.output]);
