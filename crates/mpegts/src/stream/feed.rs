//! Delivery of validated PES continuations to a feed.
use super::DiscontinuityFlag;
use super::{Route, TransportStream};
use crate::ParseLimits;
use crate::SourceEpochs;
use crate::pes::PesAssembler;
use crate::psi::DescriptorNamespace;
use crate::transport::carrier::{PLAIN_PAYLOAD_BYTES, TS188_BYTES, payload_only_continuation};
use crate::transport::framer::FramedCarrier;
use crate::transport::{Continuity, TransportFramer};
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Error, InputCursor, Result, WorkBudget};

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
    pub(crate) fn new_feed<const PROGRESSIVE: bool>(
        budget: Budget,
        limits: ParseLimits,
        namespace: DescriptorNamespace,
    ) -> Result<Self> {
        let mut stream = Self::new_single_program_segment(budget, limits, namespace)?;
        if PROGRESSIVE {
            stream.framer.compact_progressive_input();
            stream.feed_validated_carriers = true;
        } else {
            stream.framer.share_input();
        }
        stream.feed_omissions = Some(0);
        Ok(stream)
    }

    pub(crate) fn provides_feed_runs(&self) -> bool {
        self.feed_validated_carriers
    }

    pub(super) fn validate_feed_continuation(
        &mut self,
        carrier: &FramedCarrier,
        work: &mut WorkBudget,
    ) -> Result<bool> {
        let pid = carrier.pid();
        let carries_pcr = self.pcr_pid() == Some(pid);
        if self.feed_omissions.is_none()
            || (carries_pcr && self.clock_flag == DiscontinuityFlag::Pending)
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
                    || (carries_pcr && packet.adaptation.as_ref().is_some_and(|a| a.pcr.is_some()))
                {
                    return Ok(false);
                }
                let Some(payload) = packet.payload.as_ref() else {
                    return Ok(false);
                };
                (packet.continuity_counter, payload.len())
            }
            FramedCarrier::Plain(packet) => {
                (packet.counter(), TS188_BYTES - packet.payload_start())
            }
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
        if carries_pcr {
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
        let carries_pcr = self.pcr_pid() == Some(pid);
        if !matches_payload_header(
            &buffered[TS188_BYTES..2 * TS188_BYTES],
            pid,
            (counter + 1) & 15,
        ) || (carries_pcr && self.clock_flag == DiscontinuityFlag::Pending)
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
            if carries_pcr {
                self.clock_flag = DiscontinuityFlag::Clear;
            }
        }
        result?;
        Ok(accepted)
    }
}
