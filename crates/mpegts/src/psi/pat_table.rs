//! Atomic, bounded complete-current-PAT assembly; no codec or I/O generation policy.
use super::{PatSection, ProgramAssociation, SectionHeader, TableStep};
use crate::{ParseLimits, SourceRange};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, BudgetVec, Bytes, Error, Refused, Result, WorkBudget};

// Small tables check against the ordered result without a second allocation.
const SMALL_PROGRAM_COUNT: usize = 64;
const PROGRAM_WORD_BITS: usize = u64::BITS as usize;
const PROGRAM_WORDS: usize = (u16::MAX as usize + 1) / PROGRAM_WORD_BITS;
const MISSING: Error = Error::Invalid("complete PAT missing section");
const DUPLICATE_PROGRAM: Error = Error::Invalid("PAT duplicate program across sections");

/// Where part of one PAT section lies in the source.
#[derive(Clone, Copy, Debug)]
pub struct PatSourceRange {
    /// The 8-bit PAT section number within the collected table version.
    pub section_number: u8,
    /// Entity, byte offset and length of this contiguous run of section bytes.
    pub range: SourceRange,
}
/// A complete current PAT assembled from all its sections.
#[derive(Debug)]
pub struct PatTable {
    /// The header shared by the table's sections; its extension is the transport stream ID.
    pub header: SectionHeader,
    /// The program entries of all sections, in section order; program numbers are unique.
    pub programs: BudgetVec<ProgramAssociation>,
    /// The bytes of each section, in section number order.
    pub source_sections: BudgetVec<Bytes>,
    /// Where each section lies in the source, in section number order.
    pub source_ranges: BudgetVec<PatSourceRange>,
}
#[derive(Debug)]
struct Version {
    header: SectionHeader,
    sections: BudgetVec<PatSection>,
    program_count: usize,
}

impl Version {
    fn holds(&self, header: &SectionHeader) -> bool {
        self.header.extension == header.extension && self.header.version == header.version
    }

    /// Where `section` goes among the retained sections; `None` for a repeat.
    fn place(&self, section: &PatSection) -> Result<Option<usize>> {
        if self.header.last_section_number != section.header.last_section_number {
            return Err(Error::Invalid("PAT conflicting section count"));
        }
        let sections = self.sections.as_slice();
        match sections.binary_search_by_key(&section.header.section_number, |retained| {
            retained.header.section_number
        }) {
            Ok(index) if sections[index].source.as_ref() != section.source.as_ref() => {
                Err(Error::Invalid("PAT conflicting repeat"))
            }
            Ok(_) => Ok(None),
            Err(index) => Ok(Some(index)),
        }
    }

    /// The position and new program count of a section that is not yet retained, with
    /// room reserved for it.
    fn reserve(&mut self, section: &PatSection, limit: usize) -> Result<Option<(usize, usize)>> {
        let Some(index) = self.place(section)? else {
            return Ok(None);
        };
        let total = self
            .program_count
            .checked_add(section.programs.len())
            .ok_or(Error::Overflow)?;
        if total > limit {
            return Err(Error::Policy("MPEG-TS program count"));
        }
        self.sections.try_reserve_exact(1)?;
        Ok(Some((index, total)))
    }

    /// Retains `section` in section number order; a repeat is dropped.
    #[expect(
        clippy::result_large_err,
        reason = "a refused section returns to the collector for the retry"
    )]
    fn insert(
        &mut self,
        section: PatSection,
        limit: usize,
    ) -> std::result::Result<(), Refused<PatSection>> {
        match self.reserve(&section, limit) {
            Err(error) => Err(Refused {
                error,
                value: section,
            }),
            Ok(None) => Ok(()),
            Ok(Some((index, total))) => {
                self.sections.try_push(section)?;
                self.sections.as_mut_slice()[index..].rotate_right(1);
                self.program_count = total;
                Ok(())
            }
        }
    }

    fn is_complete(&self) -> bool {
        self.sections.len() == usize::from(self.header.last_section_number) + 1
    }
}

/// What the collector is doing with the section it was given.
#[derive(Debug)]
enum Work {
    Idle,
    Section(PatSection),
    /// A complete large version being checked for duplicate programs.
    Checking(UniquePrograms),
    /// A complete version being copied into its table.
    Publishing(Publication),
}

#[derive(Debug)]
struct UniquePrograms {
    version: Version,
    number: usize,
    entry: usize,
    seen: BudgetVec<u64>,
}

