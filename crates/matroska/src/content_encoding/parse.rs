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

const ORDER_SEEN: u16 = 0;
const SCOPE_SEEN: u16 = 1;
const KIND_SEEN: u16 = 2;
const ALGORITHM_SEEN: u16 = 3;
const SETTINGS_SEEN: u16 = 4;

#[derive(Debug, Default)]
struct Entry {
    order: u64,
    scope: u64,
    algorithm: u64,
    settings: Range<usize>,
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
    CheckOrder,
    Sort,
    Inspect,
    Build,
    Append,
    PrefixSize,
    PrefixReserve,
    PrefixCopy,
    PrefixFreeze,
    Done,
}
#[derive(Debug)]
pub(crate) struct EncodingsJob {
    source: SharedBytes,
    pool: Budget,
    limit: usize,
    root: ChildCursor,
    // The first ContentCompression of the entry being read.
    compression_range: Option<Range<usize>>,
    entries: [Entry; MAX_CONTENT_ENCODINGS],
    count: usize,
    seen: Occurrences,
    order: u64,
    scope: u64,
    kind: u64,
    algorithm: u64,
    settings: Range<usize>,
    compare: usize,
    phase: Phase,
    sort_i: usize,
    sort_j: usize,
    inspect: usize,
    headers_only: bool,
    build: usize,
    /// The header the stage being built removes; empty when it removes none.
    header: SharedBytes,
    /// The copy of that header; it finishes before the phase goes on.
    copy: Option<CopyJob>,
    out: Encodings,
    prefix: BudgetVec<u8>,
    prefix_size: usize,
    prefix_at: usize,
    prefix_entry: usize,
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
            compression_range: None,
            entries: std::array::from_fn(|_| Entry::default()),
            count: 0,
            seen: Occurrences::default(),
            order: 0,
            scope: 1,
            kind: 0,
            algorithm: 0,
            settings: 0..0,
            compare: 0,
            phase: Phase::Root,
            sort_i: 1,
            sort_j: 1,
            inspect: 0,
            headers_only: true,
            build: 0,
            header: SharedBytes::default(),
            copy: None,
            out: Encodings::default(),
            prefix: BudgetVec::new(pool),
            prefix_size: 0,
            prefix_at: 0,
            prefix_entry: 0,
            failed: false,
        })
    }
    pub(crate) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<Encodings>> {
        if self.failed {
            return Err(Error::Invalid(
                "ContentEncodings requires replacement after error",
            ));
        }
        crate::step::finish_job_step!(self, ParseStep, self.advance(work, cancel))
    }
    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<Encodings>> {
        'job: loop {
            if let Some(copy) = &mut self.copy {
                check(cancel)?;
                match copy.step(work, cancel)? {
                    ParseStep::Event(header) => {
                        self.header = header;
                        self.copy = None;
                        self.phase = Phase::Append;
                    }
                    other => return crate::step::pending(other),
                }
            }
            loop {
                check(cancel)?;
                match &mut self.phase {
                    Phase::Root => match self.root.step(&self.source, work, cancel)? {
                        ChildStep::Yield => return Ok(ParseStep::Yield),
                        ChildStep::End => {
                            if self.count == 0 {
                                return Err(Error::Invalid("empty ContentEncodings"));
                            }
                            self.phase = Phase::Sort;
                        }
                        ChildStep::Child(child) => {
                            if child.id == CONTENT_ENCODING {
                                if self.count == MAX_CONTENT_ENCODINGS {
                                    return Err(Error::Policy("content encoding count"));
                                }
                                self.order = 0;
                                self.scope = 1;
                                self.kind = 0;
                                self.seen = Occurrences::default();
                                self.compression_range = None;
                                self.phase = Phase::Entry(ChildCursor::new(child.payload));
                            }
                        }
                    },
                    Phase::Entry(entry) => match entry.step(&self.source, work, cancel)? {
                        ChildStep::Yield => return Ok(ParseStep::Yield),
                        ChildStep::Child(child) => match child.id {
                            CONTENT_ENCODING_ORDER if self.seen.first(1 << ORDER_SEEN) => {
                                self.order = ebml::uint(&self.source[child.payload])?;
                            }
                            CONTENT_ENCODING_SCOPE if self.seen.first(1 << SCOPE_SEEN) => {
                                self.scope = ebml::uint(&self.source[child.payload])?;
                            }
                            CONTENT_ENCODING_TYPE if self.seen.first(1 << KIND_SEEN) => {
                                self.kind = ebml::uint(&self.source[child.payload])?;
                            }
                            // A repeated ContentCompression is passed over (RFC 8794 §12).
                            CONTENT_COMPRESSION => {
                                self.compression_range.get_or_insert(child.payload);
                            }
                            _ => (),
                        },
                        ChildStep::End => {
                            match self.kind {
                                0 => (),
                                1 => return Err(Error::Unsupported("encrypted track")),
                                _ => return Err(Error::Unsupported("content encoding type")),
                            }
                            if self.scope == 0 {
                                return Err(Error::Invalid("empty content encoding scope"));
                            }
                            if self.scope & !3 != 0 {
                                return Err(Error::Unsupported("next-content encoding scope"));
                            }
                            let Some(range) = self.compression_range.take() else {
                                return Err(Error::Invalid("missing ContentCompression"));
                            };
                            self.algorithm = 0;
                            self.settings = 0..0;
                            self.phase = Phase::Compression(ChildCursor::new(range));
                        }
                    },
                    Phase::Compression(compression) => {
                        match compression.step(&self.source, work, cancel)? {
                            ChildStep::Yield => return Ok(ParseStep::Yield),
                            ChildStep::Child(child) => match child.id {
                                CONTENT_COMP_ALGORITHM if self.seen.first(1 << ALGORITHM_SEEN) => {
                                    self.algorithm = ebml::uint(&self.source[child.payload])?;
                                }
                                CONTENT_COMP_SETTINGS if self.seen.first(1 << SETTINGS_SEEN) => {
                                    self.settings = child.payload;
                                }
                                _ => (),
                            },
                            ChildStep::End => {
                                if !matches!(self.algorithm, 0 | 3) {
                                    return Err(Error::Unsupported(
                                        "content compression algorithm",
                                    ));
                                }
                                self.compare = 0;
                                self.phase = Phase::CheckOrder;
                            }
                        }
                    }
                    Phase::CheckOrder => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        if self.compare < self.count {
                            if self.entries[self.compare].order == self.order {
                                return Err(Error::Invalid("duplicate content encoding order"));
                            }
                            self.compare += 1;
                            continue;
                        }
                        self.entries[self.count] = Entry {
                            order: self.order,
                            scope: self.scope,
                            algorithm: self.algorithm,
                            settings: self.settings.clone(),
                        };
                        self.count += 1;
                        self.phase = Phase::Root;
                    }
                    Phase::Sort => {
                        if self.sort_i == self.count {
                            self.phase = Phase::Inspect;
                            continue;
                        }
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        if self.sort_j > 0
                            && self.entries[self.sort_j - 1].order > self.entries[self.sort_j].order
                        {
                            self.entries.swap(self.sort_j - 1, self.sort_j);
                            self.sort_j -= 1;
                        } else {
                            self.sort_i += 1;
                            self.sort_j = self.sort_i;
                        }
                    }
                    Phase::Inspect => {
                        if self.inspect == self.count {
                            self.build = self.count;
                            self.phase = Phase::Build;
                            continue;
                        }
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        let e = &self.entries[self.inspect];
                        self.headers_only &= e.scope & 1 == 0 || e.algorithm == 3;
                        self.inspect += 1;
                    }
                    Phase::Build => {
                        if self.build == 0 {
                            self.phase = if self.headers_only {
                                Phase::PrefixSize
                            } else {
                                Phase::Done
                            };
                            continue;
                        }
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        let e = &self.entries[self.build - 1];
                        crate::step::check_byte_limit(e.settings.len(), self.limit)?;
                        self.header = SharedBytes::default();
                        if e.algorithm == 3
                            && (e.scope & 2 != 0 || e.scope & 1 != 0 && !self.headers_only)
                            && !e.settings.is_empty()
                        {
                            self.copy = Some(CopyJob::new(
                                SharedBytes::default(),
                                self.source.slice(e.settings.clone())?,
                                self.limit,
                                &self.pool,
                            )?);
                            continue 'job;
                        }
                        self.phase = Phase::Append;
                    }
                    Phase::Append => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        let e = &self.entries[self.build - 1];
                        if e.scope & 2 != 0 || e.scope & 1 != 0 && !self.headers_only {
                            let step = if e.algorithm == 0 {
                                DecodeStep::Zlib
                            } else {
                                DecodeStep::Header(self.header.clone())
                            };
                            if e.scope & 2 != 0 {
                                Decoder::append(&mut self.out.private, step.clone())?;
                            }
                            if e.scope & 1 != 0 && !self.headers_only {
                                Decoder::append(&mut self.out.frame, step)?;
                            }
                        }
                        self.header = SharedBytes::default();
                        self.build -= 1;
                        self.phase = Phase::Build;
                    }
                    Phase::PrefixSize => {
                        if self.prefix_entry == self.count {
                            self.prefix_entry = 0;
                            self.phase = Phase::PrefixReserve;
                            continue;
                        }
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        let e = &self.entries[self.prefix_entry];
                        if e.scope & 1 != 0 {
                            self.prefix_size = self
                                .prefix_size
                                .checked_add(e.settings.len())
                                .ok_or(Error::Overflow)?;
                            crate::step::check_byte_limit(self.prefix_size, self.limit)?;
                        }
                        self.prefix_entry += 1;
                    }
                    Phase::PrefixReserve => {
                        if self.prefix_size == 0 {
                            self.phase = Phase::Done;
                            continue;
                        }
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        self.prefix.try_reserve_exact(self.prefix_size)?;
                        self.phase = Phase::PrefixCopy;
                    }
                    Phase::PrefixCopy => {
                        if self.prefix_entry == self.count {
                            self.phase = Phase::PrefixFreeze;
                            continue;
                        }
                        let e = &self.entries[self.prefix_entry];
                        if e.scope & 1 == 0 || self.prefix_at == e.settings.len() {
                            self.prefix_entry += 1;
                            self.prefix_at = 0;
                            continue;
                        }
                        let count = work
                            .take((e.settings.len() - self.prefix_at).min(COPY_CHUNK_BYTES) as u64)
                            as usize;
                        if count == 0 {
                            return Ok(ParseStep::Yield);
                        }
                        let start = e.settings.start + self.prefix_at;
                        self.prefix
                            .try_extend_from_slice(&self.source[start..start + count])?;
                        self.prefix_at += count;
                    }
                    Phase::PrefixFreeze => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        let prefix =
                            std::mem::replace(&mut self.prefix, BudgetVec::new(&self.pool));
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
                    Phase::Done => return Ok(ParseStep::Event(self.out.clone())),
                }
            }
        }
    }
}

crate::storage::usage::storage!(EncodingsJob, |s| [
    s.source, s.header, s.copy, s.out, s.prefix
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
