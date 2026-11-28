use crate::{Engine, EngineStep, Event, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::source::{Source, SourceOwner, SourceReply};
use triergon_core::{Budget, BudgetVec, Error, InputRequest, Step, Time, TimeBase, WorkBudget};
use triergon_isobmff::compat::mov::packets::PacketCursor;
use triergon_mpegts::stream::TraceEvent;

mod mp4_demux_seek;
mod mp4_range;
mod mp4_sync_seek;
pub use mp4_demux_seek::{Mp4DemuxSeekCommand, Mp4DemuxSeekJob, Mp4DemuxSeekRequest};
pub use mp4_range::{Mp4RangeOpen, Mp4RangePlayer, Mp4RangeSeek, Mp4RangeSeekJob};
pub use mp4_sync_seek::{Mp4SyncSeekCommand, Mp4SyncSeekJob, Mp4SyncSeekRequest};
/// A track of a source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKey {
    /// A Matroska track by its track number.
    Matroska(u64),
    /// An MP4 track by its track ID.
    Mp4(u32),
    /// A transport stream track.
    Ts {
        /// The program number of the PMT that declares the stream.
        program: u16,
        /// The PID the elementary stream is carried on.
        pid: u16,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrackKind {
    Video,
    Audio,
    Subtitle,
    Other,
}
/// The tracks a player delivers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    /// Every track.
    All,
    /// At most one track of each kind; each must exist, be enabled and be of its kind.
    Tracks {
        /// The video track to deliver, if any.
        video: Option<TrackKey>,
        /// The audio track to deliver, if any.
        audio: Option<TrackKey>,
        /// The subtitle track to deliver, if any.
        subtitle: Option<TrackKey>,
    },
}
impl Selection {
    fn includes(self, key: TrackKey) -> bool {
        match self {
            Self::All => true,
            Self::Tracks {
                video,
                audio,
                subtitle,
            } => [video, audio, subtitle].contains(&Some(key)),
        }
    }
    fn validate(self, engine: &Engine) -> Result<()> {
        let Self::Tracks {
            video,
            audio,
            subtitle,
        } = self
        else {
            return Ok(());
        };
        let facts = engine.facts()?;
        for (key, kind) in [
            (video, TrackKind::Video),
            (audio, TrackKind::Audio),
            (subtitle, TrackKind::Subtitle),
        ] {
            if let Some(key) = key
                && !facts
                    .as_slice()
                    .iter()
                    .any(|f| f.key == key && f.kind == kind && f.enabled)
            {
                return Err(Error::Invalid(
                    "selected source track missing/disabled/kind",
                ));
            }
        }
        Ok(())
    }
}
/// A seek a player carries out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeekIntent {
    /// The video track the target is on.
    pub track: TrackKey,
    /// The time on `clock` presentation starts at; packets before it are
    /// delivered for decoding only.
    pub target: Time,
    /// Whether the engine reads the source again from its start to reach the target.
    pub replay_from_start: bool,
    /// The clock the target is on.
    pub clock: ClockChoice,
}
/// The clock a player times packets with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockChoice {
    /// The source's own timestamps.
    Source,
    /// The demux view's packet clocks, as FFmpeg's demuxers report them.
    Demux,
}
/// How a caller delivers an output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// A source fact without a track, such as a configuration.
    Source,
    /// A packet of a track outside the selection.
    Unselected,
    /// A packet before the seek target: decode it, but do not present it.
    DecodeOnly {
        /// Seek target on the chosen playback clock. Decode the packet without presenting it.
        until: Time,
    },
    /// A packet to present.
    Present,
    /// A packet without a presentation time on the player's clock.
    UnknownTime,
}
/// Matches outputs by source, pool, session, epoch and generation.
#[derive(Debug)]
pub struct OutputScope<Pool = Budget> {
    source: triergon_core::SourceId,
    pool: Pool,
    session: u64,
    epoch: u64,
    generation: u64,
}

impl OutputScope {
    /// Whether `output` belongs to this scope.
    #[inline]
    pub fn matches(&self, output: &Output) -> bool {
        self.source == output.source
            && self.session == output.session
            && self.epoch == output.epoch
            && self.generation == output.generation
            && self.pool.same_pool(output.pool())
    }
}

/// An event with its delivery decision and playback scope.
#[derive(Debug)]
pub struct Output {
    source: triergon_core::SourceId,
    pool: Option<Budget>,
    session: u64,
    epoch: u64,
    generation: u64,
    event: Event,
    delivery: Delivery,
    bytes: usize,
}
impl Output {
    /// The output without its event-sized storage, when it holds a Matroska event.
    #[inline]
    pub fn into_matroska_replay(self) -> Option<MatroskaReplayOutput> {
        let Event::Matroska(event) = self.event else {
            return None;
        };
        Some(MatroskaReplayOutput {
            scope: OutputScope {
                source: self.source,
                pool: self.pool,
                session: self.session,
                epoch: self.epoch,
                generation: self.generation,
            },
            event,
            delivery: self.delivery,
            bytes: self.bytes,
        })
    }

    /// The source the output came from.
    #[inline]
    pub fn source_id(&self) -> triergon_core::SourceId {
        self.source
    }
    /// Whether the output's storage is charged to `pool`.
    #[inline]
    pub fn belongs_to(&self, pool: &Budget) -> bool {
        self.pool().same_pool(pool)
    }
    /// The budget the output's storage is charged to.
    #[expect(
        clippy::expect_used,
        reason = "an output without a payload budget of its own stores the player's"
    )]
    pub fn pool(&self) -> &Budget {
        // Only events without a payload budget keep a separate budget handle.
        Self::event_budget(&self.event)
            .or(self.pool.as_ref())
            .expect("output without a payload budget retains its allocation budget")
    }

    #[inline]
    fn event_budget(event: &Event) -> Option<&Budget> {
        match event {
            Event::Matroska(triergon_matroska::Event::Packet(packet)) => {
                Some(packet.configuration.budget())
            }
            Event::DemuxPes { packet, .. } => Some(packet.spans.budget()),
            Event::Ts(event) => match &event.source {
                TraceEvent::Transport(packet) => Some(packet.source.budget()),
                TraceEvent::Section(section) => Some(section.bytes().budget()),
                TraceEvent::Pes(packet) => Some(packet.header_source_ranges.budget()),
                _ => None,
            },
            _ => None,
        }
    }

    /// The playback state this output belongs to.
    #[inline]
    pub fn scope(&self) -> OutputScope {
        OutputScope {
            source: self.source,
            pool: self.pool().clone(),
            session: self.session,
            epoch: self.epoch,
            generation: self.generation,
        }
    }
    /// The event.
    #[inline]
    pub fn event(&self) -> &Event {
        &self.event
    }
    /// [`Event::packet`] of this output's event.
    #[inline]
    pub fn packet(&self) -> Option<crate::Packet<'_>> {
        self.event.packet()
    }
    /// How to deliver the event.
    #[inline]
    pub fn delivery(&self) -> Delivery {
        self.delivery
    }
    /// The delivery epoch; each seek and selection change starts a new one.
    #[inline]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    /// The input generation the output was read in.
    #[inline]
    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// Takes the event.
    #[inline]
    pub fn into_event(self) -> Event {
        self.event
    }
}
/// A retained Matroska output, which a caller can deliver later in order.
#[derive(Debug)]
pub struct MatroskaReplayOutput {
    // Packet configurations already retain the pool. Other events carry the
    // same explicit budget handle as their original output.
    scope: OutputScope<Option<Budget>>,
    /// The Matroska reader's event, as the player read it.
    pub event: triergon_matroska::Event,
    /// How the output was to be delivered.
    pub delivery: Delivery,
    bytes: usize,
}

