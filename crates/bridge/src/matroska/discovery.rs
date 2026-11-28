//! Bounded initial Matroska discovery over the player's original Source.
mod audio;
mod video;

use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, BudgetVec, Error, InputRequest, Result, WorkBudget};
use triergon_matroska::{Configuration, Event as MkvEvent, TypedPacket as Packet};
use triergon_playback::{
    Engine, Event, Output, Player, PlayerPolicy, Progress, Selection, Source, SourceOwner,
    SourceReply, State, matroska::ReplayOutput,
};
use triergon_subtitles::pgs::{Composition, Envelope, SegmentIter};

/// Bounds of Matroska startup discovery; reaching one ends it.
#[derive(Clone, Copy, Debug)]
pub struct MatroskaDiscoveryLimits {
    /// Count complete demuxed packet payloads, including the packet that
    /// reaches the threshold.
    pub packet_bytes: usize,
    /// Hard cap on new transport bytes supplied while discovering.
    pub source_bytes: usize,
    /// Includes configuration and other source events kept for replay.
    pub outputs: usize,
}

impl Default for MatroskaDiscoveryLimits {
    fn default() -> Self {
        Self {
            packet_bytes: 5_000_000,
            source_bytes: 8 * 1024 * 1024,
            outputs: 4096,
        }
    }
}

/// Why discovery stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatroskaDiscoveryCutoff {
    /// Every selected stream is ready.
    StreamsReady,
    /// The packet byte bound was reached.
    PacketBytes,
    /// The source byte bound was reached.
    SourceBytes,
    /// The output bound was reached.
    OutputCount,
    /// The source ended.
    SourceEnd,
}

/// One step of discovery.
#[derive(Debug)]
pub enum MatroskaDiscoveryStep {
    /// The player's progress: answer its request or poll again.
    Progress(Progress),
    /// Discovery stopped: call `finish`.
    Ready(MatroskaDiscoveryCutoff),
}

/// Holds the source through discovery and subsequent unrestricted playback.
#[derive(Debug)]
pub struct MatroskaStartupSource<S> {
    source: S,
    remaining: Option<usize>,
}

impl<S: Source> Source for MatroskaStartupSource<S> {
    fn poll(
        &mut self,
        request: &InputRequest,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<SourceReply> {
        let Some(remaining) = self.remaining else {
            return self.source.poll(request, work, cancel);
        };
        if remaining == 0 && request.maximum != 0 {
            return Ok(SourceReply::Pending);
        }
        let mut bounded = request.clone();
        bounded.maximum = bounded.maximum.min(remaining);
        let reply = self.source.poll(&bounded, work, cancel)?;
        if let SourceReply::Data(window) = &reply {
            let bytes = window.bytes().len();
            if bytes > bounded.maximum {
                return Err(Error::Limit {
                    requested: bytes,
                    maximum: bounded.maximum,
                });
            }
            self.remaining = Some(remaining - bytes);
        }
        Ok(reply)
    }

    fn invalidate(&mut self) {
        self.source.invalidate();
    }

    fn abort(&mut self) {
        self.source.abort();
    }

    fn close(&mut self) {
        self.source.close();
    }
}

/// Readiness after a bounded inspection of the current packet.
#[derive(Clone, Copy)]
#[repr(u8)]
enum Observed {
    NotReady = 0,
    Ready = 1,
    Pending = 2,
}

impl Observed {
    const fn decided(ready: bool) -> Self {
        if ready { Self::Ready } else { Self::NotReady }
    }
}

#[derive(Debug)]
struct Readiness {
    configuration: Configuration,
    waiting: u64,
    pgs: u64,
    audio: audio::AudioProbe,
    video: video::VideoProbe,
}

impl Readiness {
    fn new(configuration: &Configuration, probe_subtitles: bool) -> Result<Self> {
        let tracks = configuration.tracks();
        // Using policy errors for the three discovery and clock count bounds raises gated Matroska counts by 0.113%.
        if tracks.len() > 64 {
            return Err(Error::Limit {
                requested: tracks.len(),
                maximum: 64,
            });
        }
        let mut waiting = 0;
        let mut pgs = 0;
        for (index, track) in tracks.iter().enumerate() {
            let bit = 1_u64 << index;
            match (track.kind, track.codec.as_str()) {
                (17, _) if !probe_subtitles => {}
                (17, "S_HDMV/PGS") => {
                    pgs |= bit;
                    waiting |= bit;
                }
                (
                    17,
                    "S_VOBSUB" | "S_DVBSUB" | "S_TEXT/UTF8" | "S_TEXT/ASS" | "S_TEXT/SSA"
                    | "S_TEXT/WEBVTT",
                ) => {}
                _ => waiting |= bit,
            }
        }
        Ok(Self {
            configuration: configuration.clone(),
            waiting,
            pgs,
            audio: audio::AudioProbe::default(),
            video: video::VideoProbe::default(),
        })
    }

