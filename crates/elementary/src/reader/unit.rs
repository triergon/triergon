//! Access units: delimiting one from the bytes at the reader's position, and delivering
//! it.
use super::seek::Progress;
use super::sync::{Scan, SyncResult, SyncSearch, scan};
use super::{Format, Next, Phase, Reader, Then};
use crate::input::{Flow, Wait};
use crate::stream::Packet;
use crate::syntax::{Gap, Length, Probe};
use crate::tags::{TRAILING_DECIDE, TRAILING_PROBE, Trailing, trailing};
use std::sync::atomic::AtomicBool;
use triergon_core::container::{Event, SeekPolicy};
use triergon_core::{Error, Result, WorkBudget};

/// The access unit being delimited. Offsets are from the start of the view.
#[derive(Clone, Copy, Debug)]
pub(super) struct Cut<H> {
    /// Bytes before the unit's first header that belong to its packet.
    lead: usize,
    /// Start of the frame being measured.
    frame: usize,
    current: Option<Frame<H>>,
    /// Next candidate of a frame-end search.
    search: usize,
    /// A tentative recovery boundary during length search, or the next unscanned
    /// byte during resync after a known end.
    gap: usize,
}

#[derive(Clone, Copy, Debug)]
struct Frame<H> {
    unit: H,
    header: H,
    end: Option<usize>,
}

impl<H: Copy> Frame<H> {
    fn first(header: H) -> Self {
        Self {
            unit: header,
            header,
            end: None,
        }
    }
}

impl<H: Copy> Cut<H> {
    pub(super) fn at(lead: usize) -> Cut<H> {
        Cut {
            lead,
            frame: lead,
            current: None,
            search: 0,
            gap: 0,
        }
    }

    pub(super) fn found(header: H) -> Cut<H> {
        Cut {
            current: Some(Frame::first(header)),
            ..Cut::at(0)
        }
    }
}

/// What follows a delimited unit.
#[derive(Clone, Copy, Debug)]
enum After {
    /// The next unit, with this many bytes before its header.
    Frame {
        lead: usize,
    },
    /// Drop bytes, then the next unit.
    Drop(usize),
    Trailing,
    End,
}

