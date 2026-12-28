//! Resumable parsing of up to eight ContentEncoding entries.
use super::{DecodeStep, Decoder, Encodings, MAX_CONTENT_ENCODINGS};
use crate::ebml::{ChildCursor, ChildStep, Occurrences};
use crate::ids::{
    CONTENT_COMP_ALGORITHM, CONTENT_COMP_SETTINGS, CONTENT_COMPRESSION, CONTENT_ENCODING,
    CONTENT_ENCODING_ORDER, CONTENT_ENCODING_SCOPE, CONTENT_ENCODING_TYPE,
};
use crate::step::check;
use crate::zlib::restore::{COPY_CHUNK_BYTES, CopyJob};
use crate::{Error, Result, ebml, step::ParseStep, storage::SharedBytes};
use std::{ops::Range, sync::atomic::AtomicBool};
use triergon_core::{Budget, BudgetVec, WorkBudget};

const ORDER_SEEN: u16 = 1;
const SCOPE_SEEN: u16 = 1 << 1;
const KIND_SEEN: u16 = 1 << 2;
const ALGORITHM_SEEN: u16 = 1 << 3;
const SETTINGS_SEEN: u16 = 1 << 4;

// ContentEncodingScope bits and ContentCompAlgo values.
const FRAME_SCOPE: u64 = 1;
const PRIVATE_SCOPE: u64 = 2;
const ZLIB: u64 = 0;
const HEADER_STRIPPING: u64 = 3;