    fn observe(
        &mut self,
        output: &Output,
        packet: &Packet,
        cursor: &mut usize,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        if packet.configuration.generation() != self.configuration.generation()
            || packet.configuration.revision() != self.configuration.revision()
            || !std::ptr::eq(packet.configuration.tracks(), self.configuration.tracks())
            || packet.packet.track >= self.configuration.tracks().len()
        {
            return Err(Error::Invalid("Matroska discovery packet configuration"));
        }
        let bit = 1_u64 << packet.packet.track;
        if self.waiting & bit == 0 {
            return Ok(true);
        }
        let track = &self.configuration.tracks()[packet.packet.track];
        let observed = match track.kind {
            1 => Some(self.video.poll(output, packet, track, work, cancel)?),
            2 => Some(self.audio.poll(output, packet, track, work, cancel)?),
            _ => None,
        };
        if let Some(observed) = observed {
            return Ok(match observed {
                Observed::Pending => false,
                Observed::Ready => {
                    self.waiting &= !bit;
                    true
                }
                Observed::NotReady => true,
            });
        }
        if self.pgs & bit == 0 {
            return Ok(true);
        }
        let bytes = packet.packet.data.as_ref();
        while *cursor < bytes.len() {
            if cancel.load(Ordering::Relaxed) || !work.try_charge(1) {
                return Ok(false);
            }
            let Some(Ok(segment)) = SegmentIter::new(&bytes[*cursor..], Envelope::Packet).next()
            else {
                *cursor = bytes.len();
                break;
            };
            *cursor += segment.raw.len();
            if segment.kind == 0x16
                && Composition::parse(segment)
                    .is_ok_and(|canvas| canvas.width != 0 && canvas.height != 0)
            {
                self.waiting &= !bit;
                break;
            }
        }
        Ok(true)
    }
}

/// Retains outputs in source order until discovery completes.
#[derive(Debug)]
pub struct MatroskaDiscovery<S: Source>(Discovery<S, BudgetVec<Output>>);

/// Discovery over the player of a fresh Matroska reader, keeping what it reads in `R`.
#[derive(Debug)]
struct Discovery<S: Source, R> {
    player: Player<MatroskaStartupSource<S>>,
    limits: MatroskaDiscoveryLimits,
    outputs: R,
    pending: Option<Output>,
    pending_segment: usize,
    pending_observed: bool,
    probe_subtitles: bool,
    packet_bytes: usize,
    readiness: Option<Readiness>,
    cutoff: Option<MatroskaDiscoveryCutoff>,
}

/// Where discovery keeps the outputs it reads, in source order.
trait Replay {
    fn new(budget: &Budget) -> Self;
    fn len(&self) -> usize;
    fn clear(&mut self);
    /// Keeps `output`; a refused one goes back to `pending`.
    fn keep(&mut self, output: Output, pending: &mut Option<Output>) -> Result<()>;
}

impl Replay for BudgetVec<Output> {
    #[inline]
    fn new(budget: &Budget) -> Self {
        BudgetVec::new(budget)
    }

    #[inline]
    fn len(&self) -> usize {
        BudgetVec::len(self)
    }

    #[inline]
    fn clear(&mut self) {
        BudgetVec::clear(self);
    }

    #[inline]
    fn keep(&mut self, output: Output, pending: &mut Option<Output>) -> Result<()> {
        self.try_push(output).map_err(|failure| {
            *pending = Some(failure.value);
            failure.error
        })
    }
}

impl Replay for BudgetVec<ReplayOutput> {
    #[inline]
    fn new(budget: &Budget) -> Self {
        BudgetVec::new(budget)
    }

