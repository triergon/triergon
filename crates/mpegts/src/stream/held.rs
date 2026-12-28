//! The stages of the carrier in hand.
use super::event::{FaultKind, TraceEvent, TraceFault};
use super::propagate_source_error;
use super::tables::{PsiTable, PsiWork};
use super::{Route, TransportStream};
use crate::AssemblyStep;
use crate::pes::{Pes, PesAssembler};
use crate::psi::POINTER_FIELD;
use crate::psi::Section;
use crate::transport::{ContinuityOutcome, TransportPacket};
use crate::transport::{SCRAMBLED_PAYLOAD, TRANSPORT_ERROR_INDICATOR};
use std::sync::atomic::AtomicBool;
use triergon_core::{Error, Result, SourceId, SourceLocation, WorkBudget};

/// What happens next to the carrier in hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Stage {
    /// Check its continuity counter on its route.
    Continuity = 1,
    /// Apply a clock discontinuity or PCR if it is on the PCR PID.
    Clock = 2,
    /// Hand its payload to the route's assembler.
    Payload = 5,
    /// Poll the route's assembler until it wants more payload.
    Assemble = 6,
    /// Drop it.
    Release = 7,
    /// A feed consumer refused it as a validated continuation: publish it whole.
    Refused = 8,
}

/// A carrier read from the framer and how far it has been processed.
#[derive(Debug)]
pub(super) struct Held {
    pub(super) packet: TransportPacket,
    pub(super) stage: Stage,
}

/// What checking the continuity of the carrier in hand found.
pub(super) enum Counted {
    /// The work grant is spent; nothing changed.
    Yield,
    /// The stage has advanced. `None` for a PID without a route.
    Done(Option<ContinuityOutcome>),
}

impl TransportStream {
    /// Advances the carrier in hand, if there is one.
    pub(super) fn set_stage(&mut self, stage: Stage) {
        if let Some(held) = self.held.as_mut() {
            held.stage = stage;
        }
    }

    pub(super) fn observe(&mut self, work: &mut WorkBudget) -> Result<Counted> {
        if !work.try_charge(1) {
            return Ok(Counted::Yield);
        }
        let Some(held) = self.held.as_mut() else {
            return Err(Error::Internal("TS packet missing"));
        };
        let packet = &held.packet;
        let outcome = match self.route {
            Route::Pat => Some(self.pat.continuity.observe(packet)?),
            Route::Pmt => Some(
                self.pmt
                    .as_mut()
                    .ok_or(Error::Internal("PMT route missing"))?
                    .continuity
                    .observe(packet)?,
            ),
            Route::Pes(index) => Some(
                self.routes.as_mut_slice()[index]
                    .continuity
                    .observe(packet)?,
            ),
            Route::Clock => Some(
                self.clock_continuity
                    .as_mut()
                    .ok_or(Error::Internal("PCR continuity missing"))?
                    .observe(packet)?,
            ),
            Route::Ignore => None,
        };
        if !packet.transport_error
            && packet.scrambling == 0
            && matches!(
                outcome,
                None | Some(ContinuityOutcome::First | ContinuityOutcome::Continuous)
            )
        {
            held.stage = Stage::Clock;
        } else {
            let (pid, start) = (packet.pid, packet.payload_unit_start);
            let (transport_error, scrambling) = (packet.transport_error, packet.scrambling);
            self.observe_exception(pid, start, transport_error, scrambling, outcome);
        }
        Ok(Counted::Done(outcome))
    }

    /// The continuity stage of a damaged, scrambled, duplicate or discontinuous carrier.
    #[cold]
    fn observe_exception(
        &mut self,
        pid: u16,
        start: bool,
        transport_error: bool,
        scrambling: u8,
        outcome: Option<ContinuityOutcome>,
    ) {
        let bad = if transport_error {
            Some(Error::Invalid(TRANSPORT_ERROR_INDICATOR))
        } else if scrambling != 0 {
            Some(Error::Unsupported(SCRAMBLED_PAYLOAD))
        } else if matches!(outcome, Some(ContinuityOutcome::Lost { .. })) {
            Some(Error::Invalid("TS continuity loss"))
        } else if outcome == Some(ContinuityOutcome::ExcessDuplicate) {
            Some(Error::Invalid("TS excess duplicate"))
        } else {
            None
        };
        // The outcome describes an actual counter break, not the raw flag.
        // Continuous flagged PSI/PES can continue; PCR clock transitions are
        // evaluated separately below against the selected PCR PID and raw signal.
        let counter_break = outcome == Some(ContinuityOutcome::SignalledDiscontinuity);
        if bad.is_some() || counter_break {
            self.discard_route(self.route);
        }
        if let Some(error) = bad {
            let kind = if matches!(
                outcome,
                Some(ContinuityOutcome::Lost { .. } | ContinuityOutcome::ExcessDuplicate)
            ) {
                FaultKind::Continuity
            } else {
                FaultKind::Transport
            };
            self.psi = PsiWork::Fault(TraceFault {
                kind,
                pid: Some(pid),
                location: self.location(),
                error,
                rejected: None,
            });
            self.set_stage(
                if kind == FaultKind::Continuity
                    && start
                    && outcome != Some(ContinuityOutcome::ExcessDuplicate)
                {
                    Stage::Clock
                } else {
                    Stage::Release
                },
            );
        } else if outcome == Some(ContinuityOutcome::Duplicate) {
            self.set_stage(Stage::Release);
        } else {
            self.set_stage(Stage::Clock);
        }
    }

