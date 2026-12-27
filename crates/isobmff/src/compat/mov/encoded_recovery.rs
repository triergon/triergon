//! The `roll` and `prol` sample groups and the `sdtp` bytes of an encoded track as the
//! recovery view reads them. FFmpeg's MOV demuxer does not apply these groups when it
//! opens and indexes a track, so they are checked and kept but not applied. A group is
//! a source fact, not a promise of decoder recovery; no roll distance, mapping, clock or
//! key flag is changed.
use crate::{
    BuildStatus, Limits, Next,
    boxes::{BoxChildren, BoxView},
    compat::mov::encoded_contexts::SourceProfileFault,
    fields,
    sample_groups::{
        RecoveryDescriptions, RecoveryKind, RecoveryLimits, RecoveryMappings, RecoveryScope,
        RecoverySyntax,
    },
    table::SampleTable,
};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Error, Result, WorkBudget};

/// One grouping type's `sgpd` descriptions and `sbgp` mappings in a sample table;
/// either can be absent.
#[derive(Clone, Debug, Default)]
pub struct RecoveryGroup {
    descriptions: Option<RecoveryDescriptions>,
    mappings: Option<RecoveryMappings>,
}
impl RecoveryGroup {
    /// The parsed `sgpd` box; `None` when the table has none of this type.
    pub fn descriptions(&self) -> Option<&RecoveryDescriptions> {
        self.descriptions.as_ref()
    }
    pub(crate) fn mappings(&self) -> Option<&RecoveryMappings> {
        self.mappings.as_ref()
    }
}
/// Why FFmpeg's MOV demuxer does not use a track's recovery groups, for trace
/// comparison.
#[cfg(feature = "reference-trace")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryReceiverCause {
    /// The demuxer's open and index apply no `roll` or `prol` group.
    RollProlNotAppliedByOpenIndex,
}
/// The checked `roll` and `prol` groups of a sample table, which FFmpeg's MOV demuxer
/// does not apply when it opens and indexes the track.
#[derive(Clone, Debug)]
pub struct RecoveryFacts {
    groups: [RecoveryGroup; 2],
    samples: u64,
}
impl RecoveryFacts {
    /// The group of `kind`; empty when the table has no box of that type.
    pub fn group(&self, kind: RecoveryKind) -> &RecoveryGroup {
        &self.groups[kind.slot()]
    }
    /// The group of `kind` as a [`RecoveryScope`] over every sample of the table, from
    /// ordinal 1.
    pub fn source_scope(&self, kind: RecoveryKind) -> RecoveryScope<'_> {
        let group = self.group(kind);
        RecoveryScope {
            kind,
            first_ordinal: 1,
            sample_count: self.samples,
            fragment_ordinal: None,
            track_descriptions: group.descriptions(),
            local_descriptions: None,
            mappings: group.mappings(),
        }
    }
    /// Why the demuxer does not apply the groups, for trace comparison.
    #[cfg(feature = "reference-trace")]
    pub fn cause(&self) -> RecoveryReceiverCause {
        RecoveryReceiverCause::RollProlNotAppliedByOpenIndex
    }
}
#[derive(Debug)]
enum Pending {
    Descriptions {
        source: RecoveryDescriptions,
        row: u32,
        offset: usize,
        slot: usize,
    },
    Mappings {
        source: RecoveryMappings,
        row: u32,
        covered: u64,
        maximum: u32,
        slot: usize,
    },
}
fn source_result<T>(value: Result<T>, raw: &BoxView, fault: &mut Option<BoxView>) -> Result<T> {
    if value.is_err() {
        *fault = Some(raw.clone());
    }
    value
}
/// A track's sample groups as the context view read them: the checked `roll` and `prol`
/// groups, or the first fault that stopped the check.
#[derive(Clone, Debug)]
pub struct RecoveryObservation {
    raw: BoxView,
    groups: u32,
    outcome: std::result::Result<RecoveryFacts, SourceProfileFault>,
}
impl RecoveryObservation {
    /// The `stbl` box the groups were read from.
    pub fn raw_source_table(&self) -> &BoxView {
        &self.raw
    }
    /// Number of `sgpd` and `sbgp` boxes in the table, of any grouping type; the
    /// demuxer applies none of them.
    pub fn ignored_group_boxes(&self) -> u32 {
        self.groups
    }
    /// The checked groups, or the fault that stopped the check: an `Error::Invalid`,
    /// `Error::Unsupported` or `Error::Truncated` with its `sgpd` or `sbgp` box.
    pub fn source_result(&self) -> std::result::Result<&RecoveryFacts, &SourceProfileFault> {
        self.outcome.as_ref()
    }
}