impl MatroskaReplayOutput {
    /// The output again, for delivery.
    pub fn into_output(self) -> Output {
        Output {
            source: self.scope.source,
            pool: self.scope.pool,
            session: self.scope.session,
            epoch: self.scope.epoch,
            generation: self.scope.generation,
            event: Event::Matroska(self.event),
            delivery: self.delivery,
            bytes: self.bytes,
        }
    }
}

/// The state of a player.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Reading and delivering.
    Running,
    /// Paused by the caller.
    Paused,
    /// The source ended.
    Ended,
    /// Stopped by the caller.
    Stopped,
    /// Cancelled through the cancel flag.
    Cancelled,
    /// Ended by a failure.
    Failed,
}
/// Bounds of a player.
#[derive(Clone, Copy, Debug)]
pub struct PlayerPolicy {
    /// The output queue's slots, 1 to [`Self::MAXIMUM_SLOTS`] (16 by default).
    pub slots: usize,
    /// The most payload bytes queued (32 MiB by default); nonzero.
    pub queued_payload_bytes: usize,
    /// Input consumed before the seek reference track reaches the requested time.
    pub seek_input_bytes: u64,
    /// The most events the player reads (10,000,000 by default); nonzero.
    pub maximum_events: u64,
}
impl PlayerPolicy {
    /// The most output queue slots.
    pub const MAXIMUM_SLOTS: usize = 64;
}
impl Default for PlayerPolicy {
    fn default() -> Self {
        Self {
            slots: 16,
            queued_payload_bytes: 32 * 1024 * 1024,
            seek_input_bytes: 128 * 1024 * 1024,
            maximum_events: 10_000_000,
        }
    }
}
/// One step of a player.
#[derive(Debug)]
pub enum Progress {
    /// The work budget ran out: advance again.
    Yield,
    /// An output was queued: pop it.
    Queued,
    /// The source is pending on this request: provide a reply or advance again.
    NeedInput(InputRequest),
    /// The player is paused.
    Paused,
    /// The source ended.
    Ended,
    /// The player stopped.
    Stopped,
    /// The pool is full of output the caller still holds: release some, then
    /// advance again.
    Backpressure {
        /// Bytes the step needed.
        requested: usize,
        /// Bytes the pool had free.
        available: usize,
    },
    /// A TS entity ended: continue with the next entity or finish the logical source.
    AwaitEntity,
    /// The output slot is occupied or the queue has no free slots.
    OutputFull,
}
#[derive(Clone, Copy, Debug)]
struct ActiveSeek {
    intent: SeekIntent,
    matroska_ceiling_ns: Option<i64>,
    reached_target: bool,
}

fn mp4_tick_before(ticks: i64, base: TimeBase, target: Time) -> Result<bool> {
    // `ticks · n / d < N / D` as `ticks · n · D < N · d`. When `ticks · n`, `N`
    // and `D` fit 64 bits, both sides are products of two 64-bit magnitudes:
    // widening multiplications, where the general path multiplies 128-bit values
    // with overflow checks, a long library call on 32-bit targets.
    if let (Ok(scaled), Ok(target_numerator), Ok(target_denominator)) = (
        u64::try_from(widening_product(ticks.unsigned_abs(), base.numerator())),
        i64::try_from(target.numerator()),
        u64::try_from(target.denominator()),
    ) {
        let left = widening_product(scaled, target_denominator);
        let right = widening_product(target_numerator.unsigned_abs(), base.denominator());
        return Ok(match (ticks < 0, target_numerator < 0) {
            (false, false) => left < right,
            (true, true) => left > right,
            // A negative tick count lies below every target that is not negative.
            (true, false) => true,
            (false, true) => false,
        });
    }
    // A signed 64-bit tick count times an unsigned 64-bit scale fits i128.
    // Compare the fractions before reducing them to Time.
    let numerator = i128::from(ticks) * i128::from(base.numerator());
    if let Ok(denominator) = i128::try_from(target.denominator())
        && let Some(left) = numerator.checked_mul(denominator)
        && let Some(right) = target
            .numerator()
            .checked_mul(i128::from(base.denominator()))
    {
        return Ok(left < right);
    }
    Ok(Time::from_ticks(i128::from(ticks), base)? < target)
}

/// `a · b` from four 32-bit limb products, which 32-bit targets multiply in
/// instructions.
fn widening_product(a: u64, b: u64) -> u128 {
    let (a_low, a_high) = (a & 0xffff_ffff, a >> 32);
    let (b_low, b_high) = (b & 0xffff_ffff, b >> 32);
    let middle = u128::from(a_high * b_low) + u128::from(a_low * b_high);
    (u128::from(a_high * b_high) << 64) + (middle << 32) + u128::from(a_low * b_low)
}

// The event stays at offset zero in the 768-byte pending slot on AArch64.
#[derive(Debug)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
struct PendingEvent {
    event: Event,
    source: triergon_core::SourceId,
}

struct Admitted {
    bytes: usize,
    delivery: Option<Delivery>,
}

#[cfg(target_arch = "aarch64")]
const _: () = assert!(size_of::<PendingEvent>() <= 768);