impl UniquePrograms {
    // Large PATs charge bitmap initialization and every checked program.
    #[cold]
    #[inline(never)]
    fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<bool> {
        let initialized = self.seen.len();
        if initialized < PROGRAM_WORDS {
            let count = work.take((PROGRAM_WORDS - initialized) as u64) as usize;
            if count == 0 {
                return Ok(false);
            }
            if initialized == 0 {
                self.seen.try_reserve_exact(PROGRAM_WORDS)?;
            }
            self.seen.try_resize(initialized + count, 0)?;
        }
        while let Some(section) = self.version.sections.as_slice().get(self.number) {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(false);
            }
            if usize::from(section.header.section_number) != self.number {
                return Err(MISSING);
            }
            if let Some(entry) = section.programs.as_slice().get(self.entry) {
                let number = usize::from(entry.program_number);
                let word = &mut self.seen.as_mut_slice()[number / PROGRAM_WORD_BITS];
                let mask = 1 << (number % PROGRAM_WORD_BITS);
                if *word & mask != 0 {
                    return Err(DUPLICATE_PROGRAM);
                }
                *word |= mask;
                self.entry += 1;
            } else {
                self.number += 1;
                self.entry = 0;
            }
        }
        Ok(true)
    }
}

#[derive(Debug)]
struct Publication {
    version: Version,
    number: u16,
    entry: usize,
    range: usize,
    programs: BudgetVec<ProgramAssociation>,
    sources: BudgetVec<Bytes>,
    ranges: BudgetVec<PatSourceRange>,
}
impl Publication {
    fn new(version: Version, budget: &Budget) -> Self {
        Self {
            version,
            number: 0,
            entry: 0,
            range: 0,
            programs: BudgetVec::new(budget),
            sources: BudgetVec::new(budget),
            ranges: BudgetVec::new(budget),
        }
    }

    /// Retain the section, its source ranges and program entries in wire order.
    fn append(&mut self) -> Result<()> {
        let number = usize::from(self.number);
        let section = self
            .version
            .sections
            .as_slice()
            .get(number)
            .ok_or(MISSING)?;
        if self.sources.len() == number {
            if usize::from(section.header.section_number) != number {
                return Err(MISSING);
            }
            self.sources
                .try_push(section.source.clone())
                .map_err(|error| error.error)?;
            return Ok(());
        }
        if let Some(range) = section.source_ranges.as_slice().get(self.range) {
            self.ranges
                .try_push(PatSourceRange {
                    section_number: section.header.section_number,
                    range: *range,
                })
                .map_err(|error| error.error)?;
            self.range += 1;
            return Ok(());
        }
        if let Some(entry) = section.programs.as_slice().get(self.entry) {
            if self.version.program_count <= SMALL_PROGRAM_COUNT
                && self
                    .programs
                    .as_slice()
                    .iter()
                    .any(|old| old.program_number == entry.program_number)
            {
                return Err(DUPLICATE_PROGRAM);
            }
            self.programs
                .try_push(*entry)
                .map_err(|error| error.error)?;
            self.entry += 1;
            return Ok(());
        }
        self.number += 1;
        self.entry = 0;
        self.range = 0;
        Ok(())
    }
}

/// Collects the sections of the current PAT version into a complete [`PatTable`].
///
/// It retains the active table and one unfinished version; a section of another version
/// replaces the unfinished one.
#[derive(Debug)]
pub struct PatCollector {
    budget: Budget,
    limits: ParseLimits,
    active: Option<Version>,
    pending: Option<Version>,
    work: Work,
}
impl PatCollector {
    /// An empty collector charging its tables to `budget`.
    ///
    /// Fails when `limits` is invalid.
    pub fn new(budget: Budget, limits: ParseLimits) -> Result<Self> {
        limits.validate()?;
        Ok(Self {
            budget,
            limits,
            active: None,
            pending: None,
            work: Work::Idle,
        })
    }
    /// Drops every retained version and pending section, as after a loss of continuity.
    pub fn discard(&mut self) {
        self.active = None;
        self.pending = None;
        self.work = Work::Idle;
    }
    /// The sections of the active table and of the unfinished or completing version.
    pub(crate) fn retained_sections(&self) -> [Option<&BudgetVec<PatSection>>; 2] {
        let completing = match &self.work {
            Work::Checking(check) => Some(&check.version),
            Work::Publishing(build) => Some(&build.version),
            Work::Idle | Work::Section(_) => None,
        };
        [self.active.as_ref(), self.pending.as_ref().or(completing)]
            .map(|version| version.map(|version| &version.sections))
    }

