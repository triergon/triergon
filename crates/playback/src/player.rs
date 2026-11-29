//! Bounded source, selection, seek and delivery for one player.
use crate::compat::DemuxEvent;
use crate::mp4::catalogue::{
    CatalogueChange, CatalogueCommit, Mp4Catalogue, RangeSeek, RetiredCatalogue,
};
use crate::{Engine, EngineStep, Event, Result};
use std::sync::atomic::{AtomicBool, Ordering};
pub use triergon_core::container::Delivery;
use triergon_core::container::{MediaKind, PacketScope};
use triergon_core::source::{Source, SourceOwner, SourceReply};
use triergon_core::{Budget, BudgetVec, Error, InputRequest, Step, Time, WorkBudget};
use triergon_isobmff::compat::mov::packets::PacketCursor;
use triergon_mpegts::stream::TraceEvent;

mod mp4_demux_seek;
pub mod queue;
use queue::OutputBuffer;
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
        engine.check_track_count()?;
        for (key, kind) in [
            (video, MediaKind::Video),
            (audio, MediaKind::Audio),
            (subtitle, MediaKind::Subtitle),
        ] {
            if let Some(key) = key
                && !engine.permits_track(key, kind)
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
/// Matches outputs by source, pool, session, epoch and generation.
#[derive(Clone, Debug)]
pub struct OutputScope {
    source: triergon_core::SourceId,
    pool: Budget,
    session: u64,
    epoch: u64,
    generation: u64,
}

impl OutputScope {
    /// Whether `output` belongs to this scope.
    #[inline]
    pub fn matches(&self, output: &Output) -> bool {
        let scope = &output.scope;
        self.source == scope.source
            && self.session == scope.session
            && self.epoch == scope.epoch
            && self.generation == scope.generation
            && self.pool.same_pool(&scope.pool)
    }
}

/// An event with its delivery decision and playback scope.
#[derive(Debug)]
pub struct Output {
    scope: OutputScope,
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
            scope: self.scope,
            event,
            delivery: self.delivery,
            bytes: self.bytes,
        })
    }

    /// The source the output came from.
    #[inline]
    pub fn source_id(&self) -> triergon_core::SourceId {
        self.scope.source
    }
    /// Whether the output's storage is charged to `pool`.
    #[inline]
    pub fn belongs_to(&self, pool: &Budget) -> bool {
        self.pool().same_pool(pool)
    }
    /// The budget the output's storage is charged to.
    pub fn pool(&self) -> &Budget {
        &self.scope.pool
    }

    /// Source, allocation pool and delivery epoch for a packet receiver.
    #[inline]
    pub fn packet_scope(&self) -> PacketScope<'_> {
        PacketScope {
            source: self.scope.source,
            pool: &self.scope.pool,
            generation: self.scope.generation,
            epoch: self.scope.epoch,
        }
    }

    /// The playback state this output belongs to.
    #[inline]
    pub fn scope(&self) -> OutputScope {
        self.scope.clone()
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
        self.scope.epoch
    }
    /// The input generation the output was read in.
    #[inline]
    pub fn generation(&self) -> u64 {
        self.scope.generation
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
    scope: OutputScope,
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
            scope: self.scope,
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
    /// The current output needs more free pool or queue bytes. Release stored
    /// outputs or pop queued outputs, then advance again.
    Backpressure {
        /// Bytes the step needed.
        requested: usize,
        /// Free bytes under the bound that stopped this step.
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

#[cold]
#[inline(never)]
fn event_count_limit() -> Error {
    Error::Policy("playback source event count")
}

// The event stays at offset zero in the 768-byte pending slot on AArch64.
#[derive(Debug)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
pub(crate) struct PendingEvent {
    pub(crate) event: Event,
    pub(crate) source: triergon_core::SourceId,
}

struct Admitted {
    bytes: usize,
    delivery: Option<Delivery>,
}

#[cfg(target_arch = "aarch64")]
const _: () = assert!(size_of::<PendingEvent>() <= 768);
#[cfg(all(target_arch = "arm", target_os = "linux"))]
const _: () = assert!(size_of::<PendingEvent>() <= 648);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Running {
    Reading,
    Paused,
    Ended,
}

#[derive(Clone, Copy, Debug)]
enum Terminal {
    Stopped,
    Cancelled,
    Failed,
}

#[derive(Debug)]
struct Active<S: Source> {
    engine: Engine,
    source: SourceOwner<S>,
    mode: Running,
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "active playback is stepped in place"
)]
enum Lifecycle<S: Source> {
    Active(Active<S>),
    Terminal(Terminal),
}

impl<S: Source> Lifecycle<S> {
    fn active(&self) -> Option<&Active<S>> {
        match self {
            Self::Active(active) => Some(active),
            Self::Terminal(_) => None,
        }
    }

    fn active_mut(&mut self) -> Result<&mut Active<S>> {
        match self {
            Self::Active(active) => Ok(active),
            Self::Terminal(_) => Err(Error::Closed),
        }
    }

    fn state(&self) -> State {
        match self {
            Self::Active(active) => match active.mode {
                Running::Reading => State::Running,
                Running::Paused => State::Paused,
                Running::Ended => State::Ended,
            },
            Self::Terminal(Terminal::Stopped) => State::Stopped,
            Self::Terminal(Terminal::Cancelled) => State::Cancelled,
            Self::Terminal(Terminal::Failed) => State::Failed,
        }
    }
}

/// Drives an engine over its source, delivering into the caller's output slot.
pub type Player<S> = Playback<S, ()>;

/// Shared playback state for the direct reader and the queued reader.
#[doc(hidden)]
#[derive(Debug)]
pub struct Playback<S: Source, B: OutputBuffer = ()> {
    lifecycle: Lifecycle<S>,
    pool: Budget,
    session: u64,
    generation: u64,
    epoch: u64,
    policy: PlayerPolicy,
    selection: Selection,
    clock: ClockChoice,
    output: B,
    pending: Option<PendingEvent>,
    request: Option<InputRequest>,
    seek: Option<ActiveSeek>,
    seek_read: u64,
    events: u64,
    cancel: AtomicBool,
}
impl<S: Source> Playback<S, ()> {
    /// Binds the engine, source and track selection for direct output.
    /// Fails with `Invalid` for invalid bounds, track selection or engine state.
    pub fn new(
        engine: Engine,
        source: SourceOwner<S>,
        selection: Selection,
        policy: PlayerPolicy,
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
        // MP4 catalogues are already known. Streaming catalogues are validated when
        // emitted, while All always preserves every selected-program source packet.
        if matches!(engine, Engine::Mp4(_)) {
            selection.validate(&engine)?;
        }
        Ok(Self {
            lifecycle: Lifecycle::Active(Active {
                engine,
                source,
                mode: Running::Reading,
            }),
            pool,
            session,
            generation: session,
            epoch: 0,
            policy,
            selection,
            clock: ClockChoice::Source,
            output: (),
            pending: None,
            request: None,
            seek: None,
            seek_read: 0,
            events: 0,
            cancel: AtomicBool::new(false),
        })
    }
    /// Adds an empty FIFO. The next queued advance reserves its storage before
    /// reading. An input request or event already pending remains available.
    #[must_use]
    pub fn into_queued(mut self) -> queue::QueuedPlayer<S> {
        Playback {
            lifecycle: std::mem::replace(
                &mut self.lifecycle,
                Lifecycle::Terminal(Terminal::Stopped),
            ),
            pool: self.pool.clone(),
            session: self.session,
            generation: self.generation,
            epoch: self.epoch,
            policy: self.policy,
            selection: self.selection,
            clock: self.clock,
            output: queue::OutputQueue::new(&self.pool),
            pending: self.pending.take(),
            request: self.request.take(),
            seek: self.seek,
            seek_read: self.seek_read,
            events: self.events,
            cancel: AtomicBool::new(self.cancel.load(Ordering::Relaxed)),
        }
    }
}

impl<S: Source, B: OutputBuffer> Playback<S, B> {
    /// Chooses the packet clock. Fails with `Invalid` after the first event.
    pub fn set_clock_view(&mut self, clock: ClockChoice) -> Result<()> {
        if self.pending.is_some() || self.events != 0 {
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
        self.lifecycle.active_mut().ok()?.source.source_mut()
    }
    /// The seek in progress, if any.
    pub fn seek_intent(&self) -> Option<SeekIntent> {
        self.seek.map(|seek| seek.intent)
    }
    /// The player's state.
    pub fn state(&self) -> State {
        self.lifecycle.state()
    }
    /// The engine; `None` after the player stopped.
    pub fn engine(&self) -> Option<&Engine> {
        self.lifecycle.active().map(|active| &active.engine)
    }
    /// The input request the player waits on, if any.
    pub fn pending_request(&self) -> Option<&InputRequest> {
        self.request.as_ref()
    }
    /// Whether `output` matches the active scope while running or paused.
    pub fn current(&self, output: &Output) -> bool {
        matches!(self.lifecycle, Lifecycle::Active(_))
            && self.pool.same_pool(output.pool())
            && self.session == output.scope.session
            && self.generation == output.scope.generation
            && self.epoch == output.scope.epoch
    }
    /// Whether `output` is current and the player is not paused.
    pub fn may_deliver(&self, output: &Output) -> bool {
        self.current(output) && self.state() != State::Paused
    }
    /// Pauses or resumes delivery. Fails with `Closed` unless running or paused.
    pub fn pause(&mut self, paused: bool) -> Result<()> {
        let active = self.lifecycle.active_mut()?;
        if active.mode == Running::Ended {
            return Err(Error::Closed);
        }
        active.mode = if paused {
            Running::Paused
        } else {
            Running::Reading
        };
        Ok(())
    }
    fn drain(&mut self) {
        if let Some(queue) = self.output.queue_mut() {
            queue.clear();
        }
        self.pending = None;
        self.request = None;
    }
    fn shutdown(&mut self, terminal: Terminal) {
        let Ok(active) = self.lifecycle.active_mut() else {
            return;
        };
        self.cancel.store(true, Ordering::Relaxed);
        active.source.abort();
        self.drain();
        if let Lifecycle::Active(Active {
            engine, mut source, ..
        }) = std::mem::replace(&mut self.lifecycle, Lifecycle::Terminal(terminal))
        {
            drop(engine);
            source.close();
        }
    }
    /// Aborts and closes the source, clears the queue and stops the player.
    pub fn stop(&mut self) {
        self.shutdown(Terminal::Stopped);
    }
    /// As [`Self::stop`], with the state `Cancelled`.
    pub fn cancel(&mut self) {
        self.shutdown(Terminal::Cancelled);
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
            .map(|intent| intent.is_some())
    }

    pub(crate) fn apply_seek(
        &mut self,
        track: TrackKey,
        target: Time,
        selection: Selection,
        mp4_landing: Option<crate::engine::Mp4RangeLanding<'_>>,
        w: &mut WorkBudget,
        c: &AtomicBool,
    ) -> Result<Option<SeekIntent>> {
        if c.load(Ordering::Relaxed) {
            self.cancel();
            return Err(Error::Cancelled);
        }
        let active = self.lifecycle.active_mut()?;
        if w.remaining() == 0 {
            return Ok(None);
        }
        let engine = &mut active.engine;
        selection.validate(engine)?;
        engine.check_track_count()?;
        if !engine.permits_track(track, MediaKind::Video) {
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
            return Ok(None);
        }
        let before = engine.generation();
        let result = engine.begin_seek(&intent, mp4_landing);
        let after = engine.generation();
        if let Err(e) = result {
            if before != after {
                self.shutdown(Terminal::Failed);
            }
            return Err(e);
        }
        let source = engine.source();
        active.source.invalidate();
        if active.mode == Running::Ended {
            active.mode = Running::Reading;
        }
        self.drain();
        self.epoch = epoch;
        self.generation = after;
        self.selection = selection;
        self.stage_seek(source, intent);
        Ok(Some(intent))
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
        capabilities: triergon_core::SourceCapabilities,
        next: &mut Option<S>,
        discontinuity: bool,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        if cancel.load(Ordering::Relaxed) {
            self.cancel();
            return Err(Error::Cancelled);
        }
        let active = self.lifecycle.active_mut()?;
        if active.mode == Running::Ended {
            return Err(Error::Closed);
        }
        if work.remaining() == 0 {
            return Ok(false);
        }
        let source = next
            .take()
            .ok_or(Error::Invalid("next source owner missing"))?;
        work.try_charge(1);
        let result = active
            .engine
            .continue_entity(id, capabilities, discontinuity);
        if let Err(error) = result {
            *next = Some(source);
            return Err(error);
        }
        active.source.close();
        active.source = SourceOwner::new(source);
        self.request = None;
        Ok(true)
    }
    /// Prepares an explicit fresh MP4 catalogue without polling either source.
    /// The candidate must have a distinct caller-assigned source ID. Failure
    /// or cancellation leaves both catalogues and queued outputs in place.
    pub fn prepare_mp4_catalogue<'a>(
        &'a mut self,
        next: &'a mut Option<Mp4Catalogue<S>>,
        selection: Selection,
        work: &mut WorkBudget,
        cancel: &'a AtomicBool,
    ) -> Result<Option<CatalogueCommit<'a, S, B>>> {
        self.prepare_catalogue_change(next, CatalogueChange::Replace(selection), work, cancel)
    }

    fn prepare_retired_queue(&self) -> Result<BudgetVec<Option<Output>>> {
        let mut queue = BudgetVec::new(&self.pool);
        if let Some(output) = self.output.queue() {
            queue::allocate_slots(&mut queue, output.len())?;
        }
        Ok(queue)
    }

    fn progressive_seek_candidate<'a>(&self, next: &'a Mp4Catalogue<S>) -> Result<&'a Engine> {
        let (Some(Engine::Mp4(old)), engine @ Engine::Mp4(candidate)) =
            (self.engine(), &next.engine)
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
        seek: RangeSeek<'_>,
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
        if self.clock != seek.intent.clock {
            return Err(Error::Invalid(match seek.intent.clock {
                ClockChoice::Source => "source seek clock changed",
                ClockChoice::Demux => "demux seek clock changed",
            }));
        }
        self.apply_seek(
            seek.intent.track,
            seek.intent.target,
            seek.selection,
            Some(seek.landing),
            work,
            cancel,
        )
        .map(|intent| intent.is_some())
    }

    pub(crate) fn prepare_catalogue_change<'a>(
        &'a mut self,
        next: &'a mut Option<Mp4Catalogue<S>>,
        change: CatalogueChange<'a>,
        work: &mut WorkBudget,
        cancel: &'a AtomicBool,
    ) -> Result<Option<CatalogueCommit<'a, S, B>>> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let active = self.lifecycle.active().ok_or(Error::Closed)?;
        if work.remaining() == 0 {
            return Ok(None);
        }
        let (engine, selection, seek) = match change {
            CatalogueChange::Replace(selection) => {
                let old = &active.engine;
                if !matches!(old, Engine::Mp4(_)) {
                    return Err(Error::Invalid("catalogue replacement needs active MP4"));
                }
                let engine = &next
                    .as_ref()
                    .ok_or(Error::Invalid("replacement missing"))?
                    .engine;
                engine.validate_binding()?;
                if !engine.pool().same_pool(&self.pool) {
                    return Err(Error::ForeignPool);
                }
                if engine.source() == old.source() {
                    return Err(Error::SourceMismatch);
                }
                (engine, selection, None)
            }
            CatalogueChange::ProgressiveSeek(seek) => {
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
                (engine, seek.selection, Some((seek.intent, seek.landing)))
            }
        };
        let epoch = self.epoch.checked_add(1).ok_or(Error::Overflow)?;
        if !work.try_charge(1) {
            return Ok(None);
        }
        if seek.is_none() {
            selection.validate(engine)?;
        }
        let queue = self.prepare_retired_queue()?;
        Ok(Some(CatalogueCommit {
            player: self,
            next,
            selection,
            epoch,
            queue,
            cancel,
            seek,
        }))
    }

    /// Replaces the MP4 catalogue with `next`, preparing and committing in one call;
    /// `None` when `work` had no work left.
    pub fn replace_mp4_catalogue(
        &mut self,
        next: &mut Option<Mp4Catalogue<S>>,
        selection: Selection,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<RetiredCatalogue>> {
        self.prepare_mp4_catalogue(next, selection, work, cancel)?
            .map(CatalogueCommit::commit)
            .transpose()
    }
    pub(crate) fn commit_mp4_catalogue(
        &mut self,
        next: Mp4Catalogue<S>,
        selection: Selection,
        epoch: u64,
        mut queue: BudgetVec<Option<Output>>,
    ) -> Result<RetiredCatalogue> {
        let active = self.lifecycle.active_mut()?;
        if let Some(output) = self.output.queue_mut() {
            output.retire_into(&mut queue);
        }
        let retired = RetiredCatalogue {
            engine: Some(std::mem::replace(&mut active.engine, next.engine)),
            queue,
            head: 0,
            pending: self.pending.take(),
            request: self.request.take(),
            seek: self.seek.take().map(|seek| seek.intent),
        };
        active.source.close();
        active.source = next.source;
        self.seek_read = 0;
        self.selection = selection;
        self.epoch = epoch;
        self.generation = active.engine.generation();
        // Clock view and the cumulative event cap remain the caller's original
        // choices. Ordinal/revision restart belongs to the new source, not a repair
        // of the old source clocks/configuration/cursor.
        if active.mode == Running::Ended {
            active.mode = Running::Reading;
        }
        Ok(retired)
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
        self.lifecycle
            .active_mut()?
            .engine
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
        let accepted = self.lifecycle.active_mut()?.engine.provide(reply)?;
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
        if self.state() != State::Paused
            && let Some(output) = self.output.queue_mut().and_then(queue::OutputQueue::pop)
        {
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
            self.shutdown(Terminal::Failed);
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
        let active = match &mut self.lifecycle {
            Lifecycle::Active(Active {
                mode: Running::Paused,
                ..
            }) => return Ok(Progress::Paused),
            Lifecycle::Active(Active {
                mode: Running::Ended,
                ..
            }) => return Ok(Progress::Ended),
            Lifecycle::Active(active) => active,
            Lifecycle::Terminal(Terminal::Stopped | Terminal::Cancelled) => {
                return Ok(Progress::Stopped);
            }
            Lifecycle::Terminal(Terminal::Failed) => return Err(Error::Closed),
        };
        if w.remaining() == 0 {
            return Ok(Progress::Yield);
        }
        if let Some(queue) = self.output.queue_mut() {
            if queue.len() == self.policy.slots {
                return Ok(Progress::OutputFull);
            }
            if slot.is_none() {
                queue.prepare(self.policy.slots)?;
            }
        }
        if let Some(PendingEvent { event, source }) = self.pending.take() {
            return match self.admit(&event, w, *events) {
                Ok(Some(Admitted {
                    bytes,
                    delivery: Some(delivery),
                })) => Ok(self.publish(source, event, bytes, delivery, slot, events)),
                Ok(Some(Admitted { delivery: None, .. })) => {
                    *events += 1;
                    Ok(Progress::Yield)
                }
                result => {
                    self.pending = Some(PendingEvent { event, source });
                    result.map(|_| Progress::Yield)
                }
            };
        }
        if let Some(r) = self.request.clone() {
            let reply = active.source.poll(&r, w, &self.cancel)?;
            self.provide(&reply)?;
            return Ok(Progress::Yield);
        }
        let engine = &mut active.engine;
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
                active.mode = Running::Ended;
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
        let occupied = self
            .output
            .queue()
            .map_or(0, queue::OutputQueue::payload_bytes);
        let available = self.policy.queued_payload_bytes - occupied;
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
                .validate(self.engine().ok_or(Error::Closed)?)?;
        }
        let facts_only = (self.clock == ClockChoice::Source
            && matches!(e, Event::Demux(DemuxEvent::Pes { .. })))
            || (self.clock == ClockChoice::Demux
                && matches!(
                    e,
                    Event::Ts(crate::TsEvent {
                        source: TraceEvent::Pes(pes),
                        ..
                    }) if self.engine().is_some_and(|engine| {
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
                            && let Some(Engine::Matroska(matroska)) = self.engine()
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
                    (ClockChoice::Demux, None, Event::Demux(DemuxEvent::Pes { clock, .. })) => {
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
                                Some(s) if base.ticks_before(pts, s.intent.target) => {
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
            return Err(event_count_limit());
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
                && let Ok(Active {
                    engine: Engine::Matroska(matroska),
                    ..
                }) = self.lifecycle.active_mut()
            {
                matroska.observe_output(output);
            }
            if bytes != 0
                && matches!(delivery, Delivery::Present | Delivery::Unselected)
                && event.track() == Some(seek.intent.track)
                && !matches!(&event, Event::Mp4(crate::mp4::Mp4Event::ShortPacket(_)))
                && !matches!(&event, Event::Demux(DemuxEvent::Pes { packet, .. }) if packet.is_corrupt())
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
        } else if let Some(queue) = self.output.queue_mut() {
            queue.reserve_output(bytes)
        } else {
            return Progress::OutputFull;
        };
        *destination = Some(Output {
            scope: OutputScope {
                source,
                pool: self.pool.clone(),
                session: self.session,
                epoch: self.epoch,
                generation: self.generation,
            },
            event,
            delivery,
            bytes,
        });
        *events += 1;
        Progress::Queued
    }
}
impl<S: Source, B: OutputBuffer> Drop for Playback<S, B> {
    fn drop(&mut self) {
        self.shutdown(Terminal::Stopped);
    }
}