    pub(super) fn feed<const FEED: bool>(&mut self, work: &mut WorkBudget) -> Result<()> {
        let Some(held) = self.held.as_mut() else {
            return Err(Error::Internal("TS packet missing"));
        };
        let packet = &mut held.packet;
        let pusi = packet.payload_unit_start;
        let offset = packet.payload_source_offset;
        let Route::Pes(index) = self.route else {
            if packet.payload.is_none() {
                held.stage = Stage::Release;
                return Ok(());
            }
            let entity = packet.source_id.ok_or(Error::SourceMismatch)?;
            if matches!(self.route, Route::Pat | Route::Pmt) {
                return self.feed_section::<FEED>(entity, pusi, offset, work);
            }
            held.stage = Stage::Release;
            return Ok(());
        };
        let payload = &mut packet.payload;
        let Some(bytes) = payload.take() else {
            held.stage = Stage::Release;
            return Ok(());
        };
        let Some(entity) = packet.source_id else {
            *payload = Some(bytes);
            return Err(Error::SourceMismatch);
        };
        let assembler = &mut self.routes.as_mut_slice()[index].assembler;
        let bytes = if !pusi && self.feed_omissions.is_none() {
            let Some(bytes) = assembler.retain_body_carrier(
                bytes,
                SourceLocation {
                    source: entity,
                    offset,
                },
                work,
            ) else {
                held.stage = Stage::Release;
                return Ok(());
            };
            bytes
        } else {
            bytes
        };
        let pushed = assembler.push(bytes, pusi, entity, offset);
        match pushed {
            Ok(()) => held.stage = Stage::Assemble,
            Err(rejected) => {
                *payload = Some(rejected.value);
                return Err(rejected.error);
            }
        }
        Ok(())
    }

