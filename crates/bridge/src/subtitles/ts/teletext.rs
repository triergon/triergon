//! DVB teletext subtitles in TS (EN 300 472), decoded to timed text.
//!
//! [`TeletextTsBridge`] takes the strict PES of one teletext stream of an
//! active PMT (stream type 0x06 with a teletext descriptor in a DVB namespace)
//! and decodes each data field with FFmpeg's teletext decoder
//! ([`Decoder`]). A page becomes an opaque ASS [`TextSource`] for the
//! [`TextBridge`](crate::subtitles::text::TextBridge); an empty page clears the
//! screen.
//!
//! Subtitles take the PES time on the player's timeline, bounded by the
//! program clock as FFmpeg's demuxer bounds it ([`pcr_bounded_pts`]): the
//! bridge reads the PCR from the transport packets the player delivers
//! ([`TeletextTsBridge::observe`]).
use crate::subtitles::text::{AssIdentity, TextSource, receiver_timing};
use crate::subtitles::ts::{PesBinding, PesData, Taken, TakenPes};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{
    Bytes, Error, Result, Rounding, Time, TimeBase, WorkBudget, container::CodecId,
};
use triergon_mpegts::clock::SourceTimestamp;
use triergon_mpegts::compat::pes::pcr_bounded_pts;
use triergon_mpegts::pes::Pes;
use triergon_mpegts::stream::TraceEvent;
use triergon_mpegts::transport::TransportPacket;
use triergon_playback::{Event, Output, TsEvent};
use triergon_subtitles::PacketClock;
use triergon_subtitles::compat::teletext::{Decoded, Decoder, Options, Refusal};

/// Drain calls after the last packet, as the reference makes at most.
const MAX_DRAIN: u8 = 64;
/// Unit starts remembered until their PES arrives.
const UNIT_STARTS: usize = 4;

/// What a poll did.
#[derive(Debug)]
pub enum TeletextStep {
    /// Push the next PES.
    NeedPacket,
    /// The work budget ran out; poll again.
    Yield,
    /// A page for the text bridge.
    Cue(TextSource),
    /// An empty page: clear what is shown.
    Clear {
        /// When to clear, on the player's timeline, if known.
        at: Option<Time>,
    },
    /// The decoder refused the packet; decoding continues with the next.
    Refused(Refusal),
    /// The player discarded a PES of the PID and reported this fault in its
    /// place. Push the next.
    Discarded(Error),
    /// Input finished and the decoder drained.
    Finished,
}

/// One teletext stream of one active PMT. A new playback generation, PMT
/// epoch or TS clock epoch needs a new bridge.
#[derive(Debug)]
pub struct TeletextTsBridge {
    binding: PesBinding,
    clock: ProgramClock,
    decoder: Decoder,
    header: Bytes,
    pending: Option<Pending>,
    sequence: u64,
    end: End,
}

#[derive(Clone, Copy, Debug)]
enum End {
    Open,
    Draining(u8),
    Finished,
}

impl TeletextTsBridge {
    /// Bind to `pid` of the active PMT `output`; it must carry teletext.
    pub fn new(output: &Output, pid: u16, options: Options, packet_limit: usize) -> Result<Self> {
        let (binding, stream) = PesBinding::new(output, pid, packet_limit)?;
        if stream.codec() != Some(CodecId::DvbTeletext) {
            return Err(Error::Unsupported(
                "teletext bridge requires DVB teletext signalling",
            ));
        }
        let decoder = Decoder::new(binding.pool(), options)?;
        let header = Bytes::copy_from_slice(binding.pool(), decoder.header().as_bytes())?;
        Ok(Self {
            clock: ProgramClock {
                pcr_pid: binding.pcr_pid,
                pid,
                pcr: None,
                starts: [None; UNIT_STARTS],
                next: 0,
            },
            binding,
            decoder,
            header,
            pending: None,
            sequence: 0,
            end: End::Open,
        })
    }

    /// The ASS script header the cues refer to.
    pub fn header(&self) -> &Bytes {
        &self.header
    }

