//! The program route of a PAT and the binding of an observer to its PMT, both checked against
//! the source's own tables.
use super::*;
use crate::psi::{PatTable, ProgramMap, TableStep, fields};
use triergon_core::SourceId;

/// The route a complete source PAT gives one program: its PMT PID and where the PAT came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PatRoute {
    entity: SourceId,
    tsid: u16,
    program: u16,
    pmt_pid: u16,
    context: SourceContext,
    programs: usize,
}
impl PatRoute {
    /// The source entity the PAT was read from.
    pub fn entity(self) -> SourceId {
        self.entity
    }
    /// The nonzero 16-bit PAT program number whose PMT this route selects.
    pub fn program(self) -> u16 {
        self.program
    }
    /// The 13-bit PID of the selected program's PMT.
    pub fn pmt_pid(self) -> u16 {
        self.pmt_pid
    }
    /// Number of programs in the PAT, network entries excluded.
    pub fn program_count(self) -> usize {
        self.programs
    }
}

/// The work a table check still costs. The check runs once, when all of it is paid.
#[derive(Debug)]
enum TableWork {
    Owed(u64),
    Done,
}
impl TableWork {
    /// One unit for each of the table's `records` and one for its header.
    fn new<const N: usize>(records: [usize; N]) -> Self {
        Self::Owed(
            records
                .into_iter()
                .fold(1, |sum, count| sum.saturating_add(count as u64)),
        )
    }
    /// Pays from `work`: `Output` when the check may run, which it may again after an error.
    fn pay(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<TableStep<()>> {
        check_cancel(cancel)?;
        let Self::Owed(owed) = self else {
            return Ok(TableStep::Done);
        };
        *owed -= work.take(*owed);
        Ok(if *owed == 0 {
            TableStep::Output(())
        } else {
            TableStep::Yield
        })
    }
}

/// The selection of one program from a borrowed PAT. It allocates nothing.
#[derive(Debug)]
pub struct PatSelection<'a> {
    table: &'a PatTable,
    budget: &'a Budget,
    requested: u16,
    context: SourceContext,
    work: TableWork,
}
impl<'a> PatSelection<'a> {
    /// A selection of program `requested` from the complete PAT `table`.
    ///
    /// Fails with `Invalid` for program 0.
    pub fn new(
        table: &'a PatTable,
        requested: u16,
        budget: &'a Budget,
        context: SourceContext,
    ) -> Result<Self> {
        if requested == 0 {
            return Err(Error::Invalid(
                "selected program zero is a network association",
            ));
        }
        Ok(Self {
            table,
            budget,
            requested,
            context,
            work: TableWork::new([
                table.source_sections.len(),
                table.source_ranges.len(),
                table.programs.len(),
            ]),
        })
    }
    /// Checks the table within `work` and returns the route to the requested program once (`None`
    /// when the PAT does not list it), then `Done`.
    ///
    /// Fails with `Invalid` for an incomplete or non-current table, inconsistent byte accounting or
    /// a duplicate program, with `Unsupported` for sections from several entities, with
    /// `ForeignPool` for another byte pool, and with `Cancelled` when `cancel` is set.
    pub fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<TableStep<Option<PatRoute>>> {
        Ok(match self.work.pay(work, cancel)? {
            TableStep::Output(()) => {
                let route = self.route()?;
                self.work = TableWork::Done;
                TableStep::Output(route)
            }
            TableStep::Yield => TableStep::Yield,
            TableStep::Done => TableStep::Done,
        })
    }
    fn route(&self) -> Result<Option<PatRoute>> {
        let table = self.table;
        let header = table.header;
        let incomplete = Error::Invalid("selected PAT must be a complete current source table");
        if header.table_id != fields::PAT_TABLE_ID
            || !header.current_next
            || header.version > 31
            || self.context.byte_run_epoch.is_some()
            || table.source_sections.len() != usize::from(header.last_section_number) + 1
        {
            return Err(incomplete);
        }
        let entity = table
            .source_ranges
            .as_slice()
            .first()
            .ok_or(incomplete)?
            .range
            .entity;
        let mut section_bytes = 0usize;
        for section in table.source_sections.as_slice() {
            if !section.belongs_to(self.budget) {
                return Err(Error::ForeignPool);
            }
            section_bytes = section_bytes
                .checked_add(section.len())
                .ok_or(Error::Overflow)?;
        }
        let mut range_bytes = 0usize;
        for item in table.source_ranges.as_slice() {
            item.range.end()?;
            if item.range.bytes == 0
                || item.section_number > header.last_section_number
                || item.range.entity != entity
            {
                return Err(Error::Unsupported(
                    "selected PAT entity/range context unobserved",
                ));
            }
            range_bytes = range_bytes
                .checked_add(item.range.bytes)
                .ok_or(Error::Overflow)?;
        }
        if range_bytes != section_bytes {
            return Err(Error::Invalid("selected PAT physical byte accounting"));
        }
        let mut selected = None;
        let mut programs = 0;
        for entry in table.programs.as_slice() {
            if entry.is_network_pid() {
                continue;
            }
            programs += 1;
            if entry.program_number == self.requested {
                crate::checked_pid(entry.pid)?;
                if selected.replace(entry.pid).is_some() {
                    return Err(Error::Invalid("selected PAT duplicate program"));
                }
            }
        }
        Ok(selected.map(|pmt_pid| PatRoute {
            entity,
            tsid: header.extension,
            program: self.requested,
            pmt_pid,
            context: self.context,
            programs,
        }))
    }
}

