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
#[derive(Debug)]
enum Build {
    Publishing(Publication),
    Checking(UniquePrograms),
}

#[derive(Debug)]
struct UniquePrograms {
    slot: usize,
    number: usize,
    entry: usize,
    seen: BudgetVec<u64>,
}

impl UniquePrograms {
    // Large PATs charge bitmap initialization and every checked program.
    #[cold]
    #[inline(never)]
    fn poll(
        &mut self,
        version: &Version,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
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
        while let Some(section) = version.sections.as_slice().get(self.number) {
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
    slot: usize,
    number: u16,
    entry: usize,
    range: usize,
    programs: BudgetVec<ProgramAssociation>,
    sources: BudgetVec<Bytes>,
    ranges: BudgetVec<PatSourceRange>,
}
impl Publication {
    fn new(slot: usize, budget: &Budget) -> Self {
        Self {
            slot,
            number: 0,
            entry: 0,
            range: 0,
            programs: BudgetVec::new(budget),
            sources: BudgetVec::new(budget),
            ranges: BudgetVec::new(budget),
        }
    }

    /// Retain the section, its source ranges and program entries in wire order.
    fn append(&mut self, version: &Version) -> Result<()> {
        let number = usize::from(self.number);
        let section = version.sections.as_slice().get(number).ok_or(MISSING)?;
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
            if version.program_count <= SMALL_PROGRAM_COUNT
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
#[derive(Debug)]
pub struct PatCollector {
    budget: Budget,
    limits: ParseLimits,
    versions: [Option<Version>; 2],
    active: Option<usize>,
    input: Option<PatSection>,
    building: Option<Build>,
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
            versions: [None, None],
            active: None,
            input: None,
            building: None,
        })
    }
    /// Drops every retained version and pending section, as after a loss of continuity.
    pub fn discard(&mut self) {
        self.versions = [None, None];
        self.active = None;
        self.input = None;
        self.building = None;
    }
    pub(crate) fn retained_sections(&self) -> [Option<&BudgetVec<PatSection>>; 2] {
        self.versions
            .each_ref()
            .map(|version| version.as_ref().map(|version| &version.sections))
    }

    pub(crate) fn active_single_section(&self) -> Option<&Bytes> {
        let version = self.versions[self.active?].as_ref()?;
        let [section] = version.sections.as_slice() else {
            return None;
        };
        Some(&section.source)
    }
    pub(crate) fn has_pending(&self) -> bool {
        self.input.is_some() || self.building.is_some()
    }
    /// Queue a validated PAT section for the current version’s coverage check.
    /// An active assembly job or foreign byte pool is refused with the charged
    /// section intact.
    #[expect(
        clippy::result_large_err,
        reason = "return the original charged PAT and source spans without allocating on rejection"
    )]
    pub fn submit(&mut self, section: PatSection) -> std::result::Result<(), Refused<PatSection>> {
        if self.input.is_some() || self.building.is_some() {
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
        self.input = Some(section);
        Ok(())
    }
    /// Advances collection of the submitted section within `work`.
    ///
    /// Returns a [`PatTable`] when the section completes the current version, `Yield` when `work`
    /// is spent, and `Done` when the section is consumed without completing a table: a non-current
    /// section, a repeat, or a section that leaves its version incomplete.
    /// A third version replaces the older unfinished one.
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
            if let Some(Build::Publishing(build)) = self.building.as_mut() {
                let version = self.versions[build.slot]
                    .as_ref()
                    .ok_or(Error::Internal("PAT build lost version"))?;
                if build.number > u16::from(version.header.last_section_number) {
                    let header = version.header;
                    let Some(Build::Publishing(build)) = self.building.take() else {
                        return Err(Error::Internal("PAT build missing"));
                    };
                    match self.active {
                        Some(old) if old != build.slot => self.versions[old] = None,
                        _ => {}
                    }
                    self.active = Some(build.slot);
                    return Ok(TableStep::Output(PatTable {
                        header,
                        programs: build.programs,
                        source_sections: build.sources,
                        source_ranges: build.ranges,
                    }));
                }
                if !work.try_charge(1) {
                    return Ok(TableStep::Yield);
                }
                build.append(version)?;
                continue;
            }
            if let Some(Build::Checking(check)) = &mut self.building {
                let version = self.versions[check.slot]
                    .as_ref()
                    .ok_or(Error::Internal("PAT check lost version"))?;
                if !check.poll(version, work, cancel)? {
                    return Ok(TableStep::Yield);
                }
                self.building = Some(Build::Publishing(Publication::new(
                    check.slot,
                    &self.budget,
                )));
                continue;
            }
            let Some(section) = self.input.as_ref() else {
                return Ok(TableStep::Done);
            };
            if !work.try_charge(1) {
                return Ok(TableStep::Yield);
            }
            if !section.header.current_next {
                self.input = None;
                return Ok(TableStep::Done);
            }
            let identity = section.header;
            let mut matching = None;
            let mut free = None;
            for (index, version) in self.versions.iter_mut().enumerate() {
                match version {
                    Some(version) => {
                        if version.header.extension == identity.extension
                            && version.header.version == identity.version
                        {
                            if version.header.last_section_number != identity.last_section_number {
                                return Err(Error::Invalid("PAT conflicting section count"));
                            }
                            matching = Some((index, version));
                            break;
                        }
                    }
                    None => free = free.or(Some(index)),
                }
            }
            let (slot, version) = if let Some(matching) = matching {
                matching
            } else {
                // A new version supersedes an unfinished one. With both slots taken, the
                // one that is not active gives way; before any table is active the slots
                // fill in order, so the older one is slot 0.
                let slot = match (free, self.active) {
                    (Some(free), _) => free,
                    (None, Some(active)) => 1 - active,
                    (None, None) => {
                        self.versions.swap(0, 1);
                        1
                    }
                };
                let version = self.versions[slot].insert(Version {
                    header: identity,
                    sections: BudgetVec::new(&self.budget),
                    program_count: 0,
                });
                (slot, version)
            };
            let section_index = match version
                .sections
                .as_slice()
                .binary_search_by_key(&identity.section_number, |section| {
                    section.header.section_number
                }) {
                Ok(index) => {
                    if version.sections.as_slice()[index].source.as_ref() != section.source.as_ref()
                    {
                        return Err(Error::Invalid("PAT conflicting repeat"));
                    }
                    self.input = None;
                    return Ok(TableStep::Done);
                }
                Err(index) => index,
            };
            let total = version
                .program_count
                .checked_add(section.programs.len())
                .ok_or(Error::Overflow)?;
            if total > self.limits.programs {
                return Err(Error::Policy("MPEG-TS program count"));
            }
            version.sections.try_reserve_exact(1)?;
            let section = self
                .input
                .take()
                .ok_or(Error::Internal("PAT input missing"))?;
            version
                .sections
                .try_push(section)
                .map_err(|error| error.error)?;
            version.sections.as_mut_slice()[section_index..].rotate_right(1);
            version.program_count = total;
            if version.sections.len() == usize::from(version.header.last_section_number) + 1 {
                self.building = Some(if total <= SMALL_PROGRAM_COUNT {
                    Build::Publishing(Publication::new(slot, &self.budget))
                } else {
                    Build::Checking(UniquePrograms {
                        slot,
                        number: 0,
                        entry: 0,
                        seen: BudgetVec::new(&self.budget),
                    })
                });
            } else {
                return Ok(TableStep::Done);
            }
        }
    }
}