    /// Read the program clock from a player output. Offer every output of the
    /// source in delivery order, before the PES it precedes is pushed; other
    /// events are ignored.
    pub fn observe(&mut self, output: &Output) -> Result<()> {
        if output.source_id() != self.binding.source() {
            return Err(Error::SourceMismatch);
        }
        if output.generation() != self.binding.generation() {
            return Err(Error::StaleGeneration {
                expected: self.binding.generation(),
                received: output.generation(),
            });
        }
        if let Event::Ts(TsEvent {
            source: TraceEvent::Transport(packet),
            ..
        }) = output.event()
        {
            self.clock.observe(packet);
        }
        Ok(())
    }

    /// Moves the next PES of this stream out of `mailbox`, or the fault the
    /// player reported for the PID in place of one, which the next poll returns
    /// as [`TeletextStep::Discarded`]. A busy bridge returns `false`.
    /// A refused output or one whose time overflows stays in the mailbox.
    pub fn push(&mut self, mailbox: &mut Option<Output>) -> Result<bool> {
        if mailbox.is_some() && !matches!(self.end, End::Open) {
            return Err(Error::Invalid("teletext bridge input after EOF"));
        }
        if self.pending.is_some() {
            return Ok(false);
        }
        let packet = self
            .binding
            .take(mailbox, |pes, pts, _| self.clock.presentation(pes, pts))?;
        let (pes, pts) = match packet {
            None => return Ok(false),
            Some(Taken::Discarded(error)) => {
                self.pending = Some(Pending::Discarded(error));
                return Ok(true);
            }
            Some(Taken::Pes(TakenPes { pes, timing })) => (pes, timing),
        };
        self.pending = Some(Pending::Pes(PesData::new(pes, self.binding.pool()), pts));
        Ok(true)
    }

    /// Marks the end of the PID's PES.
    pub fn finish_input(&mut self) {
        if matches!(self.end, End::Open) {
            self.end = End::Draining(0);
        }
    }

    /// Gather and decode the pushed PES. A decode needs
    /// [`Decoder::MAX_PACKET_WORK`] of `work`. With less, the bridge yields
    /// and keeps any pending packet. Cancellation drops the pending packet
    /// and ends the bridge.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<TeletextStep> {
        if cancel.load(Ordering::Relaxed) {
            self.pending = None;
            self.end = End::Finished;
            return Err(Error::Cancelled);
        }
        let decoded = if let Some(Pending::Discarded(error)) = self.pending {
            self.pending = None;
            return Ok(TeletextStep::Discarded(error));
        } else if let Some(Pending::Pes(data, pts)) = &mut self.pending {
            let Some(raw) = data.poll(self.binding.pool(), work)? else {
                return Ok(TeletextStep::Yield);
            };
            let decoded = self
                .decoder
                .decode(raw, PacketClock::from_microseconds(*pts), work)?;
            if matches!(decoded, Decoded::Yield) {
                return Ok(TeletextStep::Yield);
            }
            self.pending = None;
            decoded
        } else {
            match self.end {
                End::Open => return Ok(TeletextStep::NeedPacket),
                End::Finished => return Ok(TeletextStep::Finished),
                End::Draining(drains) => {
                    let decoded =
                        self.decoder
                            .decode(&[], PacketClock::from_microseconds(None), work)?;
                    if matches!(decoded, Decoded::Yield) {
                        return Ok(TeletextStep::Yield);
                    }
                    self.end = if matches!(decoded, Decoded::Nothing) || drains + 1 == MAX_DRAIN {
                        End::Finished
                    } else {
                        End::Draining(drains + 1)
                    };
                    decoded
                }
            }
        };
        let subtitle = match decoded {
            Decoded::Yield => return Ok(TeletextStep::Yield),
            Decoded::Nothing => {
                return Ok(match self.end {
                    End::Open => TeletextStep::NeedPacket,
                    End::Draining(_) => TeletextStep::Yield,
                    End::Finished => TeletextStep::Finished,
                });
            }
            Decoded::Refused(refusal) => return Ok(TeletextStep::Refused(refusal)),
            Decoded::Ready(subtitle) => subtitle,
        };
        let Some(line) = subtitle.ass else {
            let at = subtitle
                .pts
                .map(|us| Time::new(i128::from(us), 1_000_000))
                .transpose()?;
            return Ok(TeletextStep::Clear { at });
        };
        // `u32::MAX`: shown until the next page.
        let display = Some(subtitle.end_display).filter(|&ms| ms != u32::MAX);
        let cue = TextSource::ass_event(
            self.binding.pool(),
            &self.header,
            line.as_bytes(),
            receiver_timing(subtitle.pts, display)?,
            AssIdentity {
                source: self.binding.source(),
                generation: self.binding.generation(),
                sequence: self.sequence,
            },
        )?;
        self.sequence += 1;
        Ok(TeletextStep::Cue(cue))
    }
}