/// Drives an engine over its source and admits events into a bounded FIFO.
#[derive(Debug)]
pub struct Player<S: Source> {
    engine: Option<Engine>,
    source: Option<SourceOwner<S>>,
    pool: Budget,
    session: u64,
    generation: u64,
    epoch: u64,
    state: State,
    policy: PlayerPolicy,
    selection: Selection,
    clock: ClockChoice,
    queue: BudgetVec<Option<Output>>,
    head: usize,
    count: usize,
    bytes: usize,
    pending: Option<PendingEvent>,
    request: Option<InputRequest>,
    seek: Option<ActiveSeek>,
    seek_read: u64,
    events: u64,
    cancel: AtomicBool,
}
impl<S: Source> Player<S> {
    /// Allocates the FIFO and binds the engine, source and track selection.
    /// Fails with `Invalid` for invalid bounds, track selection or engine state.
    pub fn new(
        engine: Engine,
        source: SourceOwner<S>,
        selection: Selection,
        policy: PlayerPolicy,
    ) -> Result<Self> {
        Self::with_queue(engine, source, selection, policy, true)
    }

    /// Defers FIFO allocation until the first queued advance, before any queued read.
    /// Pool pressure is retryable. Direct reads use [`Self::read_output`].
    pub fn new_direct(
        engine: Engine,
        source: SourceOwner<S>,
        selection: Selection,
        policy: PlayerPolicy,
    ) -> Result<Self> {
        Self::with_queue(engine, source, selection, policy, false)
    }

    fn with_queue(
        engine: Engine,
        source: SourceOwner<S>,
        selection: Selection,
        policy: PlayerPolicy,
        eager: bool,
    ) -> Result<Self> {
        if policy.slots == 0
            || policy.slots > PlayerPolicy::MAXIMUM_SLOTS
            || policy.queued_payload_bytes == 0
            || policy.maximum_events == 0
        {
            return Err(Error::Invalid("player policy"));
        }
        engine.validate_binding()?;
        let pool = engine.pool().clone();
        let session = engine.generation();
        let mut queue = BudgetVec::new(&pool);
        if eager {
            Self::allocate_slots(&mut queue, policy.slots)?;
        }
        // MP4 catalogues are already known. Streaming catalogues are validated when
        // emitted, while All always preserves every selected-program source packet.
        if matches!(engine, Engine::Mp4(_)) {
            selection.validate(&engine)?;
        }
        Ok(Self {
            engine: Some(engine),
            source: Some(source),
            pool,
            session,
            generation: session,
            epoch: 0,
            state: State::Running,
            policy,
            selection,
            clock: ClockChoice::Source,
            queue,
            head: 0,
            count: 0,
            bytes: 0,
            pending: None,
            request: None,
            seek: None,
            seek_read: 0,
            events: 0,
            cancel: AtomicBool::new(false),
        })
    }
    fn allocate_slots(queue: &mut BudgetVec<Option<Output>>, slots: usize) -> Result<()> {
        queue.try_reserve_exact(slots)?;
        for _ in 0..slots {
            queue.try_push(None).map_err(|failure| failure.error)?;
        }
        Ok(())
    }

    /// Chooses the packet clock. Fails with `Invalid` after the first event.
    pub fn set_clock_view(&mut self, clock: ClockChoice) -> Result<()> {
        if self.count != 0 || self.pending.is_some() || self.events != 0 {
            return Err(Error::Invalid("clock view must be frozen before delivery"));
        }
        self.clock = clock;
        Ok(())
    }
    /// The budget the player's storage is charged to.
    pub fn budget(&self) -> &Budget {
        &self.pool
    }
    /// The caller's source, while the player still owns it.
    pub fn source_mut(&mut self) -> Option<&mut S> {
        self.source.as_mut().and_then(SourceOwner::source_mut)
    }
    /// The seek in progress, if any.
    pub fn seek_intent(&self) -> Option<SeekIntent> {
        self.seek.map(|seek| seek.intent)
    }
    /// The player's state.
    pub fn state(&self) -> State {
        self.state
    }
    /// The number of queued outputs.
    pub fn queued(&self) -> usize {
        self.count
    }
    /// The engine; `None` after the player stopped.
    pub fn engine(&self) -> Option<&Engine> {
        self.engine.as_ref()
    }
    /// Hands a consumed PES's lists back to the observer of `pid`, so that it
    /// allocates nothing for its next PES. Does nothing for other engines.
    #[inline]
    pub fn reuse_pes_lists(&mut self, pid: u16, lists: triergon_mpegts::compat::pes::SpentLists) {
        if let Some(engine) = self.engine.as_mut() {
            engine.reuse_pes_lists(pid, lists);
        }
    }
    /// The input request the player waits on, if any.
    pub fn pending_request(&self) -> Option<&InputRequest> {
        self.request.as_ref()
    }
    /// Whether `output` matches the active scope while running or paused.
    pub fn current(&self, output: &Output) -> bool {
        !matches!(
            self.state,
            State::Stopped | State::Cancelled | State::Failed
        ) && self.pool.same_pool(output.pool())
            && self.session == output.session
            && self.generation == output.generation
            && self.epoch == output.epoch
    }
    /// Whether `output` is current and the player is not paused.
    pub fn may_deliver(&self, output: &Output) -> bool {
        self.current(output) && self.state != State::Paused
    }
    /// Pauses or resumes delivery. Fails with `Closed` unless running or paused.
    pub fn pause(&mut self, paused: bool) -> Result<()> {
        if !matches!(self.state, State::Running | State::Paused) {
            return Err(Error::Closed);
        }
        self.state = if paused {
            State::Paused
        } else {
            State::Running
        };
        Ok(())
    }
    /// The next queued output; `None` when the queue is empty or the player is paused.
    pub fn pop(&mut self) -> Option<Output> {
        if self.count == 0 || self.state == State::Paused {
            return None;
        }
        let out = self.queue.as_mut_slice()[self.head].take()?;
        self.head = self.queue_index(1);
        self.count -= 1;
        self.bytes -= out.bytes;
        Some(out)
    }
    fn queue_index(&self, offset: usize) -> usize {
        let at = self.head + offset;
        if at < self.policy.slots {
            at
        } else {
            at - self.policy.slots
        }
    }
    fn drain(&mut self) {
        for s in self.queue.as_mut_slice() {
            *s = None;
        }
        self.head = 0;
        self.count = 0;
        self.bytes = 0;
        self.pending = None;
        self.request = None;
    }
    fn shutdown(&mut self, state: State) {
        if matches!(
            self.state,
            State::Stopped | State::Cancelled | State::Failed
        ) {
            return;
        }
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(s) = self.source.as_mut() {
            s.abort();
        }
        self.drain();
        self.engine = None;
        if let Some(mut s) = self.source.take() {
            s.close();
        }
        self.state = state;
    }
    /// Aborts and closes the source, clears the queue and stops the player.
    pub fn stop(&mut self) {
        self.shutdown(State::Stopped);
    }
    /// As [`Self::stop`], with the state `Cancelled`.
    pub fn cancel(&mut self) {
        self.shutdown(State::Cancelled);
    }
    /// Seeks to `target` on the video track `track` and switches to `selection`;
    /// `false` when `work` had no work left. Outputs from before the seek are no longer
    /// current. Fails with `Invalid` when `track` is not an enabled video track.
    pub fn seek_and_select(
        &mut self,
        track: TrackKey,
        target: Time,
        selection: Selection,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        self.apply_seek(track, target, selection, None, work, cancel)
    }

