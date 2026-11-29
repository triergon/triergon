//! Delivery of validated PES continuations to a feed.
use super::DiscontinuityFlag;
use super::TraceEvent;
use super::{Route, TransportStream};
use crate::ParseLimits;
use crate::SourceEpochs;
use crate::pes::PesAssembler;
use crate::psi::DescriptorNamespace;
use crate::transport::carrier::{PLAIN_PAYLOAD_BYTES, TS188_BYTES, payload_only_continuation};
use crate::transport::framer::FramedCarrier;
use crate::transport::{Continuity, TransportFramer, TransportPacket};
use std::ops::Deref;
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Error, InputCursor, Result, Step, WorkBudget};

/// A TS188 source that validates PES and offers continuation carriers to a
/// compatible PES observer. Published events retain their source order.
#[derive(Debug)]
#[repr(transparent)]
pub struct TransportFeed(pub(super) TransportStream);

impl Deref for TransportFeed {
    type Target = TransportStream;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TransportFeed {
    /// Read one independent segment, sharing complete carriers with the
    /// input window and validating source PES without retaining it. Feed
    /// callers still receive transport packets, program tables and faults. Limits and
    /// program selection follow [`TransportStream::new_single_program_segment`].
    pub fn segment(
        budget: Budget,
        limits: ParseLimits,
        descriptor_namespace: DescriptorNamespace,
    ) -> Result<Self> {
        let mut stream =
            TransportStream::new_single_program_segment(budget, limits, descriptor_namespace)?;
        stream.framer.share_input();
        stream.feed_omissions = Some(0);
        Ok(Self(stream))
    }

    /// Read a sequential TS188 input for a progressive feed: continuation carriers of a PES
    /// are offered to the feed once their continuity is checked
    /// ([`Self::poll_feed_carriers`]); PAT, PMT, continuity breaks, clock transitions and
    /// faults are published as events. Limits and program selection follow
    /// [`TransportStream::new_single_program_segment`].
    pub fn progressive(
        budget: Budget,
        limits: ParseLimits,
        descriptor_namespace: DescriptorNamespace,
    ) -> Result<Self> {
        let mut stream =
            TransportStream::new_single_program_segment(budget, limits, descriptor_namespace)?;
        stream.framer.compact_progressive_input();
        stream.feed_omissions = Some(0);
        stream.feed_validated_carriers = true;
        Ok(Self(stream))
    }

    /// Advances to the next published source event without accepting continuations.
    /// The parser still counts suppressed source events.
    pub fn poll(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<TraceEvent>> {
        self.poll_feed(input, work, cancel, &mut |_, _, _, _| {
            Ok(FeedContinuation::Emit)
        })
    }

    /// Number of source events suppressed since the last call.
    pub fn take_feed_omissions(&mut self) -> u64 {
        self.0.take_feed_omissions()
    }

    /// Begin a new source epoch after all pending work has drained.
    /// Fails if a carrier or section is still being processed.
    pub fn discontinuity(&mut self) -> Result<()> {
        self.0.discontinuity()
    }

    /// Declare logical EOF once the last physical input entity has drained.
    pub fn end_of_source(&mut self) -> Result<()> {
        self.0.end_of_source()
    }

    /// Offer stable PES continuations to a feed before publishing a trace event.
    /// The callback receives the number of preceding events omitted in this poll
    /// window and the current source epochs. Buffered consumes the carrier,
    /// and Yield consumes it and returns control to the feed. Both advance
    /// the omitted count. Emit and errors must leave the carrier unchanged.
    /// After an error, the carrier is retained for ordinary transport delivery.
    pub fn poll_feed(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        consume: &mut impl FnMut(
            &mut TransportPacket,
            u64,
            SourceEpochs,
            &mut WorkBudget,
        ) -> Result<FeedContinuation>,
    ) -> Result<Step<TraceEvent>> {
        // This mode offers literal carriers only; anything else would be emitted as it is.
        self.0.poll_feed_inner::<false, false>(
            input,
            work,
            cancel,
            |item, omitted, epochs, work| {
                let FeedItem::Carrier(FeedCarrier(FramedCarrier::Packet(packet))) = item else {
                    return Ok(FeedContinuation::Emit);
                };
                consume(packet, omitted, epochs, work)
            },
        )
    }

    /// Like poll_feed, with compact carriers for ordinary progressive TS188
    /// continuations. Emit and errors retain the full transport event.
    pub fn poll_feed_carriers(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        consume: &mut impl FnMut(
            FeedCarrier<'_>,
            u64,
            SourceEpochs,
            &mut WorkBudget,
        ) -> Result<FeedContinuation>,
    ) -> Result<Step<TraceEvent>> {
        // These modes offer no payload runs; a declined run would fall back to its carriers.
        let mut single = |item: FeedItem<'_>, omitted, epochs, work: &mut WorkBudget| {
            let FeedItem::Carrier(carrier) = item else {
                return Ok(FeedContinuation::Emit);
            };
            consume(carrier, omitted, epochs, work)
        };
        if self.0.feed_validated_carriers {
            self.0
                .poll_feed_inner::<true, false>(input, work, cancel, &mut single)
        } else {
            self.0
                .poll_feed_inner::<false, false>(input, work, cancel, &mut single)
        }
    }

    /// Like [`Self::poll_feed_carriers`], with shared-window runs of complete TS188 carriers
    /// on progressive feeds. Accept a run with
    /// [`FeedPayloadRun::append_ready`](crate::stream::FeedPayloadRun::append_ready). The
    /// callback’s [`FeedContinuation`] applies to ordinary carriers. Invalid input and
    /// cancellation use the same errors as the ordinary feed, and callback errors propagate.
    pub fn poll_feed_with_payload_runs(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        consume: &mut impl FnMut(
            FeedItem<'_>,
            u64,
            SourceEpochs,
            &mut WorkBudget,
        ) -> Result<FeedContinuation>,
    ) -> Result<Step<TraceEvent>> {
        if self.0.feed_validated_carriers {
            self.0
                .poll_feed_inner::<true, true>(input, work, cancel, consume)
        } else {
            self.0
                .poll_feed_inner::<false, false>(input, work, cancel, consume)
        }
    }
}

/// Disposition of a validated PES body carrier offered directly to a feed.
#[derive(Debug)]
pub enum FeedContinuation {
    /// The feed left the carrier unchanged; the poll publishes it as a transport event.
    Emit,
    /// The feed took the carrier; the poll counts its events as omitted and reads the
    /// next carrier.
    Buffered,
    /// The feed took the carrier; the poll counts its events as omitted and returns
    /// `Yield`.
    Yield,
}

/// A validated continuation of a selected PES, offered to the feed callback.
#[derive(Debug)]
pub struct FeedCarrier<'a>(pub(crate) &'a mut FramedCarrier);

