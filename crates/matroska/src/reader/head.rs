//! Bounded EBML document and SeekHead syntax. No blocking parser calls.
use crate::compat::block_additions::BlockAdditionContainer;
use crate::ebml::{self, ChildCursor, ChildStep, once};
use crate::step::{ParseStep, Required, check};
use crate::storage::{SharedBytes, copy_vec::CopyVec};
use crate::{Error, Result};
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, BudgetVec, WorkBudget};

const MAX_METADATA_SEEK_TARGETS: usize = 256;

#[derive(Debug)]
pub(crate) struct EbmlJob {
    source: SharedBytes,
    cursor: ChildCursor,
    doctype: Option<BlockAdditionContainer>,
    // The single-occurrence children read so far, one bit each (`once`).
    seen: u16,
}
impl EbmlJob {
    /// The EBML header element's data.
    pub(crate) fn source(&self) -> &SharedBytes {
        &self.source
    }
    pub(crate) fn new(source: SharedBytes) -> Self {
        let end = source.len();
        Self {
            source,
            cursor: ChildCursor::new(0..end),
            doctype: None,
            seen: 0,
        }
    }
    pub(crate) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<BlockAdditionContainer>> {
        // The occurrence bits stay in a register while the children are read.
        let mut seen = self.seen;
        let result = self.read(&mut seen, work, cancel);
        self.seen = seen;
        result
    }
    fn read(
        &mut self,
        seen: &mut u16,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<BlockAdditionContainer>> {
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
                        0x4282 if once(seen, 0) => {
                            self.doctype = match bytes {
                                b"matroska" => Some(BlockAdditionContainer::Matroska),
                                b"webm" => Some(BlockAdditionContainer::WebM),
                                _ => None,
                            };
                        }
                        0x4285 if once(seen, 1) && ebml::uint(bytes)? > 4 => {
                            return Err(Error::Unsupported("DocTypeReadVersion"));
                        }
                        0x42f7 if once(seen, 2) && ebml::uint(bytes)? > 1 => {
                            return Err(Error::Unsupported("EBMLReadVersion"));
                        }
                        0x42f2 if once(seen, 3) && ebml::uint(bytes)? > 4 => {
                            return Err(Error::Unsupported("EBML ID width"));
                        }
                        0x42f3 if once(seen, 4) && ebml::uint(bytes)? > 8 => {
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
                        if child.id == 0x4dbb {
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
                        0x53ab if identifier.is_none() => {
                            *identifier = Some(ebml::uint(&self.source[child.payload])?);
                        }
                        0x53ac if position.is_none() => {
                            *position = Some(ebml::uint(&self.source[child.payload])?);
                        }
                        _ => (),
                    },
                    ChildStep::End => {
                        let (id, relative) = identifier
                            .zip(*position)
                            .required("incomplete Seek entry")?;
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