/// The PMT an observer is bound to. The value holds no descriptor bytes: keep the source's
/// [`ProgramMap`] for those.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PmtBinding {
    route: PatRoute,
    /// The 5-bit PMT version.
    pub version: u8,
    /// The 13-bit PCR PID of the PMT.
    pub pcr_pid: u16,
    /// The observer scope bound to the PMT's stream.
    pub scope: DemuxScope,
    /// The source context the PMT was issued with.
    pub context: SourceContext,
}

/// The binding of a drained observer to a PMT. Dropping it before it returns the binding leaves
/// the observer unchanged.
#[derive(Debug)]
pub struct PmtBindingJob<'a> {
    observer: &'a mut RecoveryObserver,
    map: &'a ProgramMap,
    route: PatRoute,
    context: SourceContext,
    /// The binding this one replaces; `None` for the first.
    old: Option<PmtBinding>,
    work: TableWork,
}
impl RecoveryObserver {
    /// The current PMT binding, once one has been made.
    pub fn pmt_binding(&self) -> Option<PmtBinding> {
        self.pmt_binding
    }
    /// Starts binding the observer to the first PMT `map` of the selected program.
    ///
    /// Fails with `Unsupported` while the observer is not drained, and with `Invalid` when the
    /// observer is already bound or has received input.
    pub fn bind_selected_pmt<'a>(
        &'a mut self,
        route: PatRoute,
        map: &'a ProgramMap,
        context: SourceContext,
    ) -> Result<PmtBindingJob<'a>> {
        self.check_drained()?;
        if self.pmt_binding.is_some() || self.last.is_some() {
            return Err(Error::Invalid("selected PMT binding state"));
        }
        Ok(PmtBindingJob::new(self, route, map, context))
    }
    /// Starts rebinding a drained, bound observer to a later PMT `map` of the selected program.
    ///
    /// Fails with `Unsupported` if input remains pending and with `Invalid` before
    /// the first binding.
    pub fn rebind_drained_selected_pmt<'a>(
        &'a mut self,
        route: PatRoute,
        map: &'a ProgramMap,
        context: SourceContext,
    ) -> Result<PmtBindingJob<'a>> {
        self.check_drained()?;
        if self.pmt_binding.is_none() {
            return Err(Error::Invalid("selected PMT binding state"));
        }
        Ok(PmtBindingJob::new(self, route, map, context))
    }
    fn check_drained(&self) -> Result<()> {
        if self.pending.is_some()
            || self.pending_timeline.is_some()
            || self.fault.is_some()
            || !self.inner.recovery_idle()
        {
            return Err(Error::Unsupported(
                "selected PMT binding requires drained observer",
            ));
        }
        Ok(())
    }
}
impl<'a> PmtBindingJob<'a> {
    fn new(
        observer: &'a mut RecoveryObserver,
        route: PatRoute,
        map: &'a ProgramMap,
        context: SourceContext,
    ) -> Self {
        Self {
            old: observer.pmt_binding,
            observer,
            map,
            route,
            context,
            work: TableWork::new([map.source_ranges.len()]),
        }
    }
    /// The observer's scope before the binding completes.
    pub fn current_scope(&self) -> DemuxScope {
        self.observer.scope()
    }
    /// Checks the PMT within `work` and returns the binding once, then `Done`.
    ///
    /// Fails with `Invalid` or `Unsupported` for a route, scope or binding mismatch,
    /// with `Policy` at the configured source-range bound, `ForeignPool` for another
    /// byte pool, and `Cancelled` when `cancel` is set.
    pub fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<TableStep<PmtBinding>> {
        Ok(match self.work.pay(work, cancel)? {
            TableStep::Output(()) => {
                self.check_table()?;
                let scope = self.target_scope()?;
                self.check_ranges()?;
                self.work = TableWork::Done;
                TableStep::Output(self.commit(scope))
            }
            TableStep::Yield => TableStep::Yield,
            TableStep::Done => TableStep::Done,
        })
    }
    fn check_table(&self) -> Result<()> {
        if !self.map.source.belongs_to(self.observer.budget()) {
            return Err(Error::ForeignPool);
        }
        let header = self.map.header;
        if header.table_id != fields::PMT_TABLE_ID
            || !header.current_next
            || header.section_number != 0
            || header.last_section_number != 0
            || header.version > 31
            || header.extension != self.route.program
            || self.map.streams.len() != 1
        {
            return Err(Error::Invalid(
                "selected PMT must be current single-stream source Map",
            ));
        }
        if self.map.source_ranges.is_empty() {
            return Err(Error::Invalid("selected PMT source range count"));
        }
        if self.map.source_ranges.len() > self.observer.inner.limits().source_spans {
            return Err(Error::Policy("selected PMT source range count"));
        }
        Ok(())
    }
    /// The observer's scope under this PMT, which may only keep the stream or turn AVC to HEVC.
    fn target_scope(&self) -> Result<DemuxScope> {
        let current = self.observer.scope();
        let map = self.map;
        let ordinal = self.context.source_event_ordinal;
        let stream = &map.streams.as_slice()[0];
        if self.route.entity != current.entity
            || self.route.program != current.program
            || self.context.byte_run_epoch.is_some()
            || ordinal <= self.route.context.source_event_ordinal
            || self.observer.last.is_some_and(|(last, _)| ordinal <= last)
        {
            return Err(Error::Invalid("selected PMT source event context"));
        }
        if [&map.program_descriptors, &stream.descriptor_bytes]
            .into_iter()
            .any(|bytes| {
                !bytes.belongs_to(self.observer.budget()) || !bytes.shares_storage_with(&map.source)
            })
        {
            return Err(Error::ForeignPool);
        }
        if stream.pid != current.pid
            || !matches!(stream.stream_type, stream_type::H264 | stream_type::HEVC)
            || current.stream_id != stream_id::VIDEO_FIRST
        {
            return Err(Error::Unsupported(
                "selected PMT PID/carriage transition unobserved",
            ));
        }
        if let Some(old) = self.old {
            if self.route.tsid != old.route.tsid
                || self.route.pmt_pid != old.route.pmt_pid
                || map.pcr_pid != old.pcr_pid
                || current.stream_type != stream_type::H264
                || stream.stream_type != stream_type::HEVC
            {
                return Err(Error::Unsupported(
                    "selected PMT routing/retype context unobserved",
                ));
            }
            let configuration = current.epochs.configuration.checked_add(1);
            if map.header.version != ((old.version + 1) & 31)
                || self.context.epochs.clock != current.epochs.clock
                || self.context.epochs.configuration != configuration.ok_or(Error::Overflow)?
                || ordinal <= old.context.source_event_ordinal
            {
                return Err(Error::Invalid("selected PMT version/epoch sequence"));
            }
        } else if stream.stream_type != current.stream_type || self.context.epochs != current.epochs
        {
            return Err(Error::Invalid("selected initial PMT scope mismatch"));
        }
        Ok(DemuxScope {
            stream_type: stream.stream_type,
            epochs: self.context.epochs,
            ..current
        })
    }
    fn check_ranges(&self) -> Result<()> {
        let mut bytes = 0usize;
        let mut previous_end = 0;
        for range in self.map.source_ranges.as_slice() {
            let end = range.end()?;
            if range.entity != self.route.entity || range.bytes == 0 || range.offset < previous_end
            {
                return Err(Error::Unsupported(
                    "selected PMT entity/physical ranges unobserved",
                ));
            }
            bytes = bytes.checked_add(range.bytes).ok_or(Error::Overflow)?;
            previous_end = end;
        }
        if bytes != self.map.source.len() {
            return Err(Error::Invalid("selected PMT physical byte accounting"));
        }
        Ok(())
    }
    fn commit(&mut self, scope: DemuxScope) -> PmtBinding {
        let binding = PmtBinding {
            route: self.route,
            version: self.map.header.version,
            pcr_pid: self.map.pcr_pid,
            scope,
            context: self.context,
        };
        if self.old.is_some() {
            self.observer.inner.commit_pmt_scope(scope);
            if self.observer.mode == RecoveryMode::SelectedFaults {
                self.observer.mode = RecoveryMode::RejectedOpcr;
            }
        }
        self.observer.pmt_binding = Some(binding);
        binding
    }
}
