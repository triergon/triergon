//! Format-specific <=192-byte carry, not an I/O cursor/token framework.
use crate::transport::carrier::{PlainCarrier, PlainContinuation, TS188_BYTES};
use crate::transport::{
    RejectedTransport, SYNC, TransportInspection, TransportInspector, TransportPacket,
};
use crate::{AssemblyStep, PacketFormat};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{
    Budget, BudgetVec, ByteStorageAddress, Bytes, Error, InputCursor, InputToken, Result, SourceId,
    SourceLocation, Step, WorkBudget,
};

const MAX_SHARED_INPUT_CAPACITY: usize = 128 * 1024;
const MAX_PROGRESSIVE_SHARED_CAPACITY: usize = 4 * 1024;
const MAX_PROGRESSIVE_SHARED_WINDOWS: usize = 4;

/// A validated run of null carriers on the source grid. The shared backing
/// span includes every opaque M2TS prefix and every byte of null payload.
#[derive(Clone, Debug)]
pub struct NullCarrierRun {
    bytes: Bytes,
    format: PacketFormat,
    start: SourceLocation,
}

impl NullCarrierRun {
    /// The run's source bytes: whole packets, prefixes included.
    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }

    /// Common carrier format of the run, including whether each carrier has an M2TS prefix.
    pub fn format(&self) -> PacketFormat {
        self.format
    }

    /// Where the run's first packet starts in the source.
    pub fn start(&self) -> SourceLocation {
        self.start
    }

    /// The number of packets in the run.
    pub fn len(&self) -> usize {
        self.bytes.len() / self.format.bytes()
    }

    /// Whether the run covers zero carriers. Source polls emit only nonempty runs.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Expand the zero-based carrier index to its original packet and physical byte offset.
    /// An index outside `0..len()` returns `Invalid`.
    pub fn packet(&self, index: usize) -> Result<TransportPacket> {
        if index >= self.len() {
            return Err(Error::Invalid("null carrier index"));
        }
        let stride = self.format.bytes();
        let at = index * stride;
        let bytes = self.bytes.slice(at..at + stride)?;
        let mut packet =
            crate::transport::parse_transport(bytes, self.format, self.start.offset + at as u64)?;
        packet.source_id = Some(self.start.source);
        Ok(packet)
    }
}

// H.222.0 2.4.3.3–4. Limit the fast path to clear, unflagged null
// packets with payload and no adaptation syntax beyond a zero flags byte.
fn plain_null(ts: &[u8]) -> bool {
    if ts[0] != SYNC || ts[1] & 0xdf != 0x1f || ts[2] != 0xff {
        return false;
    }
    match ts[3] & 0xf0 {
        0x10 => true,
        0x30 => ts[4] == 0 || (ts[4] == 1 && ts[5] == 0),
        _ => false,
    }
}

/// The outcome of one [`SliceTransportFramer::push`].
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "one bounded inline packet per poll; boxing would introduce another allocation and budget owner"
)]
pub enum FrameState {
    /// A complete, accepted transport packet.
    Packet(TransportPacket),
    /// All supplied bytes were taken into a partial packet; supply more input.
    NeedInput,
    /// The work budget ran out; push the same input again.
    Yield,
    /// The packet failed; see [`TransportFramer::take_rejection`] for a rejected carrier.
    Error(Error),
}
/// The result of one [`SliceTransportFramer::push`]: how many input bytes it took and what it produced.
#[derive(Debug)]
pub struct FrameStep {
    /// Input bytes consumed from the front of the supplied slice; honour it on every state, errors
    /// included.
    pub consumed: usize,
    /// What the push produced.
    pub state: FrameState,
}

#[derive(Debug)]
pub(crate) enum FramedCarrier {
    Packet(TransportPacket),
    Plain(PlainContinuation),
}

impl FramedCarrier {
    pub(crate) fn pid(&self) -> u16 {
        match self {
            Self::Packet(packet) => packet.pid,
            Self::Plain(packet) => packet.pid(),
        }
    }