impl After {
    /// Bytes to drop after the unit, and what follows them.
    fn then<H>(self) -> (u64, Then<H>) {
        match self {
            After::Frame { lead } => (0, Then::Frame(lead)),
            After::Drop(len) => (len as u64, Then::Frame(0)),
            After::Trailing => (0, Then::Trailing),
            After::End => (0, Then::End),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Unit<H> {
    len: usize,
    header: H,
    complete: bool,
    after: After,
}

/// A searched frame's end, or a later start when damage obscures that end.
enum Boundary {
    End(usize),
    RecoverAt(usize),
}

impl<F: Format> Reader<F> {
    pub(super) fn frame(
        &mut self,
        mut cut: Cut<F::Header>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Next> {
        match self.delimit(&mut cut, work, cancel)? {
            Flow::Wait(wait) => {
                self.phase = Phase::Frame(cut);
                Ok(Flow::Wait(wait))
            }
            Flow::Ready(None) => Ok(Flow::Ready(None)),
            Flow::Ready(Some(unit)) => self.emit(cut, unit, work, cancel),
        }
    }

    /// Find the extent of the unit at `cut` and what follows it. `Ready(None)` when no
    /// header starts the unit.
    fn delimit(
        &mut self,
        cut: &mut Cut<F::Header>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Flow<Option<Unit<F::Header>>>> {
        loop {
            let mut frame = if let Some(frame) = cut.current {
                frame
            } else {
                let at_end = match self.need(cut.frame + F::PROBE, work, cancel)? {
                    Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
                    Flow::Ready(_) => self.input.ended(),
                };
                let view = self.input.view();
                if at_end && cut.frame >= view.len() {
                    // Bytes after the last frame that start none (FFmpeg delivers them).
                    return Ok(match (cut.lead, self.last) {
                        (0, _) | (_, None) => Flow::Wait(Wait::End),
                        (lead, Some(header)) => Flow::Ready(Some(Unit {
                            len: lead.min(view.len()),
                            header,
                            complete: false,
                            after: After::End,
                        })),
                    });
                }
                let header = match self.format.probe(&view[cut.frame..]) {
                    Probe::Header(header) if self.continues(&header) => header,
                    _ => {
                        debug_assert_eq!(cut.frame, cut.lead);
                        self.phase = Phase::Sync { at: 0, scanned: 0 };
                        return Ok(Flow::Ready(None));
                    }
                };
                *cut.current.insert(Frame::first(header))
            };
            let framed = |len, complete, after| {
                Ok(Flow::Ready(Some(Unit {
                    len,
                    header: frame.unit,
                    complete,
                    after,
                })))
            };
            let end = match frame.end {
                Some(end) => end,
                None => match self.format.length(&frame.header) {
                    Length::Known(len) => cut.frame + len,
                    Length::Search { minimum } => {
                        match self.search_end(cut, frame.header, minimum, work, cancel)? {
                            Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
                            Flow::Ready(Boundary::End(end)) => end,
                            Flow::Ready(Boundary::RecoverAt(next)) => {
                                if let Some(seeking) = &mut self.seeking {
                                    seeking.scanned += next as u64;
                                }
                                self.phase = Phase::Discard {
                                    left: next as u64,
                                    then: Then::Frame(0),
                                };
                                return Ok(Flow::Ready(None));
                            }
                        }
                    }
                },
            };
            if end - cut.lead > self.limits.frame_bytes {
                return Err(Error::Limit {
                    requested: end - cut.lead,
                    maximum: self.limits.frame_bytes,
                });
            }
            frame.end = Some(end);
            cut.current = Some(frame);
            let mut at_end = match self.need(end + F::PROBE.max(TRAILING_PROBE), work, cancel)? {
                Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
                Flow::Ready(_) => self.input.ended(),
            };
            let view_len = self.input.view().len();
            if end > view_len {
                return framed(view_len, false, After::End);
            }
            if end == view_len && at_end {
                let complete = match self.format.length(&frame.header) {
                    Length::Known(_) => true,
                    Length::Search { minimum } => end - cut.frame >= minimum,
                };
                return framed(end, complete, After::End);
            }
            let mut decision =
                trailing(&self.input.view()[end..], self.remaining_after(end), at_end);
            if decision == Trailing::Undecided {
                at_end = match self.need(end + TRAILING_DECIDE, work, cancel)? {
                    Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
                    Flow::Ready(_) => self.input.ended(),
                };
                decision = trailing(&self.input.view()[end..], self.remaining_after(end), at_end);
            }
            if let Trailing::Tag(_) = decision {
                return framed(end, true, After::Trailing);
            }
            if let Probe::Header(next) = self.format.probe(&self.input.view()[end..]) {
                if self.continues(&next) {
                    if self.format.joins(&frame.unit, &next) {
                        cut.frame = end;
                        frame.header = next;
                        frame.end = None;
                        cut.current = Some(frame);
                        continue;
                    }
                    return framed(end, true, After::Frame { lead: 0 });
                }
                if F::SEQUENCE_CLOCK_HZ != 0 {
                    match self.confirmed_sequence(end, &next, work, cancel)? {
                        Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
                        Flow::Ready(true) => {
                            self.sequence_pending = true;
                            return framed(end, true, After::End);
                        }
                        Flow::Ready(false) => {}
                    }
                }
            }
            let found = match self.resync(cut, end, work, cancel)? {
                Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
                Flow::Ready(found) => found,
            };
            let view_len = self.input.view().len();
            let (len, after) = match (F::GAP, found) {
                (Gap::AppendToPrevious, Some(next)) => (next, After::Frame { lead: 0 }),
                (Gap::AppendToPrevious, None) => (view_len, After::End),
                (Gap::PrependToNext, Some(next)) => (end, After::Frame { lead: next - end }),
                (Gap::PrependToNext, None) => (
                    end,
                    After::Frame {
                        lead: view_len - end,
                    },
                ),
                (Gap::Drop, Some(next)) => (end, After::Drop(next - end)),
                (Gap::Drop, None) => (end, After::End),
            };
            return framed(len, true, after);
        }
    }

    /// Whether `next`, the header after the frame ending at `end`, which does not
    /// continue the stream, starts a new sequence: its declared end has another
    /// header, a trailing tag or the source end. Otherwise it is a false sync
    /// to search past.
    #[cold]
    fn confirmed_sequence(
        &mut self,
        end: usize,
        next: &F::Header,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Flow<bool>> {
        let Length::Known(len) = self.format.length(next) else {
            return Ok(Flow::Ready(false));
        };
        let after = end + len;
        let at_end = match self.need(after + F::PROBE.max(TRAILING_PROBE), work, cancel)? {
            Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
            Flow::Ready(_) => self.input.ended(),
        };
        let view = self.input.view();
        Ok(Flow::Ready(view.get(after..).is_some_and(|rest| {
            matches!(self.format.probe(rest), Probe::Header(_))
                || at_end && rest.is_empty()
                || matches!(
                    trailing(rest, self.remaining_after(after), at_end),
                    Trailing::Tag(_)
                )
        })))
    }

    /// Search for the end of a frame whose header gives no length: the next header of
    /// the stream that the format accepts as its end, or the end of the audio.
    fn search_end(
        &mut self,
        cut: &mut Cut<F::Header>,
        header: F::Header,
        minimum: usize,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Flow<Boundary>> {
        let mut p = cut.search.max(cut.frame + minimum.max(1));
        loop {
            let at_end = match self.need(p + F::PROBE, work, cancel)? {
                Flow::Wait(wait) => {
                    cut.search = p;
                    return Ok(Flow::Wait(wait));
                }
                Flow::Ready(_) => self.input.ended(),
            };
            if p - cut.frame > self.limits.frame_bytes {
                return Err(Error::Limit {
                    requested: p - cut.frame,
                    maximum: self.limits.frame_bytes,
                });
            }
            let view = self.input.view();
            let candidate = match scan(view, p, F::SYNC, work) {
                Scan::Found(candidate) => candidate,
                Scan::Passed(next) if next < view.len() || !at_end => {
                    p = next;
                    continue;
                }
                Scan::Passed(_) => {
                    let end = self.tail_end(cut.frame, minimum);
                    let boundary = if cut.gap != 0
                        && view.get(cut.gap..end).is_some_and(|frame| {
                            matches!(self.format.probe(frame), Probe::Header(header)
                                if matches!(self.format.length(&header), Length::Search { minimum }
                                    if frame.len() >= minimum)
                                    && self.format.checks(frame))
                        }) {
                        Boundary::RecoverAt(cut.gap)
                    } else if self
                        .format
                        .max_frame_size()
                        .is_some_and(|max| end - cut.frame > max)
                        && !self.format.checks(&view[cut.frame..end])
                    {
                        Boundary::RecoverAt(end)
                    } else {
                        Boundary::End(end)
                    };
                    return Ok(Flow::Ready(boundary));
                }
                Scan::Spent => {
                    cut.search = p;
                    return Ok(Flow::Wait(Wait::Yield));
                }
            };
            match self.format.probe(&view[candidate..]) {
                Probe::Header(next) if self.continues(&next) => {
                    if self.format.numbers_on(&header, &next)
                        || self.format.checks(&view[cut.frame..candidate])
                    {
                        return Ok(Flow::Ready(Boundary::End(candidate)));
                    }
                    if self.format.follows_gap(&header, &next)
                        && let Some(start) = self.confirm_recovery(&mut cut.gap, next, candidate)
                    {
                        return Ok(Flow::Ready(Boundary::RecoverAt(start)));
                    }
                    p = candidate + 1;
                }
                Probe::Short if !at_end => {
                    p = candidate;
                    if let Flow::Wait(wait) = self.need(candidate + F::PROBE, work, cancel)? {
                        cut.search = p;
                        return Ok(Flow::Wait(wait));
                    }
                }
                _ => p = candidate + 1,
            }
        }
    }

    /// A valid header after a numbering gap is tentative until a frame check
    /// confirms it. Two successive header checks and the declared byte bound can
    /// also locate a damaged frame whose decoder will decide whether to use it.
    #[cold]
    fn confirm_recovery(
        &self,
        tentative: &mut usize,
        next: F::Header,
        candidate: usize,
    ) -> Option<usize> {
        let start = std::mem::replace(tentative, candidate);
        if start == 0 {
            return None;
        }
        let frame = &self.input.view()[start..candidate];
        let Probe::Header(header) = self.format.probe(frame) else {
            return None;
        };
        let Length::Search { minimum } = self.format.length(&header) else {
            return None;
        };
        if frame.len() < minimum {
            return None;
        }
        (self.format.checks(frame)
            || self
                .format
                .max_frame_size()
                .is_some_and(|max| frame.len() <= max)
                && self.format.numbers_on(&header, &next))
        .then_some(start)
    }

    /// The end of the last frame when the search reached the end of the source: before
    /// a trailing tag if the frame's own check confirms that end, else the source end.
    fn tail_end(&self, frame: usize, minimum: usize) -> usize {
        let view = self.input.view();
        let earliest = frame + minimum;
        let confirmed = |end: usize| self.format.checks(&view[frame..end]);
        if let Some(ape) = view
            .get(earliest..)
            .and_then(|rest| rest.windows(8).position(|w| w == b"APETAGEX"))
            .map(|at| earliest + at)
            && confirmed(ape)
        {
            return ape;
        }
        let id3v1 = view.len().saturating_sub(128);
        if id3v1 >= earliest && view[id3v1..].starts_with(b"TAG") && confirmed(id3v1) {
            return id3v1;
        }
        view.len()
    }

    /// The next confirmed header of the stream after a frame ending at `end`, `None`
    /// when the source ends first.
    fn resync(
        &mut self,
        cut: &mut Cut<F::Header>,
        end: usize,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Flow<Option<usize>>> {
        let mut at = cut.gap.max(end + 1);
        let outcome = self.scan_headers(&mut at, SyncSearch::AfterFrame { end }, work, cancel)?;
        Ok(match outcome {
            Flow::Ready(SyncResult::Header(_)) => Flow::Ready(Some(at)),
            Flow::Ready(SyncResult::End | SyncResult::DropPrefix) => Flow::Ready(None),
            Flow::Wait(wait) => {
                cut.gap = at;
                Flow::Wait(wait)
            }
        })
    }

    /// Deliver, skip or land on a delimited unit.
    fn emit(
        &mut self,
        cut: Cut<F::Header>,
        unit: Unit<F::Header>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Next> {
        let header = unit.header;
        let pts = self
            .format
            .first_sample(&header)
            .map_or(Ok(self.next_pts), i64::try_from)
            .map_err(|_| Error::Overflow)?;
        let mut duration = self.format.samples(&header);
        if F::SEQUENCE_CLOCK_HZ != 0 {
            duration *= self
                .format
                .ticks_per_sample(&header, self.packet_time_base.denominator());
        }
        let (extra, then) = unit.after.then();
        if let Some(seeking) = self.seeking.as_mut()
            && matches!(
                seeking.progress,
                Progress::Forward | Progress::VerifyEstimate { .. }
            )
        {
            let preroll = match seeking.policy {
                SeekPolicy::PreviousRandomAccess => 0,
                SeekPolicy::PlaybackPreroll => i64::from(F::PREROLL),
            };
            let reach = pts + i64::from(duration) * (1 + preroll);
            let target = i64::try_from(seeking.target).map_err(|_| Error::Overflow)?;
            if reach <= target
                && (!matches!(unit.after, After::End)
                    || F::SEQUENCE_CLOCK_HZ != 0 && self.sequence_pending)
            {
                // Before the target: read past the unit without delivering it.
                self.next_pts = pts + i64::from(duration);
                seeking.scanned += unit.len as u64;
                self.phase = Phase::Discard {
                    left: unit.len as u64 + extra,
                    then,
                };
                return Ok(Flow::Ready(None));
            }
            let seeking = *seeking;
            self.phase = Phase::Frame(cut);
            return Ok(Flow::Ready(Some(Event::Seek(self.land(seeking, pts)?))));
        }
        let offset = self.input.position();
        let Some(data) = self.input.take(unit.len, work, cancel)? else {
            self.phase = Phase::Frame(cut);
            return Ok(Flow::Wait(Wait::Yield));
        };
        debug_assert!(
            self.opened.is_some(),
            "the frame phase requires an open stream"
        );
        let packet = Packet {
            data,
            offset,
            pts,
            duration,
            time_base: self.packet_time_base,
            trim: self.format.trim(pts, &header),
            complete: unit.complete,
        };
        self.next_pts = pts + i64::from(duration);
        self.last = Some(header);
        self.phase = if extra > 0 {
            Phase::Discard { left: extra, then }
        } else {
            Self::resume(then)
        };
        Ok(Flow::Ready(Some(Event::Packet(packet))))
    }
}
