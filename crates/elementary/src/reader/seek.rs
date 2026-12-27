//! Seeking: plan, jump, and land on the unit that holds the target.
use super::{Cut, Flow, Format, Next, Phase, Reader, Wait};
use crate::stream::{SeekDetail, TRACK};
use crate::syntax::{FrameClock, Gap, Plan, SeekBasis, SeekContext};

use triergon_core::container::{Event, SeekMethod, SeekPolicy, SeekReceipt, SeekRequest};
use triergon_core::{Error, InputRequest, Result, Rounding, Time};

/// A bisecting seek stops jumping once its range is this short and reads forward.
const BISECT_SPAN: u64 = 64 << 10;

/// A seek in progress.
#[derive(Clone, Copy, Debug)]
pub(super) struct Seeking<P> {
    pub(super) requested: Time,
    pub(super) target: u64,
    pub(super) policy: SeekPolicy,
    pub(super) progress: Progress<P>,
    pub(super) method: SeekMethod,
    pub(super) basis: SeekBasis,
    pub(super) probes: u32,
    pub(super) scanned: u64,
    /// Offset of the last jump.
    pub(super) probe: u64,
}

/// What to do with the first confirmed frame at or after the input position.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(target_pointer_width = "64", repr(u8))]
pub(super) enum Progress<P> {
    Bisect {
        clock: P,
        high: u64,
        low: (u64, u64),
    },
    Estimate {
        start: u64,
    },
    /// The low end of a bisection, from which reading goes forward if its frame starts
    /// by the target: a seek point may misstate its sample.
    Low,
    Forward,
    VerifyEstimate {
        offset: u64,
        sample: u64,
    },
}

/// How a seek following `plan` gets to its landing, and what the landing time rests on.
fn foundation<P>(plan: &Plan<P>) -> (SeekMethod, SeekBasis) {
    match *plan {
        Plan::Bisect { method, .. } => (method, SeekBasis::Exact),
        Plan::Estimate { basis, .. } => (
            if basis == SeekBasis::Toc {
                SeekMethod::Index
            } else {
                SeekMethod::BoundedScan
            },
            basis,
        ),
        Plan::Scan(_) => (SeekMethod::Restart, SeekBasis::Exact),
    }
}

impl<F: Format> Reader<F> {
    /// Advance the seek's input position and remember what to do with the next sync.
    pub(super) fn jump(
        &mut self,
        mut seeking: Seeking<F::FrameClock>,
        plan: Plan<F::FrameClock>,
    ) -> Result<InputRequest> {
        let (offset, progress) = match plan {
            Plan::Bisect {
                low, high, clock, ..
            } if high.saturating_sub(low.0) > BISECT_SPAN
                && seeking.probes < self.limits.seek_probes =>
            {
                (
                    low.0 + (high - low.0) / 2,
                    Progress::Bisect { low, high, clock },
                )
            }
            Plan::Bisect { low, .. } => {
                self.next_pts = i64::try_from(low.1).map_err(|_| Error::Overflow)?;
                (low.0, Progress::Low)
            }
            Plan::Estimate { offset, start, .. } => (offset, Progress::Estimate { start }),
            Plan::Scan(start) => (
                start,
                match seeking.progress {
                    verify @ Progress::VerifyEstimate { .. } => verify,
                    _ => Progress::Forward,
                },
            ),
        };
        // An estimate past the end lands on the last bytes and falls back from there.
        let offset = self
            .input
            .capabilities()
            .length
            .map_or(offset, |length| offset.min(length));
        let request = self.input.reset(offset)?;
        if matches!(plan, Plan::Scan(_)) {
            self.next_pts = 0;
        }
        seeking.progress = progress;
        seeking.probe = offset;
        seeking.probes += 1;
        self.seeking = Some(seeking);
        self.phase = Phase::Sync { at: 0, scanned: 0 };
        Ok(request)
    }

    /// A sync found after a jump.
    #[inline(always)]
    pub(super) fn seek_found(
        &mut self,
        seeking: Seeking<F::FrameClock>,
        header: F::Header,
    ) -> Result<Next> {
        let offset = self.input.position();
        match seeking.progress {
            Progress::Low => {
                let late = self
                    .format
                    .first_sample(&header)
                    .is_some_and(|sample| sample > seeking.target);
                if late && self.audio_start.is_some_and(|start| seeking.probe > start) {
                    let mut seeking = seeking;
                    let plan = self.plan_below(&mut seeking);
                    let request = self.jump(seeking, plan)?;
                    return Ok(Flow::Wait(Wait::Input(request)));
                }
                self.seeking = Some(Seeking {
                    progress: Progress::Forward,
                    ..seeking
                });
                self.phase = Phase::Frame(Cut::found(header));
                Ok(Flow::Ready(None))
            }
            Progress::Forward | Progress::VerifyEstimate { .. } => {
                self.phase = Phase::Frame(Cut::found(header));
                Ok(Flow::Ready(None))
            }
            Progress::Bisect { low, high, clock } => {
                let sample = clock.first_sample(&header);
                let (low, high) = if offset < high && sample <= seeking.target {
                    ((offset, sample), high)
                } else {
                    (low, seeking.probe)
                };
                let request = self.jump(
                    seeking,
                    Plan::Bisect {
                        low,
                        high,
                        method: seeking.method,
                        clock,
                    },
                )?;
                Ok(Flow::Wait(Wait::Input(request)))
            }
            Progress::Estimate { start } => {
                let basis = seeking.basis;
                let context = self.seek_context(start);
                let mut sample = self.format.estimate(offset, context, basis);
                let mut cut = Cut::found(header);
                if sample > seeking.target && F::GAP == Gap::PrependToNext && offset > seeking.probe
                {
                    if basis == SeekBasis::Bitrate {
                        // Confirm whether the bitrate jump reached a packet boundary
                        // or the middle of a frame by reading from the first frame.
                        let mut seeking = seeking;
                        seeking.progress = Progress::VerifyEstimate {
                            offset: seeking.probe,
                            sample: self.format.estimate(seeking.probe, context, basis),
                        };
                        let request = self.jump(seeking, Plan::Scan(start))?;
                        return Ok(Flow::Wait(Wait::Input(request)));
                    }
                    if let Ok(lead) = usize::try_from(offset - seeking.probe) {
                        sample = self.format.estimate(seeking.probe, context, basis);
                        self.input.reset(seeking.probe)?;
                        cut = Cut::at(lead);
                    }
                }
                self.next_pts = i64::try_from(sample).map_err(|_| Error::Overflow)?;
                self.phase = Phase::Frame(cut);
                Ok(Flow::Ready(Some(Event::Seek(
                    self.land(seeking, self.next_pts)?,
                ))))
            }
        }
    }