    fn apply_seek(
        &mut self,
        track: TrackKey,
        target: Time,
        selection: Selection,
        mp4_landing: Option<crate::engine::Mp4RangeLanding<'_>>,
        w: &mut WorkBudget,
        c: &AtomicBool,
    ) -> Result<bool> {
        if c.load(Ordering::Relaxed) {
            self.cancel();
            return Err(Error::Cancelled);
        }
        if !matches!(self.state, State::Running | State::Paused | State::Ended) {
            return Err(Error::Closed);
        }
        if w.remaining() == 0 {
            return Ok(false);
        }
        let engine = self.engine.as_mut().ok_or(Error::Closed)?;
        selection.validate(engine)?;
        let enabled_video = match (&*engine, track) {
            (Engine::Mp4(mp4), TrackKey::Mp4(id)) => mp4
                .plan
                .track(id)
                .is_ok_and(|t| t.snapshot.handler == *b"vide" && t.snapshot.enabled),
            (Engine::Mp4(_), _) => false,
            _ => engine
                .facts()?
                .as_slice()
                .iter()
                .any(|f| f.key == track && f.kind == TrackKind::Video && f.enabled),
        };
        if !enabled_video {
            return Err(Error::Invalid("seek target must be source video"));
        }
        let epoch = self.epoch.checked_add(1).ok_or(Error::Overflow)?;
        let intent = SeekIntent {
            track,
            target,
            clock: self.clock,
            replay_from_start: mp4_landing.is_none() && !matches!(engine, Engine::Matroska(_)),
        };
        if !w.try_charge(1) {
            return Ok(false);
        }
        let before = engine.generation();
        let result = engine.begin_seek(&intent, mp4_landing);
        let after = engine.generation();
        if let Err(e) = result {
            if before != after {
                self.shutdown(State::Failed);
            }
            return Err(e);
        }
        let source = engine.source();
        self.source.as_mut().ok_or(Error::Closed)?.invalidate();
        self.drain();
        self.epoch = epoch;
        self.generation = after;
        self.selection = selection;
        self.stage_seek(source, intent);
        if self.state == State::Ended {
            self.state = State::Running;
        }
        Ok(true)
    }
    pub(crate) fn stage_seek(&mut self, source: triergon_core::SourceId, intent: SeekIntent) {
        // Integral packet PTS is below the exact target precisely when it
        // is below its ceiling in nanoseconds. Keep the original time for
        // delivery and the rational comparison for laced or extreme clocks.
        let matroska_ceiling_ns = if matches!(intent.track, TrackKey::Matroska(_))
            && intent.clock == ClockChoice::Source
        {
            intent
                .target
                .to_nanoseconds(triergon_core::Rounding::Ceil)
                .ok()
        } else {
            None
        };
        self.seek = Some(ActiveSeek {
            intent,
            matroska_ceiling_ns,
            reached_target: false,
        });
        self.seek_read = 0;
        self.pending = Some(PendingEvent {
            event: Event::Seek(intent),
            source,
        });
    }