#[derive(Debug)]
struct Entry {
    order: u64,
    scope: u64,
    algorithm: u64,
    settings: Range<usize>,
}
impl Default for Entry {
    fn default() -> Self {
        Self {
            order: 0,
            scope: FRAME_SCOPE,
            algorithm: ZLIB,
            settings: 0..0,
        }
    }
}
impl Entry {
    fn applies_to(&self, scope: u64) -> bool {
        self.scope & scope != 0
    }
}
/// Where the reading of ContentEncodings stands; the entries read so far are
/// `entries[..count]`.
#[derive(Debug)]
enum Phase {
    Root,
    /// The children of a ContentEncoding.
    Entry(ChildCursor),
    /// The children of its ContentCompression.
    Compression(ChildCursor),
    /// Compares the order of the new entry with that of entry `at`.
    CheckOrder {
        at: usize,
    },
    /// Inserts entry `next`, now at `at`, among the sorted entries before it.
    Sort {
        next: usize,
        at: usize,
    },
    /// Looks for an entry that does more than remove a header from the frames.
    Inspect {
        at: usize,
    },
    /// Builds the decoding stages from the last of the `left` entries to the first.
    Build {
        left: usize,
    },
    /// Copies the header that stage removes.
    Copy {
        left: usize,
        job: CopyJob,
    },
    /// Appends that stage; `header` is empty when it removes none.
    Append {
        left: usize,
        header: SharedBytes,
    },
    PrefixSize {
        entry: usize,
        size: usize,
    },
    PrefixReserve {
        size: usize,
    },
    PrefixCopy {
        entry: usize,
        at: usize,
    },
    PrefixFreeze,
    Done,
}
#[derive(Debug)]
pub(crate) struct EncodingsJob {
    source: SharedBytes,
    pool: Budget,
    limit: usize,
    root: ChildCursor,
    entries: [Entry; MAX_CONTENT_ENCODINGS],
    count: usize,
    // The entry being read, its ContentEncodingType and its first ContentCompression.
    entry: Entry,
    kind: u64,
    compression: Option<Range<usize>>,
    seen: Occurrences,
    phase: Phase,
    headers_only: bool,
    out: Encodings,
    prefix: BudgetVec<u8>,
    failed: bool,
}
impl EncodingsJob {
    pub(crate) fn new(
        source: SharedBytes,
        range: Range<usize>,
        limit: usize,
        pool: &Budget,
    ) -> Result<Self> {
        if !source.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        if range.start > range.end || range.end > source.len() {
            return Err(Error::Truncated);
        }
        Ok(Self {
            source,
            pool: pool.clone(),
            limit,
            root: ChildCursor::new(range),
            entries: std::array::from_fn(|_| Entry::default()),
            count: 0,
            entry: Entry::default(),
            kind: 0,
            compression: None,
            seen: Occurrences::default(),
            phase: Phase::Root,
            headers_only: true,
            out: Encodings::default(),
            prefix: BudgetVec::new(pool),
            failed: false,
        })
    }
    pub(crate) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<Encodings>> {
        crate::step::finish_job_step!(self, ParseStep, self.advance(work, cancel))
    }
    #[inline]
    fn start_compression(&mut self) -> Result<()> {
        match self.kind {
            0 => (),
            1 => return Err(Error::Unsupported("encrypted track")),
            _ => return Err(Error::Unsupported("content encoding type")),
        }
        if self.entry.scope == 0 {
            return Err(Error::Invalid("empty content encoding scope"));
        }
        if self.entry.scope & !(FRAME_SCOPE | PRIVATE_SCOPE) != 0 {
            return Err(Error::Unsupported("next-content encoding scope"));
        }
        let Some(range) = self.compression.take() else {
            return Err(Error::Invalid("missing ContentCompression"));
        };
        self.phase = Phase::Compression(ChildCursor::new(range));
        Ok(())
    }

    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<Encodings>> {
        loop {
            check(cancel)?;
            match &mut self.phase {
                Phase::Root => match self.root.step(&self.source, work, cancel)? {
                    ChildStep::Yield => return Ok(ParseStep::Yield),
                    ChildStep::End => {
                        if self.count == 0 {
                            return Err(Error::Invalid("empty ContentEncodings"));
                        }
                        self.phase = Phase::Sort { next: 1, at: 1 };
                    }
                    ChildStep::Child(child) => {
                        if child.id == CONTENT_ENCODING {
                            if self.count == MAX_CONTENT_ENCODINGS {
                                return Err(Error::Policy("content encoding count"));
                            }
                            self.entry = Entry::default();
                            self.kind = 0;
                            self.compression = None;
                            self.seen = Occurrences::default();
                            self.phase = Phase::Entry(ChildCursor::new(child.payload));
                        }
                    }
                },
                Phase::Entry(cursor) => match cursor.step(&self.source, work, cancel)? {
                    ChildStep::Yield => return Ok(ParseStep::Yield),
                    ChildStep::Child(child) => match child.id {
                        CONTENT_ENCODING_ORDER if self.seen.first(ORDER_SEEN) => {
                            self.entry.order = ebml::uint(&self.source[child.payload])?;
                        }
                        CONTENT_ENCODING_SCOPE if self.seen.first(SCOPE_SEEN) => {
                            self.entry.scope = ebml::uint(&self.source[child.payload])?;
                        }
                        CONTENT_ENCODING_TYPE if self.seen.first(KIND_SEEN) => {
                            self.kind = ebml::uint(&self.source[child.payload])?;
                        }
                        // A repeated ContentCompression is passed over (RFC 8794 §12).
                        CONTENT_COMPRESSION => {
                            self.compression.get_or_insert(child.payload);
                        }
                        _ => (),
                    },
                    ChildStep::End => self.start_compression()?,
                },
                Phase::Compression(cursor) => match cursor.step(&self.source, work, cancel)? {
                    ChildStep::Yield => return Ok(ParseStep::Yield),
                    ChildStep::Child(child) => match child.id {
                        CONTENT_COMP_ALGORITHM if self.seen.first(ALGORITHM_SEEN) => {
                            self.entry.algorithm = ebml::uint(&self.source[child.payload])?;
                        }
                        CONTENT_COMP_SETTINGS if self.seen.first(SETTINGS_SEEN) => {
                            self.entry.settings = child.payload;
                        }
                        _ => (),
                    },
                    ChildStep::End => {
                        if !matches!(self.entry.algorithm, ZLIB | HEADER_STRIPPING) {
                            return Err(Error::Unsupported("content compression algorithm"));
                        }
                        self.phase = Phase::CheckOrder { at: 0 };
                    }
                },
                Phase::Copy { left, job } => match job.step(work, cancel)? {
                    ParseStep::Event(header) => {
                        self.phase = Phase::Append {
                            left: *left,
                            header,
                        };
                    }
                    other => return crate::step::pending(other),
                },
                Phase::Sort { next, .. } if *next == self.count => {
                    self.phase = Phase::Inspect { at: 0 };
                }
                Phase::Inspect { at } if *at == self.count => {
                    self.phase = Phase::Build { left: self.count };
                }
                Phase::Build { left: 0 } => {
                    self.phase = if self.headers_only {
                        Phase::PrefixSize { entry: 0, size: 0 }
                    } else {
                        Phase::Done
                    };
                }
                Phase::PrefixSize { entry, size } if *entry == self.count => {
                    self.phase = if *size == 0 {
                        Phase::Done
                    } else {
                        Phase::PrefixReserve { size: *size }
                    };
                }
                Phase::PrefixCopy { entry, .. } if *entry == self.count => {
                    self.phase = Phase::PrefixFreeze;
                }
                Phase::PrefixCopy { entry, at } => {
                    let e = &self.entries[*entry];
                    if !e.applies_to(FRAME_SCOPE) || *at == e.settings.len() {
                        *entry += 1;
                        *at = 0;
                        continue;
                    }
                    let left = (e.settings.len() - *at).min(COPY_CHUNK_BYTES);
                    let count = work.take(left as u64) as usize;
                    if count == 0 {
                        return Ok(ParseStep::Yield);
                    }
                    let start = e.settings.start + *at;
                    self.prefix
                        .try_extend_from_slice(&self.source[start..start + count])?;
                    *at += count;
                }
                Phase::Done => return Ok(ParseStep::Event(self.out.clone())),
                // Every other step costs one unit of work.
                _ if !work.try_charge(1) => return Ok(ParseStep::Yield),
                Phase::CheckOrder { at } => {
                    if *at < self.count {
                        if self.entries[*at].order == self.entry.order {
                            return Err(Error::Invalid("duplicate content encoding order"));
                        }
                        *at += 1;
                        continue;
                    }
                    self.entries[self.count] = std::mem::take(&mut self.entry);
                    self.count += 1;
                    self.phase = Phase::Root;
                }
                Phase::Sort { next, at } => {
                    if *at > 0 && self.entries[*at - 1].order > self.entries[*at].order {
                        self.entries.swap(*at - 1, *at);
                        *at -= 1;
                    } else {
                        *next += 1;
                        *at = *next;
                    }
                }
                Phase::Inspect { at } => {
                    let e = &self.entries[*at];
                    self.headers_only &=
                        !e.applies_to(FRAME_SCOPE) || e.algorithm == HEADER_STRIPPING;
                    *at += 1;
                }
                Phase::Build { left } => {
                    let left = *left;
                    let e = &self.entries[left - 1];
                    crate::step::check_byte_limit(e.settings.len(), self.limit)?;
                    self.phase = if e.algorithm == HEADER_STRIPPING
                        && (e.applies_to(PRIVATE_SCOPE) || !self.headers_only)
                        && !e.settings.is_empty()
                    {
                        Phase::Copy {
                            left,
                            job: CopyJob::new(
                                SharedBytes::default(),
                                self.source.slice(e.settings.clone())?,
                                self.limit,
                                &self.pool,
                            )?,
                        }
                    } else {
                        Phase::Append {
                            left,
                            header: SharedBytes::default(),
                        }
                    };
                }
                Phase::Append { left, header } => {
                    let left = *left - 1;
                    let e = &self.entries[left];
                    let step = if e.algorithm == ZLIB {
                        DecodeStep::Zlib
                    } else {
                        DecodeStep::Header(std::mem::take(header))
                    };
                    if e.applies_to(PRIVATE_SCOPE) {
                        Decoder::append(&mut self.out.private, step.clone())?;
                    }
                    if e.applies_to(FRAME_SCOPE) && !self.headers_only {
                        Decoder::append(&mut self.out.frame, step)?;
                    }
                    self.phase = Phase::Build { left };
                }
                Phase::PrefixSize { entry, size } => {
                    let e = &self.entries[*entry];
                    if e.applies_to(FRAME_SCOPE) {
                        *size = size.checked_add(e.settings.len()).ok_or(Error::Overflow)?;
                        crate::step::check_byte_limit(*size, self.limit)?;
                    }
                    *entry += 1;
                }
                Phase::PrefixReserve { size } => {
                    self.prefix.try_reserve_exact(*size)?;
                    self.phase = Phase::PrefixCopy { entry: 0, at: 0 };
                }
                Phase::PrefixFreeze => {
                    let prefix = std::mem::replace(&mut self.prefix, BudgetVec::new(&self.pool));
                    match prefix.freeze() {
                        Ok(bytes) => {
                            self.out.frame_prefix = SharedBytes::from_core(bytes);
                            self.phase = Phase::Done;
                        }
                        Err(error) => {
                            self.prefix = error.value;
                            return Err(error.error);
                        }
                    }
                }
            }
        }
    }
}