    /// The payload stage on the PAT or PMT route: a repeat of the accepted table is
    /// recorded without parsing it again; anything else goes to the section assembler.
    #[inline(never)]
    fn feed_section<const FEED: bool>(
        &mut self,
        entity: SourceId,
        pusi: bool,
        offset: u64,
        work: &mut WorkBudget,
    ) -> Result<()> {
        let held = self
            .held
            .as_mut()
            .ok_or(Error::Internal("TS packet missing"))?;
        let packet = &mut held.packet;
        let payload = packet
            .payload
            .as_ref()
            .ok_or(Error::Internal("TS payload missing"))?;
        let pid = packet.pid;
        let table = if self.route == Route::Pat {
            PsiTable::Pat
        } else {
            PsiTable::Pmt
        };
        if pusi
            && work.remaining() >= payload.len() as u64
            && let [0, section_and_stuffing @ ..] = payload.as_ref()
            && match self.route {
                Route::Pat => self.pat.assembler.idle(),
                Route::Pmt => self.pmt.as_ref().is_some_and(|pmt| pmt.assembler.idle()),
                _ => false,
            }
            && let Some(accepted) = (match table {
                PsiTable::Pat => self.collector.active_single_section(),
                PsiTable::Pmt => self.pmt_source.as_ref(),
            })
            && let Some(stuffing) = section_and_stuffing.strip_prefix(accepted.as_ref())
            && stuffing.iter().all(|&byte| byte == 0xff)
        {
            // Reuse immutable section bytes while recording this occurrence's
            // position. The rest of the carrier is validated stuffing.
            let length = payload.len() as u64;
            if FEED && self.feed_omissions.is_some() {
                self.omit_feed_events(1)?;
            } else {
                let start = offset.checked_add(1).ok_or(Error::Overflow)?;
                self.psi = PsiWork::Section {
                    section: Section::repeated(&self.budget, pid, accepted, entity, start)?,
                    table,
                };
            }
            work.take(length);
            self.set_stage(Stage::Release);
            return Ok(());
        }
        let payload = &mut held.packet.payload;
        let assembler = if self.route == Route::Pat {
            &mut self.pat.assembler
        } else {
            &mut self
                .pmt
                .as_mut()
                .ok_or(Error::Internal("PMT route missing"))?
                .assembler
        };
        let pushed = assembler.push(
            payload
                .take()
                .ok_or(Error::Internal("TS payload missing"))?,
            pusi,
            entity,
            offset,
        );
        match pushed {
            Ok(()) => held.stage = Stage::Assemble,
            Err(rejected) => {
                *payload = Some(rejected.value);
                if rejected.error != Error::Invalid(POINTER_FIELD) {
                    return Err(rejected.error);
                }
                // This wire-syntax fault is rejected by push before acceptance.
                // Use the same explicit source-diagnostic recovery as poll faults;
                // invariant/ownership/resource errors still propagate unchanged.
                self.discard_route(self.route);
                self.psi = PsiWork::Fault(TraceFault {
                    kind: FaultKind::Psi,
                    pid: Some(pid),
                    location: self.location(),
                    error: rejected.error,
                    rejected: None,
                });
                self.set_stage(Stage::Release);
            }
        }
        Ok(())
    }
    #[cold]
    pub(super) fn discard_faulted_route(&mut self, error: Error) -> TraceEvent {
        let pid = self.held.as_ref().map(|held| held.packet.pid);
        let kind = if matches!(self.route, Route::Pes(_)) {
            FaultKind::Pes
        } else {
            FaultKind::Psi
        };
        self.discard_route(self.route);
        self.set_stage(Stage::Release);
        self.diagnostic(kind, pid, error)
    }

    // Keep elementary assembly dispatch separate from PSI and empty EOF paths.
    #[inline(never)]
    pub(super) fn poll_pes(
        assembler: &mut PesAssembler,
        retain: bool,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<Option<Pes>>> {
        if retain {
            assembler.poll(work, cancel).map(|step| step.map(Some))
        } else {
            assembler
                .poll_source::<()>(work, cancel)
                .map(|step| step.map(|()| None))
        }
    }

    pub(super) fn drain<const FEED: bool>(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<TraceEvent>> {
        let result = match self.route {
            Route::Pat | Route::Pmt => return self.drain_section(work, cancel),
            Route::Pes(index) => {
                let assembler = &mut self.routes.as_mut_slice()[index].assembler;
                let step = Self::poll_pes(
                    assembler,
                    !FEED || self.feed_omissions.is_none(),
                    work,
                    cancel,
                );
                match step {
                    Ok(AssemblyStep::Output(Some(pes))) => {
                        return Ok(Some(TraceEvent::from_assembled_pes(pes)));
                    }
                    Ok(AssemblyStep::Output(None)) => {
                        self.omit_feed_events(1)?;
                        Ok(false)
                    }
                    Ok(AssemblyStep::Yield) => Ok(false),
                    Ok(_) => Ok(true),
                    Err(error) => Err(error),
                }
            }
            Route::Clock | Route::Ignore => Ok(true),
        };
        self.finish_drain(result)
    }

    /// The assemble stage on the PAT or PMT route.
    #[inline(never)]
    fn drain_section(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<TraceEvent>> {
        let (assembler, table) = if self.route == Route::Pat {
            (&mut self.pat.assembler, PsiTable::Pat)
        } else {
            let pmt = self
                .pmt
                .as_mut()
                .ok_or(Error::Internal("PMT route missing"))?;
            (&mut pmt.assembler, PsiTable::Pmt)
        };
        let result = assembler.poll(work, cancel).map(|step| match step {
            AssemblyStep::Output(section) => {
                self.psi = PsiWork::Section { section, table };
                false
            }
            AssemblyStep::Yield => false,
            _ => true,
        });
        self.finish_drain(result)
    }
    #[inline]
    fn finish_drain(&mut self, result: Result<bool>) -> Result<Option<TraceEvent>> {
        match result {
            Ok(true) => {
                self.set_stage(Stage::Release);
                Ok(None)
            }
            Ok(false) => Ok(None),
            Err(error) if propagate_source_error(error) => Err(error),
            Err(error) => Ok(Some(self.discard_faulted_route(error))),
        }
    }
}