/// What a pushed output left for the next poll.
#[derive(Debug)]
enum Pending {
    /// A PES being gathered, and its time in microseconds.
    Pes(PesData, Option<i64>),
    /// The fault the player reported for a PES it discarded.
    Discarded(Error),
}

/// The program clock at the stream's unit starts, kept until their PES arrive.
#[derive(Debug)]
struct ProgramClock {
    pcr_pid: u16,
    pid: u16,
    /// The base of the last PCR on the PCR PID.
    pcr: Option<u64>,
    /// Unit starts by payload source offset, with the PCR base before each.
    starts: [Option<(u64, Option<u64>)>; UNIT_STARTS],
    next: usize,
}

impl ProgramClock {
    fn observe(&mut self, packet: &TransportPacket) {
        if packet.pid == self.pcr_pid
            && let Some(pcr) = packet.adaptation.as_ref().and_then(|a| a.pcr)
        {
            self.pcr = Some(pcr.base);
        }
        if packet.pid == self.pid && packet.payload_unit_start {
            self.starts[self.next] = Some((packet.payload_source_offset, self.pcr));
            self.next = (self.next + 1) % UNIT_STARTS;
        }
    }

    /// The PES time bounded by the PCR before its unit start. A failed projection
    /// leaves the remembered start available to the caller's next attempt.
    fn presentation(&mut self, pes: &Pes, pts: Option<SourceTimestamp>) -> Result<Option<i64>> {
        let Some(start) = pes.header_source_ranges.as_slice().first() else {
            return Ok(None);
        };
        let Some(entry) = self
            .starts
            .iter_mut()
            .find(|entry| entry.is_some_and(|(offset, _)| offset == start.offset))
        else {
            return Ok(None);
        };
        let pcr = entry.and_then(|(_, pcr)| pcr);
        let time = bounded_ticks(pts, pcr)?
            .map(|ticks| {
                let ticks = i64::try_from(ticks).map_err(|_| Error::Overflow)?;
                TimeBase::HZ_90000.rescale(ticks, TimeBase::MICROSECONDS, Rounding::NearestAway)
            })
            .transpose()?;
        *entry = None;
        Ok(time)
    }
}

fn bounded_ticks(pts: Option<SourceTimestamp>, pcr: Option<u64>) -> Result<Option<i128>> {
    let Some(pts) = pts else {
        return Ok(None);
    };
    let (Some(raw), Some(ticks)) = (pts.raw33, pts.ticks90) else {
        return Ok(None);
    };
    let Some(bounded) = pcr_bounded_pts(Some(raw), pcr) else {
        return Ok(None);
    };
    let delta = i128::from(bounded) - i128::from(raw);
    ticks.checked_add(delta).map(Some).ok_or(Error::Overflow)
}

#[cfg(test)]
mod tests {
    use super::bounded_ticks;
    use triergon_mpegts::clock::{
        ClockKey, SourceClockAnchor, SourceClockSample, SourceTimePolicy, source_timestamp,
    };

    #[test]
    fn pcr_projection_applies_the_difference_before_adding_to_source_ticks() {
        let key = ClockKey {
            tsid: 1,
            program: 1,
            pcr_pid: 256,
            epoch: 0,
        };
        let raw = (1 << 33) - 1;
        let pts = source_timestamp(
            Some(raw),
            key,
            SourceTimePolicy::Bounded(SourceClockAnchor {
                key,
                sample: SourceClockSample::Pts90(i128::MAX),
                maximum_distance27: 0,
            }),
        )
        .unwrap();
        assert_eq!(bounded_ticks(Some(pts), Some(raw)), Ok(Some(i128::MAX)));
        assert_eq!(
            bounded_ticks(Some(pts), Some(raw + 1)),
            Err(triergon_core::Error::Overflow)
        );
    }
}