    #[inline]
    fn len(&self) -> usize {
        BudgetVec::len(self)
    }

    #[inline]
    fn clear(&mut self) {
        BudgetVec::clear(self);
    }

    #[inline]
    fn keep(&mut self, output: Output, pending: &mut Option<Output>) -> Result<()> {
        let output = output.into_matroska_replay().ok_or(Error::Invalid(
            "unexpected event in Matroska startup replay",
        ))?;
        self.try_push(output).map_err(|failure| {
            *pending = Some(failure.value.into_output());
            failure.error
        })
    }
}

/// Startup replay stored using the typed Matroska event representation.
#[derive(Debug)]
pub struct MatroskaReplayPrefix(BudgetVec<ReplayOutput>);

impl MatroskaReplayPrefix {
    /// The buffered events, in source order.
    pub fn events(&self) -> impl ExactSizeIterator<Item = &MkvEvent> {
        self.0.as_slice().iter().map(|output| &output.event)
    }

    /// Prepare one retained replay event through the same feed checks as a live output.
    pub fn feed_packet<'a>(
        &'a self,
        ordinal: usize,
        feed: &'a super::MatroskaTrackFeed,
    ) -> Result<Option<super::MatroskaFeedJob<'a>>> {
        let output = self
            .0
            .as_slice()
            .get(ordinal)
            .ok_or(Error::Invalid("Matroska replay ordinal"))?;
        let MkvEvent::Packet(packet) = &output.event else {
            return Ok(None);
        };
        feed.association
            .selected_source(packet, output.delivery)?
            .map(|source| feed.prepare_packet(source))
            .transpose()
    }

    /// Move each output in original order, preserving scope and delivery.
    pub fn into_outputs(self) -> impl ExactSizeIterator<Item = Output> {
        self.0.into_iter().map(ReplayOutput::into_output)
    }
}

/// The same discovery operation with a format-specific replay buffer.
#[derive(Debug)]
pub struct MatroskaCompactDiscovery<S: Source>(Discovery<S, BudgetVec<ReplayOutput>>);

/// The end of compact discovery.
#[derive(Debug)]
pub struct MatroskaCompactDiscovered<S: Source> {
    /// The player, reading on after the prefix without the discovery bound.
    pub player: Player<MatroskaStartupSource<S>>,
    /// The outputs read while discovering, to deliver first.
    pub prefix: MatroskaReplayPrefix,
    /// Why discovery stopped.
    pub cutoff: MatroskaDiscoveryCutoff,
}

impl<S: Source> MatroskaCompactDiscovery<S> {
    /// Discovery over a fresh player of `engine`.
    pub fn new(
        engine: Engine,
        source: SourceOwner<S>,
        selection: Selection,
        player_policy: PlayerPolicy,
        limits: MatroskaDiscoveryLimits,
    ) -> Result<Self> {
        Ok(Self(Discovery::new(
            engine,
            source,
            selection,
            player_policy,
            limits,
        )?))
    }

    /// Start an A/V feed as soon as its streams are ready. Subtitle packets
    /// remain selected and are replayed or read in source order. Their first
    /// display set may occur well after the start of playback.
    pub fn for_av_feed(
        engine: Engine,
        source: SourceOwner<S>,
        selection: Selection,
        player_policy: PlayerPolicy,
        limits: MatroskaDiscoveryLimits,
    ) -> Result<Self> {
        let mut discovery = Self::new(engine, source, selection, player_policy, limits)?;
        discovery.0.probe_subtitles = false;
        Ok(discovery)
    }

    /// The buffered events, in source order.
    pub fn buffered_events(&self) -> impl ExactSizeIterator<Item = &MkvEvent> {
        self.0.outputs.as_slice().iter().map(|output| &output.event)
    }

    /// Confirms a track for a configuration revision. See [`MatroskaDiscovery::confirm_stream_ready`].
    pub fn confirm_stream_ready(&mut self, track: u64, revision: u64) -> Result<()> {
        self.0.confirm_stream_ready(track, revision)
    }