    /// Continues a TS entity sequence with `next`, the source of the next entity, as
    /// `id` with `caps`; `discontinuity` marks a clock discontinuity between them.
    /// Returns `false` when `work` had no work left.
    pub fn continue_entity(
        &mut self,
        id: triergon_core::SourceId,
        caps: triergon_core::SourceCapabilities,
        next: &mut Option<S>,
        discontinuity: bool,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        if cancel.load(Ordering::Relaxed) {
            self.cancel();
            return Err(Error::Cancelled);
        }
        if !matches!(self.state, State::Running | State::Paused) {
            return Err(Error::Closed);
        }
        if work.remaining() == 0 {
            return Ok(false);
        }
        if next.is_none() {
            return Err(Error::Invalid("next source owner missing"));
        }
        if !work.try_charge(1) {
            return Ok(false);
        }
        self.engine
            .as_mut()
            .ok_or(Error::Closed)?
            .continue_entity(id, caps, discontinuity)?;
        if let Some(mut old) = self.source.take() {
            old.close();
        }
        self.source = Some(SourceOwner::new(
            next.take()
                .ok_or(Error::Invalid("next source owner missing"))?,
        ));
        self.request = None;
        Ok(true)
    }
    /// Prepare an explicit fresh MP4 catalogue without polling either source.
    /// Refusals (including cancellation of this attempt) preserve the old source,
    /// every cursor/output and the candidate. The distinct SourceId is supplied
    /// by the caller's stable-entity contract, never inferred from metadata.
    pub fn prepare_mp4_catalogue<'a>(
        &'a mut self,
        next: &'a mut Option<crate::mp4::catalogue::Mp4Catalogue<S>>,
        selection: Selection,
        work: &mut WorkBudget,
        cancel: &'a AtomicBool,
    ) -> Result<Option<crate::mp4::catalogue::CatalogueCommit<'a, S>>> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if !matches!(self.state, State::Running | State::Paused | State::Ended) {
            return Err(Error::Closed);
        }
        if work.remaining() == 0 {
            return Ok(None);
        }
        let old = self.engine.as_ref().ok_or(Error::Closed)?;
        if !matches!(old, Engine::Mp4(_)) || self.source.is_none() {
            return Err(Error::Invalid("catalogue replacement needs active MP4"));
        }
        let candidate = next.as_ref().ok_or(Error::Invalid("replacement missing"))?;
        candidate.engine.validate_binding()?;
        if !candidate.engine.pool().same_pool(&self.pool) {
            return Err(Error::ForeignPool);
        }
        if candidate.engine.source() == old.source() {
            return Err(Error::SourceMismatch);
        }
        let epoch = self.epoch.checked_add(1).ok_or(Error::Overflow)?;
        if !work.try_charge(1) {
            return Ok(None);
        }
        selection.validate(&candidate.engine)?;
        let queue = self.prepare_retired_queue()?;
        Ok(Some(crate::mp4::catalogue::CatalogueCommit {
            player: self,
            next,
            selection,
            epoch,
            queue,
            cancel,
            seek: None,
        }))
    }

    fn prepare_retired_queue(&self) -> Result<BudgetVec<Option<Output>>> {
        // Reserve only actual queued envelopes before moving any owners.
        let mut queue = BudgetVec::new(&self.pool);
        queue.try_reserve_exact(self.count)?;
        for _ in 0..self.count {
            queue.try_push(None).map_err(|e| e.error)?;
        }
        Ok(queue)
    }
    fn progressive_seek_candidate<'a>(
        &self,
        next: &'a crate::mp4::catalogue::Mp4Catalogue<S>,
    ) -> Result<&'a Engine> {
        let (Some(Engine::Mp4(old)), engine @ Engine::Mp4(candidate)) =
            (self.engine.as_ref(), &next.engine)
        else {
            return Err(Error::Invalid(
                "progressive range seek requires MP4 catalogues",
            ));
        };
        if !old.is_progressive()
            || candidate.plan.read_scope != crate::mp4::open::MetadataReadScope::CompleteEntity
            || !candidate.supports_range_replay()
        {
            return Err(Error::Unsupported(
                "progressive seek requires a complete range index",
            ));
        }
        if !self.pool.same_pool(engine.pool()) {
            return Err(Error::ForeignPool);
        }
        if old.plan.source != candidate.plan.source
            || matches!((old.plan.source_length, candidate.plan.source_length),
                        (Some(old), Some(new)) if old != new)
        {
            return Err(Error::SourceMismatch);
        }
        engine.validate_binding()?;
        Ok(engine)
    }

    /// Apply a range seek planned for this player's current generation.
    fn apply_range_seek(
        &mut self,
        seek: crate::mp4::catalogue::RangeSeek<'_>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        if seek.active_generation.is_some() {
            return Err(Error::Invalid(
                "progressive seek needs its candidate catalogue",
            ));
        }
        if !self.pool.same_pool(seek.pool) {
            return Err(Error::ForeignPool);
        }
        if self.generation != seek.candidate_generation {
            return Err(Error::StaleGeneration {
                expected: self.generation,
                received: seek.candidate_generation,
            });
        }
        if matches!(seek.landing, crate::engine::Mp4RangeLanding::Demux(_))
            && self.clock != ClockChoice::Demux
        {
            return Err(Error::Invalid("demux seek clock changed"));
        }
        self.apply_seek(
            seek.intent.track,
            seek.intent.target,
            seek.selection,
            Some(seek.landing),
            work,
            cancel,
        )
    }

    pub(crate) fn prepare_progressive_commit<'a>(
        &'a mut self,
        next: &'a mut Option<crate::mp4::catalogue::Mp4Catalogue<S>>,
        seek: crate::mp4::catalogue::RangeSeek<'a>,
        work: &mut WorkBudget,
        cancel: &'a AtomicBool,
    ) -> Result<Option<crate::mp4::catalogue::CatalogueCommit<'a, S>>> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if !matches!(self.state, State::Running | State::Paused | State::Ended) {
            return Err(Error::Closed);
        }
        if work.remaining() == 0 {
            return Ok(None);
        }
        if !self.pool.same_pool(seek.pool) {
            return Err(Error::ForeignPool);
        }
        let generation = seek.active_generation.ok_or(Error::Invalid(
            "seek command does not promote a progressive catalogue",
        ))?;
        if self.generation != generation {
            return Err(Error::StaleGeneration {
                expected: self.generation,
                received: generation,
            });
        }
        if self.clock != seek.intent.clock {
            return Err(Error::Invalid("progressive seek clock changed"));
        }
        let candidate = next.as_ref().ok_or(Error::Invalid("replacement missing"))?;
        let engine = self.progressive_seek_candidate(candidate)?;
        if engine.generation() != seek.candidate_generation {
            return Err(Error::StaleGeneration {
                expected: engine.generation(),
                received: seek.candidate_generation,
            });
        }
        let epoch = self.epoch.checked_add(1).ok_or(Error::Overflow)?;
        if !work.try_charge(1) {
            return Ok(None);
        }
        let queue = self.prepare_retired_queue()?;
        Ok(Some(crate::mp4::catalogue::CatalogueCommit {
            player: self,
            next,
            selection: seek.selection,
            epoch,
            queue,
            cancel,
            seek: Some((seek.intent, seek.landing)),
        }))
    }

    /// Replaces the MP4 catalogue with `next`, preparing and committing in one call;
    /// `None` when `work` had no work left.
    pub fn replace_mp4_catalogue(
        &mut self,
        next: &mut Option<crate::mp4::catalogue::Mp4Catalogue<S>>,
        selection: Selection,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<crate::mp4::catalogue::RetiredCatalogue>> {
        self.prepare_mp4_catalogue(next, selection, work, cancel)?
            .map(crate::mp4::catalogue::CatalogueCommit::commit)
            .transpose()
    }
    pub(crate) fn commit_mp4_catalogue(
        &mut self,
        next: crate::mp4::catalogue::Mp4Catalogue<S>,
        selection: Selection,
        epoch: u64,
        mut queue: BudgetVec<Option<Output>>,
    ) -> crate::mp4::catalogue::RetiredCatalogue {
        for (i, slot) in queue.as_mut_slice().iter_mut().enumerate() {
            *slot = self.queue.as_mut_slice()[(self.head + i) % self.policy.slots].take();
        }
        let pending = self.pending.take();
        let pending_source = pending.as_ref().map(|pending| pending.source);
        let retired = crate::mp4::catalogue::RetiredCatalogue {
            engine: self.engine.replace(next.engine),
            queue,
            head: 0,
            pending: pending.map(|pending| pending.event),
            pending_source,
            request: self.request.take(),
            seek: self.seek.take().map(|seek| seek.intent),
        };
        if let Some(mut old) = self.source.replace(next.source) {
            old.close();
        }
        self.head = 0;
        self.count = 0;
        self.bytes = 0;
        self.seek_read = 0;
        self.selection = selection;
        self.epoch = epoch;
        self.generation = self
            .engine
            .as_ref()
            .map_or(self.generation, Engine::generation);
        // Clock view and the cumulative event cap remain the caller's original
        // choices. Ordinal/revision restart belongs to the new source, not a repair
        // of the old source clocks/configuration/cursor.
        if self.state == State::Ended {
            self.state = State::Running;
        }
        retired
    }
    /// Ends a TS sequence after its last entity. Returns `false` when out of work.
    pub fn finish_logical_source(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        if cancel.load(Ordering::Relaxed) {
            self.cancel();
            return Err(Error::Cancelled);
        }
        if work.remaining() == 0 {
            return Ok(false);
        }
        if !work.try_charge(1) {
            return Ok(false);
        }
        self.engine
            .as_mut()
            .ok_or(Error::Closed)?
            .finish_logical_source()?;
        Ok(true)
    }
    /// Supplies a reply to the pending request, and returns whether the engine accepted
    /// it. Fails with `Invalid` without a pending request, and with `Limit` for more
    /// data than requested or more seek input than the policy allows.
    pub fn provide(&mut self, reply: &SourceReply) -> Result<bool> {
        let r = self
            .request
            .as_ref()
            .ok_or(Error::Invalid("unsolicited completion"))?;
        if let SourceReply::Data(window) = reply
            && window.bytes().len() > r.maximum
        {
            return Err(Error::Limit {
                requested: window.bytes().len(),
                maximum: r.maximum,
            });
        }
        let accepted = self.engine.as_mut().ok_or(Error::Closed)?.provide(reply)?;
        if accepted {
            if self.seek.is_some_and(|seek| !seek.reached_target)
                && let SourceReply::Data(window) = reply
            {
                self.seek_read = self
                    .seek_read
                    .checked_add(window.bytes().len() as u64)
                    .ok_or(Error::Overflow)?;
                if self.seek_read > self.policy.seek_input_bytes {
                    return Err(Error::Limit {
                        requested: usize::try_from(self.seek_read).map_err(|_| Error::Overflow)?,
                        maximum: usize::try_from(self.policy.seek_input_bytes)
                            .map_err(|_| Error::Overflow)?,
                    });
                }
            }
            self.request = None;
        }
        Ok(accepted)
    }
    /// Reads, classifies and queues within `work`.
    pub fn advance(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Progress> {
        self.drive::<false>(work, cancel, None, None)
    }

    /// Queues a ready event in this call if its work and FIFO charges fit.
    /// Otherwise the event is retained for retry.
    pub fn advance_ready(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Progress> {
        self.drive::<true>(work, cancel, None, None)
    }

    /// Fills an empty slot, transferring the oldest queued output first.
    /// Returns `Queued` once the slot is filled, `OutputFull` for an occupied
    /// slot, or `NeedInput` when the source is waiting. Direct reads use the
    /// FIFO's work, payload and event limits.
    pub fn read_output(
        &mut self,
        slot: &mut Option<Output>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Progress> {
        self.read_output_inner(slot, work, cancel, None)
    }

    fn read_output_inner(
        &mut self,
        slot: &mut Option<Output>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        mut cursor: Option<&mut PacketCursor<'_>>,
    ) -> Result<Progress> {
        if cancel.load(Ordering::Relaxed) {
            self.cancel();
            return Err(Error::Cancelled);
        }
        if work.remaining() == 0 {
            return Ok(Progress::Yield);
        }
        if slot.is_some() {
            return Ok(Progress::OutputFull);
        }
        if let Some(output) = self.pop() {
            *slot = Some(output);
            return Ok(Progress::Queued);
        }
        let mut events = self.events;
        let result = loop {
            let before = work.remaining();
            let result = match self.drive_counted::<true>(
                work,
                cancel,
                Some(slot),
                cursor.as_deref_mut(),
                &mut events,
            ) {
                Ok(progress) => progress,
                Err(error) => break Err(error),
            };
            if work.remaining() == 0 {
                break Ok(result);
            }
            match result {
                Progress::NeedInput(_) => continue,
                Progress::Yield if self.request.is_none() && work.remaining() < before => continue,
                Progress::Yield => {
                    break Ok(self
                        .request
                        .clone()
                        .map_or(Progress::Yield, Progress::NeedInput));
                }
                other => break Ok(other),
            }
        };
        self.events = events;
        result
    }

    // READY admits a new event in the same turn instead of staging it for the next turn.
    fn drive<const READY: bool>(
        &mut self,
        w: &mut WorkBudget,
        c: &AtomicBool,
        slot: Option<&mut Option<Output>>,
        cursor: Option<&mut PacketCursor<'_>>,
    ) -> Result<Progress> {
        let mut events = self.events;
        let result = self.drive_counted::<READY>(w, c, slot, cursor, &mut events);
        self.events = events;
        result
    }

    fn drive_counted<const READY: bool>(
        &mut self,
        w: &mut WorkBudget,
        c: &AtomicBool,
        slot: Option<&mut Option<Output>>,
        cursor: Option<&mut PacketCursor<'_>>,
        events: &mut u64,
    ) -> Result<Progress> {
        if c.load(Ordering::Relaxed) {
            self.cancel();
            return Err(Error::Cancelled);
        }
        let result = self.inner::<READY>(w, slot, cursor, events);
        if let Err(Error::Backpressure(triergon_core::Backpressure {
            requested,
            available,
        })) = result
        {
            return Ok(Progress::Backpressure {
                requested,
                available,
            });
        }
        if result.is_err() {
            self.shutdown(State::Failed);
        }
        result
    }
    fn inner<const READY: bool>(
        &mut self,
        w: &mut WorkBudget,
        slot: Option<&mut Option<Output>>,
        cursor: Option<&mut PacketCursor<'_>>,
        events: &mut u64,
    ) -> Result<Progress> {
        match self.state {
            State::Paused => return Ok(Progress::Paused),
            State::Ended => return Ok(Progress::Ended),
            State::Stopped | State::Cancelled => return Ok(Progress::Stopped),
            State::Failed => return Err(Error::Closed),
            State::Running => {}
        }
        if w.remaining() == 0 {
            return Ok(Progress::Yield);
        }
        if self.count == self.policy.slots {
            return Ok(Progress::OutputFull);
        }
        if slot.is_none() && self.queue.is_empty() {
            Self::allocate_slots(&mut self.queue, self.policy.slots)?;
        }
        if let Some(pending) = self.pending.as_ref() {
            let Some(Admitted { bytes, delivery }) = self.admit(&pending.event, w, *events)? else {
                return Ok(Progress::Yield);
            };
            let Some(delivery) = delivery else {
                self.pending = None;
                *events += 1;
                return Ok(Progress::Yield);
            };
            // Using take_if with disjoint admission fields raises gated Matroska counts by up to 1.018%.
            let PendingEvent { event, source } = self
                .pending
                .take()
                .ok_or(Error::Invalid("pending event missing"))?;
            return Ok(self.publish(source, event, bytes, delivery, slot, events));
        }
        if let Some(r) = self.request.clone() {
            let reply = self
                .source
                .as_mut()
                .ok_or(Error::Closed)?
                .poll(&r, w, &self.cancel)?;
            self.provide(&reply)?;
            return Ok(Progress::Yield);
        }
        let engine = self.engine.as_mut().ok_or(Error::Closed)?;
        // A step is as large as the largest event, an MP4 packet, and most steps are
        // yields: each engine writes its result in place and the match below moves
        // only an event out of it, where `?` or a temporary would move every step.
        let step = if let Engine::Matroska(matroska) = engine {
            match matroska.step(w, &self.cancel)? {
                Step::Ready(event) => {
                    let source = engine.source();
                    return self.accept_event::<READY>(
                        source,
                        Event::Matroska(event),
                        w,
                        slot,
                        events,
                    );
                }
                step => Ok(EngineStep::from_matroska(step)),
            }
        } else if let Some(cursor) = cursor {
            engine.poll_mp4_range(cursor, w, &self.cancel)
        } else {
            engine.poll(w, &self.cancel)
        };
        let skipped = engine.take_suppressed_events();
        if skipped != 0 {
            let next = events.checked_add(skipped).ok_or(Error::Overflow)?;
            Self::check_event_limit(next, self.policy.maximum_events)?;
            *events = next;
        }
        match step {
            Ok(EngineStep::Event(event)) => {
                let source = engine.source();
                self.accept_event::<READY>(source, event, w, slot, events)
            }
            Ok(EngineStep::NeedInput(r)) => {
                self.request = Some(r.clone());
                Ok(Progress::NeedInput(r))
            }
            Ok(EngineStep::Yield) => Ok(Progress::Yield),
            Ok(EngineStep::AwaitEntity) => Ok(Progress::AwaitEntity),
            Ok(EngineStep::End) => {
                self.state = State::Ended;
                Ok(Progress::Ended)
            }
            Ok(EngineStep::Backpressure {
                requested,
                available,
            }) => Ok(Progress::Backpressure {
                requested,
                available,
            }),
            Err(error) => Err(error),
        }
    }

    #[inline]
    fn accept_event<const READY: bool>(
        &mut self,
        source: triergon_core::SourceId,
        event: Event,
        work: &mut WorkBudget,
        slot: Option<&mut Option<Output>>,
        events: &mut u64,
    ) -> Result<Progress> {
        let progress = if READY {
            match self.admit(&event, work, *events) {
                Ok(Some(Admitted {
                    bytes,
                    delivery: Some(delivery),
                })) => {
                    return Ok(self.publish(source, event, bytes, delivery, slot, events));
                }
                Ok(None) => Ok(Progress::Yield),
                Ok(Some(Admitted { delivery: None, .. })) => {
                    *events += 1;
                    return Ok(Progress::Yield);
                }
                Err(error @ Error::Backpressure { .. }) => Err(error),
                Err(error) => return Err(error),
            }
        } else {
            Ok(Progress::Yield)
        };
        self.pending = Some(PendingEvent { event, source });
        progress
    }

    // Forcing this into the read loop raises gated progressive MP4 counts by up to 0.53%.
    fn admit(&self, e: &Event, w: &mut WorkBudget, events: u64) -> Result<Option<Admitted>> {
        let bytes = e.payload_bytes();
        if bytes > self.policy.queued_payload_bytes {
            return Err(Error::Limit {
                requested: bytes,
                maximum: self.policy.queued_payload_bytes,
            });
        }
        let available = self.policy.queued_payload_bytes - self.bytes;
        if bytes > available {
            return Err(Error::Backpressure(triergon_core::Backpressure {
                requested: bytes,
                available,
            }));
        }
        if !w.try_charge(1) {
            return Ok(None);
        }
        if matches!(
            e,
            Event::Matroska(triergon_matroska::Event::Configuration(_))
                | Event::Ts(crate::TsEvent {
                    source: TraceEvent::ProgramMap { active: true, .. },
                    ..
                })
        ) {
            self.selection
                .validate(self.engine.as_ref().ok_or(Error::Closed)?)?;
        }
        let facts_only = (self.clock == ClockChoice::Source && matches!(e, Event::DemuxPes { .. }))
            || (self.clock == ClockChoice::Demux
                && matches!(
                    e,
                    Event::Ts(crate::TsEvent {
                        source: TraceEvent::Pes(pes),
                        ..
                    }) if self.engine.as_ref().is_some_and(|engine| {
                        engine.assembles_pid(pes.pid)
                    })
                ));
        let delivery = if facts_only {
            Delivery::Source
        } else {
            match e.track() {
                None => Delivery::Source,
                Some(key) if !self.selection.includes(key) => Delivery::Unselected,
                Some(_) => match (self.clock, self.seek.as_ref(), e) {
                    (_, Some(seek), Event::Matroska(triergon_matroska::Event::Packet(packet)))
                        if !seek.reached_target
                            && let Some(Engine::Matroska(matroska)) = self.engine.as_ref()
                            && matroska.skips_packet(&packet.packet) =>
                    {
                        let events = events.checked_add(1).ok_or(Error::Overflow)?;
                        Self::check_event_limit(events, self.policy.maximum_events)?;
                        return Ok(Some(Admitted {
                            bytes,
                            delivery: None,
                        }));
                    }
                    // Matroska already checked and rounded the source PTS.
                    // Before a seek, delivery needs only its knownness.
                    (
                        ClockChoice::Source,
                        None,
                        Event::Matroska(triergon_matroska::Event::Packet(packet)),
                    ) => {
                        if packet.packet.pts_ns.is_some() {
                            Delivery::Present
                        } else {
                            Delivery::UnknownTime
                        }
                    }
                    (ClockChoice::Demux, None, Event::DemuxPes { clock, .. }) => {
                        if clock.pts90.is_some() {
                            Delivery::Present
                        } else {
                            Delivery::UnknownTime
                        }
                    }
                    (
                        ClockChoice::Source,
                        Some(ActiveSeek {
                            intent,
                            matroska_ceiling_ns: Some(ceiling),
                            ..
                        }),
                        Event::Matroska(triergon_matroska::Event::Packet(packet)),
                    ) if packet.packet.timing.frames == 1 => match packet.packet.pts_ns {
                        None => Delivery::UnknownTime,
                        Some(pts) if pts < *ceiling => Delivery::DecodeOnly {
                            until: intent.target,
                        },
                        Some(_) => Delivery::Present,
                    },
                    (
                        ClockChoice::Demux,
                        seek,
                        Event::Mp4(crate::mp4::Mp4Event::Packet(packet)),
                    ) => {
                        match packet
                            .occurrence
                            .as_ref()
                            .and_then(|n| n.demux.pts.map(|pts| (pts, n.media_clock.demux_base)))
                        {
                            None => Delivery::UnknownTime,
                            Some((pts, base)) => match seek {
                                Some(s) if mp4_tick_before(pts, base, s.intent.target)? => {
                                    Delivery::DecodeOnly {
                                        until: s.intent.target,
                                    }
                                }
                                _ => Delivery::Present,
                            },
                        }
                    }
                    (clock, seek, _) => {
                        let pts = match clock {
                            ClockChoice::Source => e.source_pts()?,
                            ClockChoice::Demux => e.demux_pts()?,
                        };
                        match (pts, seek) {
                            (None, _) => Delivery::UnknownTime,
                            (Some(pts), Some(s)) if pts < s.intent.target => Delivery::DecodeOnly {
                                until: s.intent.target,
                            },
                            _ => Delivery::Present,
                        }
                    }
                },
            }
        };
        let events = events.checked_add(1).ok_or(Error::Overflow)?;
        Self::check_event_limit(events, self.policy.maximum_events)?;
        Ok(Some(Admitted {
            bytes,
            delivery: Some(delivery),
        }))
    }

    fn check_event_limit(events: u64, maximum: u64) -> Result<()> {
        if events > maximum {
            return Err(Error::Limit {
                requested: usize::try_from(maximum + 1).map_err(|_| Error::Overflow)?,
                maximum: usize::try_from(maximum).map_err(|_| Error::Overflow)?,
            });
        }
        Ok(())
    }

    // Keep construction at the destination, including for the caller's slot.
    #[inline(always)]
    fn publish(
        &mut self,
        source: triergon_core::SourceId,
        event: Event,
        bytes: usize,
        delivery: Delivery,
        slot: Option<&mut Option<Output>>,
        events: &mut u64,
    ) -> Progress {
        if let Some(seek) = self.seek.as_mut().filter(|seek| !seek.reached_target) {
            use triergon_matroska::Event as MkvEvent;
            if let Event::Matroska(output @ (MkvEvent::Seek(_) | MkvEvent::Packet(_))) = &event
                && let Some(Engine::Matroska(matroska)) = self.engine.as_mut()
            {
                matroska.observe_output(output);
            }
            if bytes != 0
                && matches!(delivery, Delivery::Present | Delivery::Unselected)
                && event.track() == Some(seek.intent.track)
                && !matches!(&event, Event::Mp4(crate::mp4::Mp4Event::ShortPacket(_)))
                && !matches!(&event, Event::DemuxPes { packet, .. } if packet.is_corrupt())
            {
                // Reordered packets still need the original presentation target.
                // Only the preroll input accounting ends here.
                seek.reached_target = delivery == Delivery::Present
                    || match seek.intent.clock {
                        ClockChoice::Source => event.source_pts(),
                        ClockChoice::Demux => event.demux_pts(),
                    }
                    .is_ok_and(|pts| pts.is_some_and(|pts| pts >= seek.intent.target));
            }
        }
        let destination = if let Some(slot) = slot {
            slot
        } else {
            let at = self.queue_index(self.count);
            self.count += 1;
            self.bytes += bytes;
            &mut self.queue.as_mut_slice()[at]
        };
        *destination = Some(Output {
            source,
            pool: Output::event_budget(&event)
                .is_none()
                .then(|| self.pool.clone()),
            session: self.session,
            epoch: self.epoch,
            generation: self.generation,
            event,
            delivery,
            bytes,
        });
        *events += 1;
        Progress::Queued
    }
}
impl<S: Source> Drop for Player<S> {
    fn drop(&mut self) {
        self.shutdown(State::Stopped);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mp4_seek_tick_comparison_keeps_exact_order() {
        let audio = TimeBase::new(1, 48_000).unwrap();
        let wide = TimeBase::new(u64::MAX, u64::MAX - 1).unwrap();
        for (ticks, base, target) in [
            (-1024, audio, Time::new(-1, 48).unwrap()),
            (1000, audio, Time::new(1, 48).unwrap()),
            (i64::MIN, wide, Time::new(i128::MIN + 1, u128::MAX).unwrap()),
            (i64::MAX, wide, Time::new(i128::MAX, u128::MAX).unwrap()),
        ] {
            let pts = Time::from_ticks(i128::from(ticks), base).unwrap();
            assert_eq!(mp4_tick_before(ticks, base, target).unwrap(), pts < target);
        }
        let bases = [
            (1, 48_000),
            (1, 90_000),
            (1001, 30_000),
            (1, 1),
            (u64::MAX, 3),
            (7, u64::MAX),
        ]
        .map(|(n, d)| TimeBase::new(n, d).unwrap());
        let targets = [
            (0, 1),
            (3072, 125),
            (-3072, 125),
            (60, 1),
            (1, 3),
            (-1, 90_000),
            (i128::from(i64::MAX), 1),
            (i128::from(i64::MIN), 1),
            (i128::from(i64::MAX) + 1, 7),
            (5, u128::from(u64::MAX) + 2),
        ]
        .map(|(n, d)| Time::new(n, d).unwrap());
        let ticks = [
            0,
            1,
            -1,
            2,
            -2,
            1023,
            -1023,
            48_000,
            -90_000,
            i64::MAX,
            i64::MIN,
            1 << 40,
        ];
        for base in bases {
            for target in targets {
                for ticks in ticks {
                    let pts = Time::from_ticks(i128::from(ticks), base).unwrap();
                    assert_eq!(
                        mp4_tick_before(ticks, base, target).unwrap(),
                        pts < target,
                        "{ticks} in {base:?} before {target:?}"
                    );
                }
            }
        }
        for (a, b) in [
            (0, 0),
            (u64::MAX, u64::MAX),
            (u64::MAX, 1),
            (1 << 32, 1 << 32),
            (0x1234_5678_9abc_def0, 0x0fed_cba9_8765_4321),
        ] {
            assert_eq!(widening_product(a, b), u128::from(a) * u128::from(b));
        }
    }
}