    pub(crate) fn into_packet(self) -> Result<TransportPacket> {
        match self {
            Self::Packet(packet) => Ok(packet),
            Self::Plain(packet) => packet.into_packet(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BufferedCarrier {
    Carry,
    Shared,
    Progressive,
}

/// Frames 188- or 192-byte transport packets from an input cursor.
#[derive(Debug)]
// Preserve the 64-bit carry offset and the surrounding stream layout.
#[cfg_attr(target_pointer_width = "64", repr(C))]
pub struct TransportFramer {
    shared_owner: Option<ByteStorageAddress>,
    start: Option<u64>,
    next: Option<u64>,
    token: Option<InputToken>,
    entity: Option<SourceId>,
    last_packet_offset: Option<u64>,
    push_ack: Option<(u64, usize)>,
    inspection: Option<TransportInspector>,
    rejection: Option<RejectedTransport>,
    carry: BudgetVec<u8>,
    budget: Budget,
    progressive_windows: [Option<Bytes>; MAX_PROGRESSIVE_SHARED_WINDOWS],
    format: PacketFormat,
    pcr_policy: crate::transport::PcrPolicy,
    entity_end_seen: bool,
    buffered_carrier: BufferedCarrier,
}
#[cfg(target_pointer_width = "64")]
const _: () = assert!(
    size_of::<TransportFramer>() == 808 && std::mem::offset_of!(TransportFramer, carry) == 656
);

impl TransportFramer {
    /// A framer for `format` that charges its partial-packet carry to `budget`.
    pub fn new(budget: Budget, format: PacketFormat) -> Self {
        Self {
            carry: BudgetVec::new(&budget),
            budget,
            format,
            pcr_policy: crate::transport::PcrPolicy::Strict,
            buffered_carrier: BufferedCarrier::Carry,
            shared_owner: None,
            progressive_windows: [const { None }; MAX_PROGRESSIVE_SHARED_WINDOWS],
            start: None,
            next: None,
            token: None,
            entity: None,
            entity_end_seen: false,
            last_packet_offset: None,
            inspection: None,
            rejection: None,
            push_ack: None,
        }
    }
    pub(crate) fn share_input(&mut self) {
        self.buffered_carrier = BufferedCarrier::Shared;
    }

    pub(crate) fn set_pcr_policy(&mut self, policy: crate::transport::PcrPolicy) {
        self.pcr_policy = policy;
    }

    pub(crate) fn carry_storage(&self) -> Result<usize> {
        crate::table_storage(&self.carry)
    }

    pub(crate) fn compact_progressive_input(&mut self) {
        self.buffered_carrier = BufferedCarrier::Progressive;
    }

    /// Drops any partial packet, pending inspection and rejection, and forgets the input position.
    pub fn discard(&mut self) {
        self.carry = BudgetVec::new(&self.budget);
        self.start = None;
        self.next = None;
        self.token = None;
        self.entity = None;
        self.entity_end_seen = false;
        self.last_packet_offset = None;
        self.inspection = None;
        self.rejection = None;
        self.push_ack = None;
    }
    /// Byte offset of the packet being framed, or else of the last complete packet; `None` before
    /// any input.
    pub fn pending_or_last_packet_offset(&self) -> Option<u64> {
        self.start.or(self.last_packet_offset)
    }
    pub(crate) fn accepts_observed_input(&self, input: &InputCursor) -> bool {
        self.token.is_none() || self.observed_input(input)
    }
    pub(crate) fn observed_input(&self, input: &InputCursor) -> bool {
        self.entity == Some(input.source()) && self.token.as_ref() == Some(&input.token())
    }
    pub(crate) fn observed_entity_end(&self, input: &InputCursor) -> bool {
        self.entity_end_seen
            && self.observed_input(input)
            && self.inspection.is_none()
            && self.carry.is_empty()
    }
    /// The carrier whose inspection failed the last push or poll, with its original bytes and
    /// faults; `None` once taken, after [`Self::discard`], or when that failure was not a
    /// rejected carrier.
    pub fn take_rejection(&mut self) -> Option<RejectedTransport> {
        self.rejection.take()
    }
    fn complete(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<TransportPacket>> {
        let inspection = if let Some(ref mut inspection) = self.inspection {
            inspection
        } else {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(None);
            }
            let carry = std::mem::replace(&mut self.carry, BudgetVec::new(&self.budget));
            let source = match carry.freeze() {
                Ok(source) => source,
                Err(error) => {
                    self.carry = error.value;
                    return Err(error.error);
                }
            };
            let start = self
                .start
                .take()
                .ok_or(Error::Invalid("missing packet start"))?;
            if !cancel.load(Ordering::Relaxed)
                && let Some(carrier) = PlainCarrier::inspect(&source, self.format, start, work)
            {
                self.last_packet_offset = Some(start);
                return carrier
                    .into_packet(source, self.format, start, self.entity)
                    .map(Some);
            }
            self.inspect(source, start)?
        };
        let result = inspection.poll(work, cancel)?;
        match result {
            AssemblyStep::Yield => Ok(None),
            AssemblyStep::Output(TransportInspection::Accepted(packet)) => {
                self.inspection = None;
                Ok(Some(packet))
            }
            AssemblyStep::Output(TransportInspection::Rejected(rejected)) => {
                let error = rejected.error();
                self.rejection = Some(rejected);
                self.inspection = None;
                Err(error)
            }
            _ => Err(Error::Invalid("carrier inspection state")),
        }
    }
    fn inspect(&mut self, source: Bytes, start: u64) -> Result<&mut TransportInspector> {
        self.last_packet_offset = Some(start);
        Ok(self.inspection.insert(
            TransportInspector::detached(source, self.format, start, self.entity)
                .map_err(|failure| failure.error)?
                .pcr_policy(self.pcr_policy),
        ))
    }

    fn share_buffered_owner(
        shared_owner: &mut Option<ByteStorageAddress>,
        input: &InputCursor,
    ) -> bool {
        let Some(window) = input.buffered_owner() else {
            return false;
        };
        // One bounded owner per segment. A short read backed by an oversized
        // allocation must not keep that capacity alive through a PES span.
        let capacity = window.retained_capacity();
        if capacity > MAX_SHARED_INPUT_CAPACITY || capacity > window.len().saturating_mul(8) {
            return false;
        }
        let address = window.storage_address();
        // Address reuse requires the former allocation and all its views to
        // have dropped. At most one shared backing allocation can be live.
        *shared_owner.get_or_insert(address) == address
    }

    fn release_unused_windows(retained: &mut [Option<Bytes>]) {
        for slot in retained {
            if slot
                .as_ref()
                .is_some_and(|window| !window.has_shared_storage())
            {
                *slot = None;
            }
        }
    }

    fn share_progressive_window(retained: &mut [Option<Bytes>], input: &InputCursor) -> bool {
        let Some(window) = input.buffered_owner() else {
            return false;
        };
        // The most recent window is first, so the next carrier usually
        // needs only one storage comparison.
        if let Some(index) = retained.iter().position(|slot| {
            slot.as_ref()
                .is_some_and(|previous| previous.shares_storage_with(window))
        }) {
            retained.swap(0, index);
            return true;
        }
        Self::release_unused_windows(retained);
        let Some(index) = retained.iter().position(Option::is_none) else {
            return false;
        };
        // Small, tight windows can stay charged while an unfinished PES
        // retains their carriers. Keep room for the next source reply.
        let capacity = window.retained_capacity();
        let charge = window.retained_storage_bytes();
        if capacity > MAX_PROGRESSIVE_SHARED_CAPACITY
            || capacity > window.len()
            || window.len() < 2 * PacketFormat::Ts188.bytes()
            || input.budget().available() < input.request().maximum.saturating_add(2 * charge)
        {
            return false;
        }
        retained[index] = Some(window.clone());
        retained.swap(0, index);
        true
    }

    /// The cursor is already bound by the feed loop. Reuse the window admitted
    /// by its last carrier so a probe never changes window retention.
    pub(crate) fn retained_payload_window(&self, input: &InputCursor) -> bool {
        self.buffered_carrier == BufferedCarrier::Progressive
            && self.format == PacketFormat::Ts188
            && self.next == Some(input.position())
            && !self.entity_end_seen
            && self.start.is_none()
            && self.inspection.is_none()
            && self.rejection.is_none()
            && self.push_ack.is_none()
            && self.carry.is_empty()
            && self.progressive_windows[0]
                .as_ref()
                .zip(input.buffered_owner())
                .is_some_and(|(retained, current)| retained.shares_storage_with(current))
    }

    /// Consume a preflighted, complete prefix of the already shared window.
    pub(crate) fn read_payload_run(
        &mut self,
        input: &mut InputCursor,
        carriers: usize,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Bytes> {
        debug_assert!(self.retained_payload_window(input));
        let width = carriers * TS188_BYTES;
        let Step::Ready(bytes) = input.read_span(width, work, cancel)? else {
            return Err(Error::Invalid("validated payload run lost buffered span"));
        };
        debug_assert_eq!(bytes.len(), width);
        self.next = Some(input.position());
        self.last_packet_offset = Some(input.position() - TS188_BYTES as u64);
        Ok(bytes)
    }

    pub(crate) fn try_null_run(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<NullCarrierRun>> {
        // A changed binding, partial carrier or outstanding entity boundary
        // must go through the regular framer state machine.
        if !input.budget().same_pool(&self.budget)
            || self.entity != Some(input.source())
            || self.token.as_ref() != Some(&input.token())
            || self.next != Some(input.position())
            || self.entity_end_seen
            || self.start.is_some()
            || self.inspection.is_some()
            || self.rejection.is_some()
            || self.push_ack.is_some()
            || !self.carry.is_empty()
        {
            return Ok(None);
        }
        let stride = self.format.bytes();
        if !input.position().is_multiple_of(stride as u64) {
            return Ok(None);
        }
        let prefix = self.format.prefix_bytes();
        let granted = (work.remaining() / stride as u64).min(128) as usize;
        let mut count = 0;
        for carrier in input.buffered().chunks_exact(stride).take(granted) {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !plain_null(&carrier[prefix..]) {
                break;
            }
            count += 1;
        }
        if count == 0 {
            return Ok(None);
        }
        let start = SourceLocation {
            source: input.source(),
            offset: input.position(),
        };
        let Step::Ready(bytes) = input.read_span(count * stride, work, cancel)? else {
            return Err(Error::Invalid("validated null run lost buffered span"));
        };
        self.next = Some(input.position());
        self.last_packet_offset = Some(input.position() - stride as u64);
        Ok(Some(NullCarrierRun {
            bytes,
            format: self.format,
            start,
        }))
    }

    /// Reads the next transport packet from `input` within `work`: `Ready` with an accepted
    /// packet, `NeedInput` with the request for the next window, `Yield` when `work` is spent, or
    /// `End` where the entity ends (the caller decides whether the source ends or continues).
    ///
    /// Fails with `ForeignPool`, `StaleGeneration` or `StaleRequest` when `input` is not the
    /// cursor and request the framer is bound to, with `Cancelled` when `cancel` is set, and
    /// with the fault of a rejected carrier ([`Self::take_rejection`]).
    pub fn poll(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<TransportPacket>> {
        match self.poll_carrier::<false>(input, work, cancel)? {
            Step::Ready(carrier) => Ok(Step::Ready(carrier.into_packet()?)),
            Step::NeedInput(request) => Ok(Step::NeedInput(request)),
            Step::Yield => Ok(Step::Yield),
            Step::End(location) => Ok(Step::End(location)),
        }
    }

    pub(crate) fn poll_carrier<const DIRECT: bool>(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<FramedCarrier>> {
        self.bind_input(input)?;
        self.poll_bound_carrier::<DIRECT, false>(input, work, cancel)
    }

    pub(crate) fn bind_input(&mut self, input: &InputCursor) -> Result<()> {
        if !input.budget().same_pool(&self.budget) {
            return Err(Error::ForeignPool);
        }
        let token = input.token();
        if let Some(old) = self.token.as_ref() {
            if old.generation() != token.generation() {
                return Err(Error::StaleGeneration {
                    expected: old.generation(),
                    received: token.generation(),
                });
            }
            if old.request() != token.request() {
                let empty = self.carry.is_empty();
                if !self.entity_end_seen || !empty {
                    return Err(Error::StaleRequest {
                        expected: old.request(),
                        received: token.request(),
                    });
                }
                self.start = None;
                self.next = None;
                self.entity_end_seen = false;
                self.shared_owner = None;
            }
        }
        self.token = Some(token);
        self.entity = Some(input.source());
        Ok(())
    }

    /// The caller has bound this cursor and kept exclusive access since then.
    pub(crate) fn poll_bound_carrier<const DIRECT: bool, const OBSERVING: bool>(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<FramedCarrier>> {
        fn ready(packet: TransportPacket) -> Step<FramedCarrier> {
            Step::Ready(FramedCarrier::Packet(packet))
        }
        debug_assert_eq!(self.token.as_ref(), Some(&input.token()));
        debug_assert_eq!(self.entity, Some(input.source()));
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if self.next.is_some_and(|offset| offset != input.position()) {
                return Err(Error::Invalid("TS cursor moved without format reset"));
            }
            if self.inspection.is_some() {
                return self
                    .complete(work, cancel)
                    .map(|value| value.map_or(Step::Yield, ready));
            }
            if work.remaining() == 0 {
                return Ok(Step::Yield);
            }
            let carry = &mut self.carry;
            let missing = self.format.bytes() - carry.len();
            if missing == 0 {
                return self
                    .complete(work, cancel)
                    .map(|value| value.map_or(Step::Yield, ready));
            }
            // Inspect complete buffered carriers directly for common flags/PCR
            // layouts. Other fields use the incremental inspector.
            let tight_copy = self.buffered_carrier == BufferedCarrier::Carry
                && carry.capacity() == 0
                && work.remaining() >= missing as u64 + 2;
            if (tight_copy || self.buffered_carrier != BufferedCarrier::Carry)
                && carry.is_empty()
                && input.buffered().len() >= missing
                && work.remaining() >= missing as u64
            {
                let share = match self.buffered_carrier {
                    BufferedCarrier::Carry => false,
                    BufferedCarrier::Shared => {
                        Self::share_buffered_owner(&mut self.shared_owner, input)
                    }
                    BufferedCarrier::Progressive => {
                        Self::share_progressive_window(&mut self.progressive_windows, input)
                    }
                };
                let start = input.position();
                // A separate copy helper added 0.691% to split PSI reads, or 0.505% to seek with inlining.
                let source = if share {
                    match input.read_span(missing, work, cancel)? {
                        Step::Ready(source) => Some(source),
                        Step::NeedInput(request) => return Ok(Step::NeedInput(request)),
                        Step::Yield => return Ok(Step::Yield),
                        Step::End(location) => return Ok(Step::End(location)),
                    }
                } else {
                    // Keep a complete carrier tight when its source window
                    // cannot be shared. Reserve before advancing the cursor.
                    match Bytes::copy_from_slice(&self.budget, &input.buffered()[..missing]) {
                        Ok(source) => {
                            if !matches!(input.read_discard(missing, work, cancel)?, Step::Ready(read) if read == missing)
                            {
                                return Err(Error::Invalid("buffered carrier extent changed"));
                            }
                            if tight_copy {
                                work.take(2); // The carry reserve and freeze work.
                            }
                            Some(source)
                        }
                        Err(Error::Backpressure { .. }) if tight_copy => None,
                        Err(
                            Error::Backpressure { .. } | Error::Allocation | Error::Limit { .. },
                        ) if self.buffered_carrier == BufferedCarrier::Shared => None,
                        Err(error) => return Err(error),
                    }
                };
                if let Some(source) = source {
                    self.next = Some(input.position());
                    if !cancel.load(Ordering::Relaxed)
                        && let Some(carrier) =
                            PlainCarrier::inspect(&source, self.format, start, work)
                    {
                        self.last_packet_offset = Some(start);
                        if self.format == PacketFormat::Ts188
                            && (OBSERVING
                                || DIRECT && self.buffered_carrier == BufferedCarrier::Progressive)
                            && carrier.is_plain_continuation()
                        {
                            return Ok(Step::Ready(FramedCarrier::Plain(PlainContinuation {
                                layout: carrier,
                                source: Some(source),
                                offset: start,
                                entity: self.entity,
                            })));
                        }
                        return Ok(ready(carrier.into_packet(
                            source,
                            self.format,
                            start,
                            self.entity,
                        )?));
                    }
                    self.inspect(source, start)?;
                    continue;
                }
            }
            // Reserve before advancing the shared cursor; a failed allocation has
            // consumed no source bytes. A complete carry survives failed freeze.
            if carry.capacity() < carry.len() + missing
                && (self.buffered_carrier != BufferedCarrier::Progressive
                    || !input.buffered().is_empty())
            {
                if !work.try_charge(1) {
                    return Ok(Step::Yield);
                }
                carry.try_reserve_exact(missing)?;
            }
            let offset = input.position();
            match input.read_append(carry, missing, work, cancel)? {
                Step::Ready(_) => {
                    if self.start.is_none() {
                        self.start = Some(offset);
                    }
                    self.next = Some(input.position());
                }
                Step::NeedInput(request) => {
                    Self::release_unused_windows(&mut self.progressive_windows);
                    return Ok(Step::NeedInput(request));
                }
                Step::Yield => return Ok(Step::Yield),
                Step::End(location) => {
                    if !carry.is_empty() {
                        return Err(Error::Truncated);
                    }
                    self.entity_end_seen = true;
                    return Ok(Step::End(location));
                }
            }
        }
    }
}

/// Frames 188- or 192-byte transport packets from successive caller-provided slices.
#[repr(transparent)]
#[derive(Debug)]
pub struct SliceTransportFramer(TransportFramer);

impl SliceTransportFramer {
    /// A framer for `format` that charges its partial-packet carry to `budget`.
    pub fn new(budget: Budget, format: PacketFormat) -> Self {
        Self(TransportFramer::new(budget, format))
    }

    /// Drops any partial packet, pending inspection and rejection.
    pub fn discard(&mut self) {
        self.0.discard();
    }

    /// Takes the original carrier and faults from the last rejected inspection.
    pub fn take_rejection(&mut self) -> Option<RejectedTransport> {
        self.0.take_rejection()
    }

    /// Takes bytes of `input`, whose first byte is at source offset `offset`, into the partial
    /// packet and inspects the packet once it is complete. [`FrameStep::consumed`] counts the
    /// bytes taken on every state, errors included; supply the rest again. The last bytes of a
    /// packet count only once its inspection ends, so `Yield` and a retryable error take none
    /// of them.
    ///
    /// Fails (`FrameState::Error`) with `Invalid` for input that does not continue the last push
    /// or with `Cancelled` when `cancel` is set, and with the
    /// fault of a rejected carrier ([`Self::take_rejection`]).
    pub fn push(
        &mut self,
        input: &[u8],
        offset: u64,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> FrameStep {
        let framer = &mut self.0;
        let mut consumed = 0;
        let state = (|| {
            if cancel.load(Ordering::Relaxed) {
                return FrameState::Error(Error::Cancelled);
            }
            if let Some((held_offset, count)) = framer.push_ack {
                if offset != held_offset {
                    return FrameState::Error(Error::Invalid("pending TS input offset"));
                }
                return match framer.complete(work, cancel) {
                    Ok(Some(packet)) => {
                        consumed = count;
                        framer.push_ack = None;
                        FrameState::Packet(packet)
                    }
                    Ok(None) => FrameState::Yield,
                    Err(error) => {
                        if !crate::retryable(error) {
                            consumed = count;
                            framer.push_ack = None;
                        }
                        FrameState::Error(error)
                    }
                };
            }
            if framer.next.is_some_and(|expected| expected != offset) {
                return FrameState::Error(Error::Invalid("non-contiguous transport input"));
            }
            let carry = &mut framer.carry;
            let missing = framer.format.bytes() - carry.len();
            if missing != 0 {
                if input.is_empty() {
                    return FrameState::NeedInput;
                }
                if work.remaining() == 0 {
                    return FrameState::Yield;
                }
                if carry.capacity() < carry.len() + missing {
                    if !work.try_charge(1) {
                        return FrameState::Yield;
                    }
                    if let Err(error) = carry.try_reserve_exact(missing) {
                        return FrameState::Error(error);
                    }
                }
                let count =
                    usize::try_from(work.take(missing.min(input.len()) as u64)).unwrap_or(0);
                if count == 0 {
                    return FrameState::Yield;
                }
                let Some(next) = offset.checked_add(count as u64) else {
                    return FrameState::Error(Error::Overflow);
                };
                if let Err(error) = carry.try_extend_from_slice(&input[..count]) {
                    return FrameState::Error(error);
                }
                if framer.start.is_none() {
                    framer.start = Some(offset);
                }
                framer.next = Some(next);
                if carry.len() != framer.format.bytes() {
                    consumed = count;
                    return FrameState::NeedInput;
                }
                // Hold acknowledgement of this final chunk until its actual field
                // inspection finishes. Retried input is never copied/read again.
                framer.push_ack = Some((offset, count));
            }
            match framer.complete(work, cancel) {
                Ok(Some(packet)) => {
                    consumed = framer.push_ack.take().map_or(0, |(_, count)| count);
                    FrameState::Packet(packet)
                }
                Ok(None) => FrameState::Yield,
                Err(error) => {
                    if !crate::retryable(error) {
                        consumed = framer.push_ack.take().map_or(0, |(_, count)| count);
                    }
                    FrameState::Error(error)
                }
            }
        })();
        FrameStep { consumed, state }
    }
    /// Checks, at the logical end of the source, that the input ended on a packet boundary; not
    /// for input that is only late, a segment end or a failed source.
    ///
    /// Fails with `Truncated` when a partial packet is held and with `Invalid` while a packet's
    /// inspection is pending.
    pub fn finish(&self) -> Result<()> {
        if self.0.inspection.is_some() || self.0.push_ack.is_some() {
            return Err(Error::Invalid("TS inspection pending"));
        }
        if !self.0.carry.is_empty() {
            Err(Error::Truncated)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pes::stream_id;
    use crate::psi::stream_type;
    use crate::transport::SYNC_BYTE;
    use triergon_core::{InputWindow, SourceCapabilities};

    #[test]
    fn pcr_carriers_keep_the_packet_route_after_budget_and_cancel_retries() {
        for (high, flags) in [(1, 0x10), (0x41, 0x50)] {
            for initial_work in [188, 197, 198] {
                let budget = Budget::new(8192).unwrap();
                let mut input = InputCursor::new(
                    &budget,
                    SourceId(7),
                    SourceCapabilities {
                        length: Some(188),
                        random_access: false,
                    },
                    188,
                )
                .unwrap();
                let mut wire = [0x42; 188];
                wire[..12].copy_from_slice(&[0x47, high, 7, 0x37, 7, flags, 0, 0, 0, 0, 0x7e, 0]);
                let backing = Bytes::copy_from_slice(&budget, &wire).unwrap();
                let request = input.request();
                input
                    .provide_owned(
                        InputWindow::new(request.source, request.token, 0, backing).unwrap(),
                    )
                    .unwrap();
                let mut framer = TransportFramer::new(budget, PacketFormat::Ts188);
                framer.compact_progressive_input();
                let cancel = AtomicBool::new(true);
                let mut work = WorkBudget::new(initial_work);
                assert!(matches!(
                    framer.poll_carrier::<true>(&mut input, &mut work, &cancel),
                    Err(Error::Cancelled)
                ));
                assert_eq!(work.spent(), 0);
                assert_eq!(input.position(), 0);
                cancel.store(false, Ordering::Relaxed);
                let mut step = framer
                    .poll_carrier::<true>(&mut input, &mut work, &cancel)
                    .unwrap();
                let mut spent = work.spent();
                let packet = loop {
                    match step {
                        Step::Ready(FramedCarrier::Packet(packet)) => break packet,
                        Step::Yield => {
                            assert_eq!(input.position(), 188);
                            cancel.store(true, Ordering::Relaxed);
                            let mut retry = WorkBudget::new(1);
                            assert!(matches!(
                                framer.poll_carrier::<true>(&mut input, &mut retry, &cancel),
                                Err(Error::Cancelled)
                            ));
                            assert_eq!(retry.spent(), 0);
                            cancel.store(false, Ordering::Relaxed);
                            step = framer
                                .poll_carrier::<true>(&mut input, &mut retry, &cancel)
                                .unwrap();
                            spent += retry.spent();
                        }
                        _ => panic!("PCR carrier bypassed the ordinary packet route"),
                    }
                };
                assert_eq!(spent, 198); // 188 input bytes plus ten inspector actions.
                assert_eq!(input.position(), 188);
                assert_eq!(packet.pcr_range, Some(6..12));
                assert_eq!(
                    packet.adaptation.as_ref().unwrap().pcr,
                    Some(crate::transport::Pcr {
                        base: 0,
                        extension: 0
                    })
                );
                assert_eq!(
                    packet.adaptation.as_ref().unwrap().source.as_ref(),
                    &wire[4..12]
                );
                assert_eq!(packet.payload.as_ref().unwrap().as_ref(), &wire[12..]);
                assert_eq!(packet.payload_source_offset, 12);
                assert_eq!(packet.source_id, Some(SourceId(7)));
            }
        }
    }

    #[test]
    fn shared_segment_carriers_keep_their_owner_and_rejection_offsets() {
        let budget = Budget::new(8192).unwrap();
        let mut input = InputCursor::new(
            &budget,
            SourceId(1),
            SourceCapabilities {
                length: Some(376),
                random_access: false,
            },
            376,
        )
        .unwrap();
        let mut wire = [0xff; 376];
        wire[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
        let window = Bytes::copy_from_slice(&budget, &wire).unwrap();
        let request = input.request();
        input
            .provide_owned(
                InputWindow::new(request.source, request.token, 0, window.clone()).unwrap(),
            )
            .unwrap();
        let mut framer = TransportFramer::new(budget, PacketFormat::Ts188);
        framer.share_input();
        let cancel = AtomicBool::new(false);
        // Spend only the carrier read this call. Inspection must resume
        // without consuming the next carrier.
        assert!(matches!(
            framer
                .poll(&mut input, &mut WorkBudget::new(188), &cancel)
                .unwrap(),
            Step::Yield
        ));
        let mut work = WorkBudget::new(4096);
        let Step::Ready(packet) = framer.poll(&mut input, &mut work, &cancel).unwrap() else {
            panic!("expected the buffered carrier");
        };
        assert!(packet.source.shares_storage_with(&window));
        assert_eq!(input.position(), 188);
        assert_eq!(
            framer.poll(&mut input, &mut work, &cancel).unwrap_err(),
            Error::Invalid(SYNC_BYTE)
        );
        let rejected = framer.take_rejection().unwrap();
        assert_eq!(rejected.source_offset(), 188);
        assert_eq!(rejected.bytes().as_ref(), &wire[188..]);
        assert!(rejected.bytes().shares_storage_with(&window));
    }

    #[test]
    fn segment_carriers_copy_sparse_and_independent_windows() {
        let budget = Budget::new(256 * 1024).unwrap();
        let mut input = InputCursor::new(
            &budget,
            SourceId(1),
            SourceCapabilities {
                length: Some(3 * 188),
                random_access: false,
            },
            188,
        )
        .unwrap();
        let mut framer = TransportFramer::new(budget.clone(), PacketFormat::Ts188);
        framer.share_input();
        let mut wire = [0xff; 188];
        wire[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
        let mut owners = Vec::new();
        for (capacity, share) in [(64 * 1024, false), (188, true), (188, false)] {
            let mut data = Vec::with_capacity(capacity);
            data.extend_from_slice(&wire);
            let owner = Bytes::try_from_vec(&budget, data).unwrap();
            let request = input.request();
            input
                .provide_owned(
                    InputWindow::new(request.source, request.token, request.offset, owner.clone())
                        .unwrap(),
                )
                .unwrap();
            let Step::Ready(packet) = framer
                .poll(
                    &mut input,
                    &mut WorkBudget::new(4096),
                    &AtomicBool::new(false),
                )
                .unwrap()
            else {
                panic!("expected a complete carrier");
            };
            assert_eq!(packet.source.as_ref(), &wire);
            assert_eq!(packet.source.shares_storage_with(&owner), share);
            owners.push(owner);
        }
    }

    #[test]
    fn progressive_carriers_share_only_within_the_window_bound() {
        const WIDTH: usize = 188;
        const WINDOW: usize = 2 * WIDTH;
        let budget = Budget::new(8192).unwrap();
        let mut input = InputCursor::new(
            &budget,
            SourceId(1),
            SourceCapabilities {
                length: None,
                random_access: false,
            },
            WINDOW,
        )
        .unwrap();
        let mut framer = TransportFramer::new(budget.clone(), PacketFormat::Ts188);
        framer.compact_progressive_input();
        let mut wire = [0xff; WINDOW];
        for carrier in wire.chunks_exact_mut(WIDTH) {
            carrier[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
        }
        let cancel = AtomicBool::new(false);
        let mut retained = Vec::new();
        for index in 0..MAX_PROGRESSIVE_SHARED_WINDOWS + 2 {
            let share = index != MAX_PROGRESSIVE_SHARED_WINDOWS;
            let window = Bytes::copy_from_slice(&budget, &wire).unwrap();
            let request = input.request();
            input
                .provide_owned(
                    InputWindow::new(
                        request.source,
                        request.token,
                        request.offset,
                        window.clone(),
                    )
                    .unwrap(),
                )
                .unwrap();
            for carrier in 0..2 {
                let Step::Ready(packet) = framer
                    .poll(&mut input, &mut WorkBudget::new(4096), &cancel)
                    .unwrap()
                else {
                    panic!("expected a complete carrier");
                };
                assert_eq!(
                    packet.source_offset,
                    (index * WINDOW + carrier * WIDTH) as u64
                );
                assert_eq!(packet.source.shares_storage_with(&window), share);
                if index < MAX_PROGRESSIVE_SHARED_WINDOWS && carrier == 1 {
                    retained.push(packet);
                }
            }
            if index == MAX_PROGRESSIVE_SHARED_WINDOWS {
                drop(retained.swap_remove(0));
            }
        }
        drop(retained);
        assert!(matches!(
            framer
                .poll(&mut input, &mut WorkBudget::new(4096), &cancel)
                .unwrap(),
            Step::NeedInput(_)
        ));
        assert_eq!(budget.used(), Budget::control_storage_bytes());
    }

    #[test]
    fn progressive_continuation_moves_charged_payload_storage() {
        use crate::compat::pes::{DemuxObserver, DemuxScope, ReadyContinuation, SourceContext};
        use crate::{ParseLimits, SourceEpochs, SourceRange};

        let pool = Budget::new(8192).unwrap();
        let entity = SourceId(1);
        let mut input = InputCursor::new(
            &pool,
            entity,
            SourceCapabilities {
                length: Some(376),
                random_access: false,
            },
            376,
        )
        .unwrap();
        // One finite PES with 170 bytes in its start and 180 in its
        // continuation. The second carrier has a plain adaptation field.
        let mut wire = [0xff; 376];
        wire[..18].copy_from_slice(&[
            0x47, 0x41, 0, 0x10, 0, 0, 1, 0xe0, 1, 0x66, 0x80, 0x80, 5, 0x21, 0, 1, 0, 1,
        ]);
        wire[18..188].fill(0x11);
        wire[188..194].copy_from_slice(&[0x47, 1, 0, 0x31, 3, 0x40]);
        wire[196..].fill(0x22);
        let backing = Bytes::copy_from_slice(&pool, &wire).unwrap();
        let request = input.request();
        input
            .provide_owned(InputWindow::new(entity, request.token, 0, backing.clone()).unwrap())
            .unwrap();
        let mut framer = TransportFramer::new(pool.clone(), PacketFormat::Ts188);
        framer.compact_progressive_input();
        let cancel = AtomicBool::new(false);
        let mut work = WorkBudget::new(4096);
        let Step::Ready(FramedCarrier::Packet(start)) = framer
            .poll_carrier::<true>(&mut input, &mut work, &cancel)
            .unwrap()
        else {
            panic!("a PES start needs the ordinary carrier");
        };
        let epochs = SourceEpochs {
            clock: 0,
            configuration: 2,
        };
        let context = |source_event_ordinal| SourceContext {
            source_event_ordinal,
            epochs,
            byte_run_epoch: None,
        };
        let mut observer = DemuxObserver::new_registered(
            DemuxScope {
                program: 1,
                pid: 256,
                stream_type: stream_type::H264,
                stream_id: stream_id::VIDEO_FIRST,
                entity,
                epochs,
            },
            crate::compat::pes::RegisteredCarriage::Avc,
            pool.clone(),
            ParseLimits::default(),
        )
        .unwrap();
        observer.push(start, context(0)).unwrap();
        assert!(matches!(
            observer.poll(&mut work, &cancel).unwrap(),
            AssemblyStep::NeedPayload
        ));
        let Step::Ready(FramedCarrier::Plain(mut continuation)) = framer
            .poll_carrier::<true>(&mut input, &mut work, &cancel)
            .unwrap()
        else {
            panic!("expected a compact continuation");
        };
        assert!(
            continuation
                .source
                .as_ref()
                .unwrap()
                .shares_storage_with(&backing)
        );
        let before = pool.used();
        for (units, cancelled) in [(1, false), (2, true)] {
            let mut blocked = WorkBudget::new(units);
            assert_eq!(
                observer
                    .append_plain_continuation(
                        &mut continuation,
                        context(2),
                        &mut blocked,
                        &AtomicBool::new(cancelled),
                    )
                    .unwrap(),
                ReadyContinuation::Unhandled
            );
            assert_eq!(blocked.remaining(), units);
            assert!(continuation.source.is_some());
        }
        let mut append = WorkBudget::new(2);
        assert_eq!(
            observer
                .append_plain_continuation(&mut continuation, context(2), &mut append, &cancel)
                .unwrap(),
            ReadyContinuation::Complete
        );
        assert_eq!(append.remaining(), 0);
        assert_eq!(pool.used(), before);
        assert!(continuation.source.is_none());
        let AssemblyStep::Output(packet) = observer.poll(&mut work, &cancel).unwrap() else {
            panic!("expected the finite PES to complete");
        };
        let [first, last] = packet.spans.as_slice() else {
            panic!("expected the two original transport ranges");
        };
        assert_eq!(first.as_ref(), &wire[18..188]);
        assert_eq!(last.as_ref(), &wire[196..]);
        assert!(last.backing_bytes().shares_storage_with(&backing));
        assert_eq!(last.context, context(2));
        assert_eq!(
            last.source,
            SourceRange {
                entity,
                offset: 196,
                bytes: 180
            }
        );
        assert_eq!(
            last.transport,
            SourceRange {
                entity,
                offset: 188,
                bytes: 188
            }
        );
    }

    #[test]
    fn an_unretained_shared_carrier_returns_its_window_budget() {
        let limit = 188 + Bytes::owner_overhead_bytes() + Budget::control_storage_bytes();
        let budget = Budget::new(limit).unwrap();
        let mut input = InputCursor::new(
            &budget,
            SourceId(1),
            SourceCapabilities {
                length: Some(188),
                random_access: false,
            },
            188,
        )
        .unwrap();
        let request = input.request();
        let mut wire = [0xff; 188];
        wire[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
        input
            .provide_owned(
                InputWindow::new(
                    request.source,
                    request.token,
                    0,
                    Bytes::copy_from_slice(&budget, &wire).unwrap(),
                )
                .unwrap(),
            )
            .unwrap();
        let mut framer = TransportFramer::new(budget.clone(), PacketFormat::Ts188);
        framer.share_input();
        assert!(matches!(
            framer
                .poll(
                    &mut input,
                    &mut WorkBudget::new(4096),
                    &AtomicBool::new(false)
                )
                .unwrap(),
            Step::Ready(_)
        ));
        assert_eq!(budget.used(), Budget::control_storage_bytes());
    }

    #[test]
    fn an_unshared_window_keeps_complete_carrier_inspection() {
        let budget = Budget::new(4096).unwrap();
        let mut input = InputCursor::new(
            &budget,
            SourceId(1),
            SourceCapabilities {
                length: Some(376),
                random_access: false,
            },
            188,
        )
        .unwrap();
        let mut framer = TransportFramer::new(budget.clone(), PacketFormat::Ts188);
        framer.share_input();
        let cancel = AtomicBool::new(false);
        let mut wire = [0x55; 188];
        wire[..4].copy_from_slice(&[0x47, 0x01, 0, 0x10]);
        let mut carriers = Vec::new();
        for counter in 0..2 {
            wire[3] = 0x10 | counter;
            let request = input.request();
            let source = Bytes::copy_from_slice(&budget, &wire).unwrap();
            let address = source.storage_address();
            input
                .provide_owned(
                    InputWindow::new(request.source, request.token, request.offset, source)
                        .unwrap(),
                )
                .unwrap();
            framer.bind_input(&input).unwrap();
            let Step::Ready(FramedCarrier::Plain(carrier)) = framer
                .poll_bound_carrier::<false, true>(&mut input, &mut WorkBudget::new(4096), &cancel)
                .unwrap()
            else {
                panic!("expected a complete continuation");
            };
            let packet = carrier.into_packet().unwrap();
            assert_eq!(packet.source.as_ref(), &wire);
            assert_eq!(packet.source_offset, u64::from(counter) * 188);
            assert_eq!(packet.source.storage_address() == address, counter == 0);
            carriers.push(packet);
        }
    }

    #[test]
    fn null_runs_require_an_aligned_source_grid() {
        let budget = Budget::new(8192).unwrap();
        let mut input = InputCursor::new(
            &budget,
            SourceId(1),
            SourceCapabilities {
                length: None,
                random_access: true,
            },
            4096,
        )
        .unwrap();
        let request = input.reset(1).unwrap();
        let mut carrier = [0xff; 188];
        carrier[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
        input
            .provide_owned(
                InputWindow::new(
                    request.source,
                    request.token,
                    request.offset,
                    Bytes::copy_from_slice(&budget, &[carrier, carrier].concat()).unwrap(),
                )
                .unwrap(),
            )
            .unwrap();
        let mut framer = TransportFramer::new(budget, PacketFormat::Ts188);
        let mut work = WorkBudget::new(4096);
        let cancel = AtomicBool::new(false);
        assert!(
            matches!(framer.poll(&mut input, &mut work, &cancel).unwrap(),
            Step::Ready(packet) if packet.source_offset == 1)
        );
        assert!(
            framer
                .try_null_run(&mut input, &mut work, &cancel)
                .unwrap()
                .is_none()
        );
        assert_eq!(input.position(), 189);
        assert!(
            matches!(framer.poll(&mut input, &mut work, &cancel).unwrap(),
            Step::Ready(packet) if packet.source_offset == 189)
        );
    }
}