    /// Reads within `work` until every selected stream is ready or a bound is reached.
    pub fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<MatroskaDiscoveryStep> {
        self.0.poll(work, cancel)
    }

    /// Ends discovery. Fails with `Invalid` while it is still running.
    pub fn finish(mut self) -> Result<MatroskaCompactDiscovered<S>> {
        let cutoff = self.0.release_source()?;
        Ok(MatroskaCompactDiscovered {
            player: self.0.player,
            prefix: MatroskaReplayPrefix(self.0.outputs),
            cutoff,
        })
    }
}

/// The end of discovery.
#[derive(Debug)]
pub struct MatroskaDiscovered<S: Source> {
    /// The player, reading on after the prefix without the discovery bound.
    pub player: Player<MatroskaStartupSource<S>>,
    /// The outputs read while discovering, to deliver first.
    pub prefix: BudgetVec<Output>,
    /// Why discovery stopped.
    pub cutoff: MatroskaDiscoveryCutoff,
}

impl<S: Source> MatroskaDiscovery<S> {
    /// Discovery over a fresh player of `engine`.
    pub fn new(
        engine: Engine,
        source: SourceOwner<S>,
        selection: Selection,
        player_policy: PlayerPolicy,
        limits: MatroskaDiscoveryLimits,
    ) -> Result<Self> {
        Ok(Self(Discovery::new(
            engine,
            source,
            selection,
            player_policy,
            limits,
        )?))
    }

    /// The buffered outputs, in source order.
    pub fn buffered(&self) -> &[Output] {
        self.0.outputs.as_slice()
    }

    /// Report codec discovery performed by an audio/video or other stream
    /// consumer. The revision is from the configuration that consumer used.
    /// PGS readiness comes from its actual presentation segment.
    pub fn confirm_stream_ready(&mut self, track: u64, revision: u64) -> Result<()> {
        self.0.confirm_stream_ready(track, revision)
    }

    /// Reads within `work` until every selected stream is ready or a bound is reached.
    pub fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<MatroskaDiscoveryStep> {
        self.0.poll(work, cancel)
    }

    /// Ends discovery. Fails with `Invalid` while it is still running.
    pub fn finish(mut self) -> Result<MatroskaDiscovered<S>> {
        let cutoff = self.0.release_source()?;
        Ok(MatroskaDiscovered {
            player: self.0.player,
            prefix: self.0.outputs,
            cutoff,
        })
    }
}

impl<S: Source, R: Replay> Discovery<S, R> {
    fn new(
        engine: Engine,
        source: SourceOwner<S>,
        selection: Selection,
        player_policy: PlayerPolicy,
        limits: MatroskaDiscoveryLimits,
    ) -> Result<Self> {
        if engine
            .matroska_reader()
            .is_none_or(|reader| reader.configuration().is_some())
            || limits.outputs == 0
            || limits.packet_bytes == 0
            || limits.source_bytes == 0
        {
            return Err(Error::Invalid(
                "Matroska discovery needs a fresh reader and positive limits",
            ));
        }
        let source = source.map(|source| MatroskaStartupSource {
            source,
            remaining: Some(limits.source_bytes),
        })?;
        let player = Player::new_direct(engine, source, selection, player_policy)?;
        let outputs = R::new(player.budget());
        Ok(Self {
            player,
            limits,
            outputs,
            pending: None,
            pending_segment: 0,
            pending_observed: false,
            probe_subtitles: true,
            packet_bytes: 0,
            readiness: None,
            cutoff: None,
        })
    }

    fn confirm_stream_ready(&mut self, track: u64, revision: u64) -> Result<()> {
        let state = self
            .readiness
            .as_mut()
            .filter(|state| self.cutoff.is_none() && state.configuration.revision() == revision)
            .ok_or(Error::Invalid(
                "Matroska discovery configuration not current",
            ))?;
        let index = state
            .configuration
            .tracks()
            .iter()
            .position(|entry| entry.number == track)
            .ok_or(Error::Invalid("Matroska discovery track number"))?;
        let bit = 1_u64 << index;
        if state.pgs & bit != 0 {
            return Err(Error::Invalid(
                "Matroska PGS readiness comes from its packet",
            ));
        }
        state.waiting &= !bit;
        Ok(())
    }

    fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<MatroskaDiscoveryStep> {
        if cancel.load(Ordering::Relaxed) {
            self.player.cancel();
            self.outputs.clear();
            self.pending = None;
            self.cutoff = None;
            return Err(Error::Cancelled);
        }
        if matches!(
            self.player.state(),
            State::Failed | State::Stopped | State::Cancelled
        ) {
            return Err(Error::Closed);
        }
        if let Some(cutoff) = self.cutoff {
            return Ok(MatroskaDiscoveryStep::Ready(cutoff));
        }
        if work.remaining() == 0 {
            return Ok(MatroskaDiscoveryStep::Progress(Progress::Yield));
        }
        if self.pending.is_none() {
            if self
                .readiness
                .as_ref()
                .is_some_and(|state| state.waiting == 0)
            {
                return Ok(self.complete(MatroskaDiscoveryCutoff::StreamsReady));
            }
            if self.packet_bytes >= self.limits.packet_bytes {
                return Ok(self.complete(MatroskaDiscoveryCutoff::PacketBytes));
            }
            if self.outputs.len() == self.limits.outputs {
                return Ok(self.complete(MatroskaDiscoveryCutoff::OutputCount));
            }
            let progress = self.player.read_output(&mut self.pending, work, cancel)?;
            match progress {
                Progress::Queued => {}
                Progress::Ended => return Ok(self.complete(MatroskaDiscoveryCutoff::SourceEnd)),
                Progress::NeedInput(_)
                    if self
                        .player
                        .source_mut()
                        .is_some_and(|source| source.remaining == Some(0)) =>
                {
                    return Ok(self.complete(MatroskaDiscoveryCutoff::SourceBytes));
                }
                progress => return Ok(MatroskaDiscoveryStep::Progress(progress)),
            }
        }
        self.buffer_output(work, cancel)
    }

    fn buffer_output(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<MatroskaDiscoveryStep> {
        let output = self
            .pending
            .as_ref()
            .ok_or(Error::Invalid("Matroska discovery lost output"))?;
        if cancel.load(Ordering::Relaxed) || work.remaining() == 0 {
            return Ok(MatroskaDiscoveryStep::Progress(Progress::Yield));
        }
        let packet_bytes = match output.event() {
            Event::Matroska(MkvEvent::Packet(packet)) => {
                if !self.pending_observed {
                    let ready = self.readiness.as_mut().ok_or(Error::Invalid(
                        "Matroska discovery packet before configuration",
                    ))?;
                    if !ready.observe(output, packet, &mut self.pending_segment, work, cancel)? {
                        return Ok(MatroskaDiscoveryStep::Progress(Progress::Yield));
                    }
                }
                packet.packet.data.len()
            }
            Event::Matroska(MkvEvent::Configuration(configuration)) => {
                if !self.pending_observed {
                    self.readiness = Some(Readiness::new(configuration, self.probe_subtitles)?);
                }
                0
            }
            _ => 0,
        };
        self.pending_observed = true;
        if !work.try_charge(1) {
            return Ok(MatroskaDiscoveryStep::Progress(Progress::Yield));
        }
        let total = self
            .packet_bytes
            .checked_add(packet_bytes)
            .ok_or(Error::Overflow)?;
        let output = self
            .pending
            .take()
            .ok_or(Error::Invalid("Matroska discovery lost output"))?;
        self.outputs.keep(output, &mut self.pending)?;
        self.packet_bytes = total;
        self.pending_segment = 0;
        self.pending_observed = false;
        Ok(MatroskaDiscoveryStep::Progress(Progress::Queued))
    }

    fn complete(&mut self, cutoff: MatroskaDiscoveryCutoff) -> MatroskaDiscoveryStep {
        self.cutoff = Some(cutoff);
        MatroskaDiscoveryStep::Ready(cutoff)
    }

    fn release_source(&mut self) -> Result<MatroskaDiscoveryCutoff> {
        let cutoff = self
            .cutoff
            .ok_or(Error::Invalid("Matroska discovery still running"))?;
        self.player.source_mut().ok_or(Error::Closed)?.remaining = None;
        Ok(cutoff)
    }
}