/// What a [`RecoveryWalk`] keeps of a table's groups.
#[derive(Clone, Debug)]
pub(crate) enum RecoveryResult {
    Facts(RecoveryFacts),
    Context(RecoveryObservation),
}

#[derive(Debug)]
struct ContextScan {
    raw: BoxView,
    groups: u32,
    fault: Option<SourceProfileFault>,
}

#[derive(Debug)]
pub(crate) struct RecoveryWalk {
    children: BoxChildren,
    pending: Option<Pending>,
    facts: RecoveryFacts,
    maximum_indices: [u32; 2],
    limits: RecoveryLimits,
    error_backing: Option<BoxView>,
    context: Option<ContextScan>,
}
impl RecoveryWalk {
    pub(crate) fn new(table: &SampleTable, maximum: u64) -> Result<Self> {
        Ok(Self {
            children: table.raw().children(0, Limits::default())?,
            pending: None,
            facts: RecoveryFacts {
                groups: Default::default(),
                samples: table.sample_count(),
            },
            maximum_indices: [0; 2],
            limits: RecoveryLimits {
                max_descriptions: 64,
                max_runs: u32::try_from(maximum).unwrap_or(u32::MAX),
            },
            error_backing: None,
            context: None,
        })
    }

    pub(crate) fn for_context(table: &SampleTable, maximum: u64) -> Result<Self> {
        Ok(Self {
            context: Some(ContextScan {
                raw: table.raw().clone(),
                groups: 0,
                fault: None,
            }),
            ..Self::new(table, maximum)?
        })
    }

    fn publish(&mut self, facts: RecoveryFacts) -> Result<RecoveryResult> {
        let Some(context) = &mut self.context else {
            return Ok(RecoveryResult::Facts(facts));
        };
        let outcome = match context.fault.take() {
            Some(fault)
                if matches!(
                    fault.error,
                    Error::Invalid(_) | Error::Unsupported(_) | Error::Truncated
                ) =>
            {
                Err(fault)
            }
            Some(fault) => return Err(fault.error),
            None => Ok(facts),
        };
        Ok(RecoveryResult::Context(RecoveryObservation {
            raw: context.raw.clone(),
            groups: context.groups,
            outcome,
        }))
    }

