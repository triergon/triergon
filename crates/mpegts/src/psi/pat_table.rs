//! Atomic, bounded complete-current-PAT assembly; no codec or I/O generation policy.
use super::{PatSection, ProgramAssociation, SectionHeader, TableStep};
use crate::{ParseLimits, SourceRange};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, BudgetVec, Bytes, Error, Refused, Result, WorkBudget};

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
struct Build {
    slot: usize,
    number: u16,
    entry: usize,
    range: usize,
    copied: Option<u8>,
    programs: BudgetVec<ProgramAssociation>,
    sources: BudgetVec<Bytes>,
    ranges: BudgetVec<PatSourceRange>,
}
// Keep the version refusal outside the section collection loop.
#[cold]
#[inline(never)]
fn version_limit() -> Error {
    Error::Policy("MPEG-TS concurrent PAT version count")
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
    /// Fails with `Invalid` for conflicting sections of one version, `Policy` beyond the
    /// program count or for a third concurrent version, `Cancelled` when `cancel`
    /// is set, or when the budget refuses the table.
    pub fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<TableStep<PatTable>> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if let Some(build) = self.building.as_mut() {
                let version = self.versions[build.slot]
                    .as_ref()
                    .ok_or(Error::Internal("PAT build lost version"))?;
                if build.number > u16::from(version.header.last_section_number) {
                    let header = version.header;
                    let build = self
                        .building
                        .take()
                        .ok_or(Error::Internal("PAT build missing"))?;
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
                let sections = version.sections.as_slice();
                let Some(index) = build.copied else {
                    let (index, section) = sections
                        .iter()
                        .enumerate()
                        .find(|(_, section)| {
                            u16::from(section.header.section_number) == build.number
                        })
                        .ok_or(Error::Invalid("complete PAT missing section"))?;
                    build
                        .sources
                        .try_push(section.source.clone())
                        .map_err(|error| error.error)?;
                    build.copied = Some(u8::try_from(index).map_err(|_| Error::Overflow)?);
                    continue;
                };
                let section = &sections[usize::from(index)];
                if let Some(range) = section.source_ranges.as_slice().get(build.range) {
                    build
                        .ranges
                        .try_push(PatSourceRange {
                            section_number: section.header.section_number,
                            range: *range,
                        })
                        .map_err(|error| error.error)?;
                    build.range += 1;
                    continue;
                }
                if let Some(entry) = section.programs.as_slice().get(build.entry) {
                    if build
                        .programs
                        .as_slice()
                        .iter()
                        .any(|old| old.program_number == entry.program_number)
                    {
                        return Err(Error::Invalid("PAT duplicate program across sections"));
                    }
                    build
                        .programs
                        .try_push(*entry)
                        .map_err(|error| error.error)?;
                    build.entry += 1;
                    continue;
                }
                build.number += 1;
                build.entry = 0;
                build.range = 0;
                build.copied = None;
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
                    empty => {
                        if free.is_none() {
                            free = Some((index, empty));
                        }
                    }
                }
            }
            let (slot, version) = if let Some(matching) = matching {
                matching
            } else {
                let (slot, free) = free.ok_or_else(version_limit)?;
                let version = free.insert(Version {
                    header: identity,
                    sections: BudgetVec::new(&self.budget),
                    program_count: 0,
                });
                (slot, version)
            };
            if let Some(old) = version
                .sections
                .as_slice()
                .iter()
                .find(|old| old.header.section_number == identity.section_number)
            {
                if old.source.as_ref() != section.source.as_ref() {
                    return Err(Error::Invalid("PAT conflicting repeat"));
                }
                self.input = None;
                return Ok(TableStep::Done);
            }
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
            version.program_count = total;
            if version.sections.len() == usize::from(version.header.last_section_number) + 1 {
                self.building = Some(Build {
                    slot,
                    number: 0,
                    entry: 0,
                    range: 0,
                    copied: None,
                    programs: BudgetVec::new(&self.budget),
                    sources: BudgetVec::new(&self.budget),
                    ranges: BudgetVec::new(&self.budget),
                });
            } else {
                return Ok(TableStep::Done);
            }
        }
    }
}