impl FeedCarrier<'_> {
    /// The 13-bit PID of the carrier.
    pub fn pid(&self) -> u16 {
        self.0.pid()
    }
}

/// An ordinary carrier or a shared-window prefix offered to a progressive feed.
#[derive(Debug)]
pub enum FeedItem<'a> {
    /// One validated PES continuation carrier.
    Carrier(FeedCarrier<'a>),
    /// Two or more payload-only continuations on one PID in the shared input window,
    /// accepted only through [`FeedPayloadRun::append_ready`].
    PayloadRun(FeedPayloadRun<'a>),
}

// Per carrier: input, header inspection, source PES, observer append and event.
pub(crate) const PAYLOAD_RUN_WORK: u64 =
    TS188_BYTES as u64 + 2 + (PLAIN_PAYLOAD_BYTES as u64 + 1) + 2 + 1;

pub(crate) fn matches_payload_header(ts: &[u8], pid: u16, counter: u8) -> bool {
    let expected = 0x4700_0010 | (u32::from(pid) << 8) | u32::from(counter);
    // Transport priority is the only bit ignored by the continuation check.
    ts.first_chunk::<4>()
        .is_some_and(|header| u32::from_be_bytes(*header) & !0x0020_0000 == expected)
}

/// A run of same-PID continuation carriers available to a feed callback.
#[derive(Debug)]
pub struct FeedPayloadRun<'a> {
    pub(crate) input: &'a mut InputCursor,
    pub(crate) framer: &'a mut TransportFramer,
    pub(crate) continuity: &'a mut Continuity,
    pub(crate) assembler: &'a mut PesAssembler,
    pub(crate) omissions: &'a mut u64,
    pub(crate) cancel: &'a AtomicBool,
    pub(crate) epochs: SourceEpochs,
    pub(crate) pid: u16,
    pub(crate) counter: u8,
    pub(crate) maximum: usize,
}