    pub(crate) fn active_single_section(&self) -> Option<&Bytes> {
        let [section] = self.active.as_ref()?.sections.as_slice() else {
            return None;
        };
        Some(&section.source)
    }
    pub(crate) fn has_pending(&self) -> bool {
        !matches!(self.work, Work::Idle)
    }
    /// Queue a validated PAT section for the current version’s coverage check.
    /// An active assembly job or foreign byte pool is refused with the charged
    /// section intact.
    #[expect(
        clippy::result_large_err,
        reason = "return the original charged PAT and source spans without allocating on rejection"
    )]
    pub fn submit(&mut self, section: PatSection) -> std::result::Result<(), Refused<PatSection>> {
        if self.has_pending() {
            return Err(Refused {
                error: Error::Invalid("PAT collector busy"),
                value: section,
            });
        }
        if !section.source.belongs_to(&self.budget) {
            return Err(Refused {
                error: Error::ForeignPool,
                value: section,
            });
        }
        self.work = Work::Section(section);
        Ok(())
    }
    /// Advances collection of the submitted section within `work`.
    ///
    /// Returns a [`PatTable`] when the section completes the current version, `Yield` when `work`
    /// is spent, and `Done` when the section is consumed without completing a table: a non-current
    /// section, a repeat, or a section that leaves its version incomplete.
    /// Fails with `Invalid` for conflicting or missing sections of one version, `Policy` beyond the
    /// program count, `Cancelled` when `cancel` is set, or when the budget refuses the table.
    pub fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<TableStep<PatTable>> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            match std::mem::replace(&mut self.work, Work::Idle) {
                Work::Idle => return Ok(TableStep::Done),
                Work::Publishing(mut build) => {
                    if build.number > u16::from(build.version.header.last_section_number) {
                        let header = build.version.header;
                        self.active = Some(build.version);
                        return Ok(TableStep::Output(PatTable {
                            header,
                            programs: build.programs,
                            source_sections: build.sources,
                            source_ranges: build.ranges,
                        }));
                    }
                    let appended = if work.try_charge(1) {
                        build.append().map(|()| true)
                    } else {
                        Ok(false)
                    };
                    self.work = Work::Publishing(build);
                    if !appended? {
                        return Ok(TableStep::Yield);
                    }
                }
                Work::Checking(mut check) => {
                    let unique = check.poll(work, cancel);
                    self.work = match unique {
                        Ok(true) => Work::Publishing(Publication::new(check.version, &self.budget)),
                        Ok(false) | Err(_) => Work::Checking(check),
                    };
                    if !unique? {
                        return Ok(TableStep::Yield);
                    }
                }
                Work::Section(section) => {
                    if !work.try_charge(1) {
                        self.work = Work::Section(section);
                        return Ok(TableStep::Yield);
                    }
                    match self.admit(section) {
                        Ok(Some(completing)) => self.work = completing,
                        Ok(None) => return Ok(TableStep::Done),
                        Err(refused) => {
                            self.work = Work::Section(refused.value);
                            return Err(refused.error);
                        }
                    }
                }
            }
        }
    }

    /// Adds `section` to its version. Returns the work that completes the version, or
    /// `None` when the section is dropped or leaves its version unfinished.
    #[expect(
        clippy::result_large_err,
        reason = "a refused section returns to the collector for the retry"
    )]
    fn admit(
        &mut self,
        section: PatSection,
    ) -> std::result::Result<Option<Work>, Refused<PatSection>> {
        let identity = section.header;
        if !identity.current_next {
            return Ok(None);
        }
        if let Some(active) = &self.active
            && active.holds(&identity)
        {
            // The active table is complete: its sections can only repeat.
            return match active.place(&section) {
                Ok(_) => Ok(None),
                Err(error) => Err(Refused {
                    error,
                    value: section,
                }),
            };
        }
        // A new version supersedes the unfinished one.
        let mut version = match self.pending.take() {
            Some(pending) if pending.holds(&identity) => pending,
            _ => Version {
                header: identity,
                sections: BudgetVec::new(&self.budget),
                program_count: 0,
            },
        };
        let inserted = version.insert(section, self.limits.programs);
        if inserted.is_err() || !version.is_complete() {
            self.pending = Some(version);
            return inserted.map(|()| None);
        }
        Ok(Some(if version.program_count <= SMALL_PROGRAM_COUNT {
            Work::Publishing(Publication::new(version, &self.budget))
        } else {
            Work::Checking(UniquePrograms {
                version,
                number: 0,
                entry: 0,
                seen: BudgetVec::new(&self.budget),
            })
        }))
    }
}