crate::storage::usage::storage!(EncodingsJob, |s| [
    s.source,
    match &s.phase {
        Phase::Copy { job, .. } => Some(job),
        _ => None,
    },
    match &s.phase {
        Phase::Append { header, .. } => Some(header),
        _ => None,
    },
    s.out,
    s.prefix
]);

#[cfg(test)]
mod tests {
    use crate::ebml_kit::{element, uint};
    use crate::test_kit::seed_configuration;
    use triergon_core::Budget;

    #[test]
    fn repeated_encoding_scalars_and_settings_keep_the_first_value() {
        let compression = element(
            0x5034,
            &[
                uint(0x4254, 3),
                uint(0x4254, 7),
                element(0x4255, b"first"),
                element(0x4255, b"ignored"),
            ]
            .concat(),
        );
        let encoding = element(
            0x6240,
            &[
                element(0x5035, b"unused encryption settings"),
                uint(0x5031, 1),
                uint(0x5031, 0),
                uint(0x5032, 1),
                uint(0x5032, 0),
                uint(0x5033, 0),
                uint(0x5033, 1),
                compression,
            ]
            .concat(),
        );
        let first = element(
            0x6240,
            &element(
                0x5034,
                &[uint(0x4254, 3), element(0x4255, b"base")].concat(),
            ),
        );
        let encodings = element(0x6d80, &[first, encoding].concat());
        let pool = Budget::new(128 * 1024).unwrap();
        let configuration = seed_configuration(&pool, &encodings);
        assert_eq!(
            configuration.tracks()[0].packet_prefix.as_ref(),
            b"basefirst"
        );
    }
}