impl FeedPayloadRun<'_> {
    /// The 13-bit PID every carrier of the run shares.
    pub fn pid(&self) -> u16 {
        self.pid
    }
}

impl TransportStream {
    pub(super) fn validate_feed_continuation(
        &mut self,
        carrier: &FramedCarrier,
        work: &mut WorkBudget,
    ) -> Result<bool> {
        let pid = carrier.pid();
        if self.feed_omissions.is_none()
            || (self.pcr_pid == Some(pid) && self.clock_flag == DiscontinuityFlag::Pending)
        {
            return Ok(false);
        }
        let Route::Pes(index) = self.route else {
            return Ok(false);
        };
        let (counter, payload_len) = match carrier {
            FramedCarrier::Packet(packet) => {
                if packet.payload_unit_start
                    || packet.discontinuity_indicator()
                    || packet.transport_error
                    || packet.scrambling != 0
                    || (self.pcr_pid == Some(pid)
                        && packet.adaptation.as_ref().is_some_and(|a| a.pcr.is_some()))
                {
                    return Ok(false);
                }
                let Some(payload) = packet.payload.as_ref() else {
                    return Ok(false);
                };
                (packet.continuity_counter, payload.len())
            }
            FramedCarrier::Plain(packet) => (packet.counter(), 188 - packet.payload_start()),
        };
        let route = &mut self.routes.as_mut_slice()[index];
        let continuity = &mut route.continuity;
        if payload_len == 0 || !continuity.expects_payload_counter(counter) {
            return Ok(false);
        }
        let assembler = &mut route.assembler;
        let Some(completed) = assembler.validate_body_carrier(payload_len, work)? else {
            return Ok(false);
        };
        match carrier {
            FramedCarrier::Packet(packet) => continuity.record_continuation(packet),
            FramedCarrier::Plain(packet) => {
                let source = packet
                    .source
                    .as_ref()
                    .ok_or(Error::Internal("missing continuation source"))?;
                continuity.record_plain_continuation(source.as_ref(), counter);
            }
        }
        if self.pcr_pid == Some(pid) {
            self.clock_flag = DiscontinuityFlag::Clear;
        }
        // Transport is observed first in the full trace. Count continuity
        // only when the consumer asks for the next source event.
        self.deferred_feed_events = 1 + u64::from(completed);
        Ok(true)
    }

    pub(super) fn try_feed_payload_run(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        consume: &mut impl FnMut(
            FeedItem<'_>,
            u64,
            SourceEpochs,
            &mut WorkBudget,
        ) -> Result<FeedContinuation>,
    ) -> Result<bool> {
        if work.remaining() <= 2 * PAYLOAD_RUN_WORK
            || input.buffered().len() < 2 * TS188_BYTES
            || !self.framer.retained_payload_window(input)
        {
            return Ok(false);
        }
        let buffered = input.buffered();
        let Some((pid, counter)) = payload_only_continuation(&buffered[..TS188_BYTES]) else {
            return Ok(false);
        };
        if !matches_payload_header(
            &buffered[TS188_BYTES..2 * TS188_BYTES],
            pid,
            (counter + 1) & 15,
        ) || (self.pcr_pid == Some(pid) && self.clock_flag == DiscontinuityFlag::Pending)
        {
            return Ok(false);
        }
        let Route::Pes(index) = self.route_for_carrier(pid) else {
            return Ok(false);
        };
        let epochs = self.source_epochs();
        let route = &mut self.routes.as_mut_slice()[index];
        let Some(omissions) = self.feed_omissions.as_mut() else {
            return Ok(false);
        };
        let continuity = &mut route.continuity;
        let assembler = &mut route.assembler;
        let maximum = assembler.body_run_capacity(PLAIN_PAYLOAD_BYTES);
        if maximum < 2 || !continuity.expects_payload_counter(counter) {
            return Ok(false);
        }
        let before = *omissions;
        let result = consume(
            FeedItem::PayloadRun(FeedPayloadRun {
                input,
                framer: &mut self.framer,
                continuity,
                assembler,
                omissions,
                cancel,
                epochs,
                pid,
                counter,
                maximum,
            }),
            before,
            epochs,
            work,
        );
        let accepted = *omissions != before;
        if accepted {
            self.entity_end = None;
            self.route = Route::Pes(index);
            if self.pcr_pid == Some(pid) {
                self.clock_flag = DiscontinuityFlag::Clear;
            }
        }
        result?;
        Ok(accepted)
    }
}
