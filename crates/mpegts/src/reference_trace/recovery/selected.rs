//! Packets from finite AVC carriers with a source diagnostic, cut by the fault jobs of
//! [`TransportFaultRecovery`](crate::compat::pes::TransportFaultRecovery).
use super::*;
use crate::compat::pes::fault::{is_sole_clock_fault, video_timing_hint};

/// Whether the carrier may have a fault this view selects. The carrier is held until the
/// source's own diagnostic confirms the fault.
pub(super) fn has_selected_hint(packet: &TransportPacket) -> bool {
    packet.transport_error || packet.scrambling != 0 || video_timing_hint(packet)
}

impl RecoveryObserver {
    /// Observe finite AVC packets under the selected diagnostic policies. A scope
    /// other than stream type `0x1b` and PES stream ID `0xe0` returns `Unsupported`.
    /// Other constructor failures follow [`Self::new_avc`].
    pub fn new_selected_avc_faults(
        scope: DemuxScope,
        budget: Budget,
        limits: ParseLimits,
    ) -> Result<Self> {
        if scope.stream_type != stream_type::H264 || scope.stream_id != stream_id::VIDEO_FIRST {
            return Err(Error::Unsupported(
                "selected diagnostics require explicit AVC carriage",
            ));
        }
        let mut observer = Self::new_avc(scope, budget, limits)?;
        observer.mode = RecoveryMode::SelectedFaults;
        Ok(observer)
    }
    /// Stage the source diagnostic and its complete original carrier after
    /// checking that the PCR encoding is its sole transport failure. The source
    /// scope and ordinal must match, and pending input must be drained. A refusal
    /// returns the diagnostic and charged carrier intact.
    #[expect(
        clippy::result_large_err,
        reason = "recover the original charged source diagnostic inline"
    )]
    pub fn push_diagnostic_rejection(
        &mut self,
        fault: TraceFault,
        c: SourceContext,
    ) -> std::result::Result<(), Refused<TraceFault>> {
        let admission = (|| {
            let rejected = fault
                .rejected
                .as_ref()
                .ok_or(Error::Invalid("selected rejection owner missing"))?;
            if self.mode != RecoveryMode::SelectedFaults {
                return Err(Error::Unsupported("selected diagnostics not enabled"));
            }
            self.check_next(c, rejected.source_offset())?;
            if fault.error != PesFaultKind::PcrEncoding.source_error()
                || !is_sole_clock_fault(&fault, rejected, self.scope().entity)
            {
                return Err(Error::Unsupported(
                    "selected PCR rejection is not the sole checked source fault",
                ));
            }
            Ok(rejected.source_offset())
        })();
        let offset = match admission {
            Ok(offset) => offset,
            Err(error) => {
                return Err(Refused {
                    error,
                    value: fault,
                });
            }
        };
        let job = TransportFaultJob::new_rejected(fault, c, &self.inner)?;
        self.hold(job, c, offset);
        Ok(())
    }
    /// A wrong/stale diagnostic leaves the one original pending storage intact.
    pub fn confirm_source_fault(&mut self, fault: &TraceFault, c: SourceContext) -> Result<()> {
        self.pending
            .as_mut()
            .ok_or(Error::Invalid(
                "no selected source fault awaiting diagnostic",
            ))?
            .confirm(fault, c)?;
        self.last = Some((c.source_event_ordinal, fault.location.offset));
        Ok(())
    }
    /// Advance the source clock epoch after draining a validated PCR discontinuity.
    /// Missing or out-of-order timeline context and undrained input are refused.
    /// The compatibility clock interval remains in effect.
    pub fn commit_source_timeline(&mut self, c: SourceContext) -> Result<()> {
        let Some((ordinal, old)) = self.pending_timeline else {
            return Err(Error::Unsupported(
                "no selected PCR boundary awaiting Timeline",
            ));
        };
        if self.mode != RecoveryMode::SelectedFaults
            || self.pending.is_some()
            || !self.inner.recovery_idle()
            || c.source_event_ordinal <= ordinal
            || c.epochs.configuration != old.configuration
            || c.epochs.clock != old.clock.checked_add(1).ok_or(Error::Overflow)?
            || c.byte_run_epoch.is_some()
        {
            return Err(Error::Unsupported(
                "selected source Timeline context unobserved",
            ));
        }
        self.inner.commit_clock_epoch(c);
        if let Some((ordinal, _)) = self.last.as_mut() {
            *ordinal = (*ordinal).max(c.source_event_ordinal);
        }
        self.pending_timeline = None;
        Ok(())
    }
}