    fn take_facts(&mut self) -> RecoveryFacts {
        RecoveryFacts {
            groups: std::mem::take(&mut self.facts.groups),
            samples: self.facts.samples,
        }
    }
    pub(crate) fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<RecoveryResult>> {
        loop {
            match self.poll_inner(work, cancel) {
                Err(error) if error != Error::Cancelled => {
                    let (Some(context), Some(raw)) = (&mut self.context, self.error_backing.take())
                    else {
                        return Err(error);
                    };
                    // Context checks on later group headers precede any strict fault.
                    context.fault = Some(SourceProfileFault {
                        error,
                        raw,
                        ordinal: None,
                    });
                    self.pending = None;
                }
                Ok(Some(facts)) => {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(Error::Cancelled);
                    }
                    return self.publish(facts).map(Some);
                }
                Ok(None) => return Ok(None),
                Err(error) => return Err(error),
            }
        }
    }

    fn poll_inner(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<RecoveryFacts>> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if let Some(pending) = &mut self.pending {
                match pending {
                    Pending::Descriptions {
                        source,
                        row,
                        offset,
                        ..
                    } => {
                        if *row != source.entry_count() {
                            let index = row.checked_add(1).ok_or(Error::Overflow)?;
                            let next = source.validation_at(index, *offset);
                            let mut lookup =
                                source_result(next, source.raw(), &mut self.error_backing)?;
                            if source_result(
                                lookup.poll(work, cancel),
                                source.raw(),
                                &mut self.error_backing,
                            )? == BuildStatus::Yield
                            {
                                return Ok(None);
                            }
                            let entry = source_result(
                                lookup.finish(),
                                source.raw(),
                                &mut self.error_backing,
                            )?;
                            *offset = usize::try_from(
                                entry
                                    .source_range
                                    .end
                                    .checked_sub(source.raw().header().payload_range()?.start)
                                    .ok_or(Error::Overflow)?,
                            )
                            .map_err(|_| Error::Overflow)?;
                            *row = index;
                            continue;
                        }
                    }
                    Pending::Mappings {
                        source,
                        row,
                        covered,
                        maximum,
                        ..
                    } => {
                        if *row != source.run_count() {
                            if !work.try_charge(1) {
                                return Ok(None);
                            }
                            let (count, index) = source_result(
                                source.run(*row),
                                source.raw(),
                                &mut self.error_backing,
                            )?;
                            if count == 0 {
                                *row += 1;
                                continue;
                            }
                            if index >= 65536 {
                                return source_result(
                                    Err(Error::Unsupported("encoded fragment recovery namespace")),
                                    source.raw(),
                                    &mut self.error_backing,
                                );
                            }
                            *covered = covered
                                .checked_add(u64::from(count))
                                .ok_or(Error::Overflow)?;
                            if *covered > self.facts.samples {
                                return source_result(
                                    Err(Error::Invalid("encoded recovery exceeds samples")),
                                    source.raw(),
                                    &mut self.error_backing,
                                );
                            }
                            *maximum = (*maximum).max(index);
                            *row += 1;
                            continue;
                        }
                    }
                }
                match self
                    .pending
                    .take()
                    .ok_or(Error::Invalid("recovery pending invariant"))?
                {
                    Pending::Descriptions { source, slot, .. } => {
                        self.facts.groups[slot].descriptions = Some(source);
                    }
                    Pending::Mappings {
                        source,
                        maximum,
                        slot,
                        ..
                    } => {
                        self.facts.groups[slot].mappings = Some(source);
                        self.maximum_indices[slot] = maximum;
                    }
                }
                continue;
            }
            match self.children.poll(work)? {
                Next::Yield => return Ok(None),
                Next::End => {
                    if self
                        .context
                        .as_ref()
                        .is_some_and(|context| context.fault.is_some())
                    {
                        return Ok(Some(self.take_facts()));
                    }
                    for (slot, group) in self.facts.groups.iter().enumerate() {
                        let count = group
                            .descriptions
                            .as_ref()
                            .map_or(0, RecoveryDescriptions::entry_count);
                        if self.maximum_indices[slot] > count {
                            self.error_backing = group.mappings.as_ref().map(|s| s.raw().clone());
                            return Err(Error::Invalid("encoded unresolved recovery description"));
                        }
                    }
                    return Ok(Some(self.take_facts()));
                }
                Next::Item(raw) => {
                    let description = match raw.header().kind {
                        x if x == *b"sgpd" => true,
                        x if x == *b"sbgp" => false,
                        _ => continue,
                    };
                    let tag = fields::fourcc(raw.payload(), 4)?;
                    if tag == *b"sync" || (!description && tag == *b"rap ") {
                        return Err(Error::Unsupported(
                            "encoded sample group that changes key frames",
                        ));
                    }
                    if let Some(context) = &mut self.context {
                        context.groups = context.groups.checked_add(1).ok_or(Error::Overflow)?;
                        if context.fault.is_some() {
                            continue;
                        }
                    }
                    let kind = match &tag {
                        b"roll" => RecoveryKind::Roll,
                        b"prol" => RecoveryKind::Prol,
                        _ => continue,
                    };
                    let group = self.facts.group(kind);
                    let duplicate = if description {
                        group.descriptions.is_some()
                    } else {
                        group.mappings.is_some()
                    };
                    if duplicate {
                        return source_result(
                            Err(Error::Invalid("encoded duplicate recovery context")),
                            &raw,
                            &mut self.error_backing,
                        );
                    }
                    let slot = kind.slot();
                    self.pending = Some(if description {
                        let source = source_result(
                            RecoveryDescriptions::parse_with_kind(
                                raw.clone(),
                                RecoverySyntax::Versions0And1,
                                self.limits,
                                Some(kind),
                            ),
                            &raw,
                            &mut self.error_backing,
                        )?;
                        if source.entry_count() != 0
                            && !matches!(source.fixed_entry_length(), 0 | 2)
                        {
                            return source_result(
                                Err(Error::Unsupported(
                                    "encoded variable or extended recovery entries",
                                )),
                                &raw,
                                &mut self.error_backing,
                            );
                        }
                        let offset = source.validation_start();
                        Pending::Descriptions {
                            source,
                            row: 0,
                            offset,
                            slot,
                        }
                    } else {
                        let source = source_result(
                            RecoveryMappings::parse_with_kind(raw.clone(), self.limits, Some(kind)),
                            &raw,
                            &mut self.error_backing,
                        )?;
                        Pending::Mappings {
                            source,
                            row: 0,
                            covered: 0,
                            maximum: 0,
                            slot,
                        }
                    });
                }
            }
        }
    }
}