    /// The source ended without a sync after a jump.
    pub(super) fn seek_exhausted(&mut self, mut seeking: Seeking<F::FrameClock>) -> Result<Next> {
        let plan = match seeking.progress {
            // No frame starts after the probe: the target lies before it.
            Progress::Bisect { low, clock, .. } => Plan::Bisect {
                low,
                high: seeking.probe,
                method: seeking.method,
                clock,
            },
            // The estimate fell past the last frame: count from the start instead.
            Progress::Estimate { start } => {
                seeking.method = SeekMethod::Restart;
                seeking.basis = SeekBasis::Exact;
                Plan::Scan(start)
            }
            Progress::Low if seeking.probe > self.audio_start.unwrap_or(0) => {
                self.plan_below(&mut seeking)
            }
            Progress::Low | Progress::Forward | Progress::VerifyEstimate { .. } => {
                self.seeking = None;
                return Ok(Flow::Wait(Wait::End));
            }
        };
        self.jump(seeking, plan)
            .map(|request| Flow::Wait(Wait::Input(request)))
    }

    /// Plan again below the last jump, whose seek point has no frame starting by the
    /// target. Every jump counts against [`Limits::seek_probes`](crate::Limits), after
    /// which the seek reads from the start.
    #[cold]
    pub(super) fn plan_below(&self, seeking: &mut Seeking<F::FrameClock>) -> Plan<F::FrameClock> {
        let context = SeekContext {
            audio_start: self.audio_start.unwrap_or(0),
            audio_end: Some(seeking.probe),
        };
        let plan = if seeking.probes < self.limits.seek_probes {
            self.format.plan_seek(seeking.target, context)
        } else {
            Plan::Scan(context.audio_start)
        };
        (seeking.method, seeking.basis) = foundation(&plan);
        plan
    }

    fn seek_context(&self, audio_start: u64) -> SeekContext {
        SeekContext {
            audio_start,
            audio_end: self.audio_end.or(self.input.capabilities().length),
        }
    }

    /// Finish the seek at a unit starting at `landing`.
    pub(super) fn land(
        &mut self,
        mut seeking: Seeking<F::FrameClock>,
        landing: i64,
    ) -> Result<SeekReceipt> {
        if let Progress::VerifyEstimate { offset, sample } = seeking.progress
            && (self.input.position() != offset || u64::try_from(landing) != Ok(sample))
        {
            seeking.basis = SeekBasis::Exact;
            seeking.method = SeekMethod::Restart;
        }
        debug_assert!(self.opened.is_some(), "a seek requires an open stream");
        let landing_time = Time::from_ticks(i128::from(landing), self.packet_time_base)?;
        let discard_until = match seeking.policy {
            SeekPolicy::PlaybackPreroll => seeking.requested.max(landing_time),
            SeekPolicy::PreviousRandomAccess => landing_time,
        };
        let receipt = SeekReceipt {
            requested: seeking.requested,
            landing: landing_time,
            discard_until,
            method: seeking.method,
            scanned_bytes: seeking.scanned,
            replays_from_start: self.audio_start == Some(self.input.position()),
        };
        self.last_seek = Some(SeekDetail {
            receipt,
            basis: seeking.basis,
            probes: seeking.probes,
        });
        self.seeking = None;
        Ok(receipt)
    }

    /// Plan a seek and make its first jump.
    pub(super) fn start_seek(&mut self, request: SeekRequest) -> Result<InputRequest> {
        if request.track != TRACK {
            return Err(Error::Invalid("seek track is not the stream's"));
        }
        let (Some((track, reference)), Some(audio_start)) = (&self.opened, self.audio_start) else {
            return Err(Error::Invalid("seek before the stream is open"));
        };
        let context = self.seek_context(audio_start);
        // A seek reads the first sequence again.
        self.sequence_pending = false;
        let target = request
            .target
            .to_i64_ticks(track.time_base(), Rounding::Floor)?
            .max(0) as u64;
        // An estimated landing for playback aims early enough for the preroll and one
        // frame of error; exact plans read forward to the target either way.
        let aim = match request.policy {
            SeekPolicy::PlaybackPreroll => target.saturating_sub(
                u64::from(F::PREROLL + 1) * u64::from(self.format.samples(reference)),
            ),
            SeekPolicy::PreviousRandomAccess => target,
        };
        let plan = if self.input.capabilities().random_access {
            self.format.plan_seek(aim, context)
        } else {
            Plan::Scan(audio_start)
        };
        let (method, basis) = foundation(&plan);
        self.jump(
            Seeking {
                requested: request.target,
                target,
                policy: request.policy,
                progress: Progress::Forward,
                method,
                basis,
                probes: 0,
                scanned: 0,
                probe: 0,
            },
            plan,
        )
    }
}
