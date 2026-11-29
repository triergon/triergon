//! Complete access units read from a transport stream with the framers of
//! `triergon-framing`, beside every source event.
mod advance;
mod lane;
mod limits;
mod model;
mod seek;
use crate::compat::adts;
use crate::stream::{CarrierObservation, TransportStream};
use advance::{InFlight, LaneWork};
use lane::{Lane, StorageScan};
pub use limits::{
    AudioEofPolicy, DvbSubtitleTailPolicy, ReaderLimits, UnframedAudioPolicy, UnframedVideo,
};
pub use model::{
    Ac3AccessUnit, AccessUnit, DtsAudioFrame, DtsExtensionFrame, DvbSubtitleUnit, FramedSource,
    IncompleteVideo, LatmPes, LoasFrame, MpegAudioFrame, MpegPictureCoding, MpegVideoPicture,
    ObservationKind, Packet, PacketClock, PayloadSource, PesSource, ReaderEvent, SourceEvent,
    SourceEventView, Track, UnframedAudio,
};
use model::{ProgramMapEvent, Shared};
pub use seek::{SeekEntity, SeekOptions};
use std::sync::atomic::AtomicBool;
use triergon_core::container::{ContainerReader, Event, ReaderStep, SeekRequest, TrackId};
use triergon_core::{
    Budget, BudgetVec, Charged, Error, InputCursor, InputRequest, InputToken, InputWindow, Result,
    SourceCapabilities, SourceFailure, SourceId, SourceLocation, Step, WorkBudget,
};

/// Interpretation of the next physical entity in a transport stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntityTransition {
    /// Continue PSI, PES, clock and access-unit state across the boundary.
    Contiguous,
    /// Start a new configuration and clock epoch, reporting interrupted units.
    Discontinuity,
}

#[derive(Clone, Copy)]
struct NextEntity {
    source: SourceId,
    capabilities: SourceCapabilities,
    transition: EntityTransition,
}

/// How the current entity ends.
#[derive(Clone, Copy)]
enum Ending {
    /// No end has been declared.
    Open,
    /// The current entity is complete; the reader continues with this one.
    Continues(NextEntity),
    /// The transport reached the logical end here and drains its assemblers.
    Ended(SourceLocation),
    /// `Finished` has been published.
    Finished(SourceLocation),
}

enum PacketTracks {
    All,
    Selected(BudgetVec<u16>),
    Closed,
}

/// The input and transport state the reader reads from.
#[expect(
    clippy::large_enum_variant,
    reason = "the open transport is the common case and stays inline"
)]
enum Transport {
    /// `input` is being read; `stream` is open until the transport finishes.
    Reading { input: InputCursor, stream: Stream },
    /// Closed or failed: every call reports this error.
    Stopped(Error),
}

/// The transport stream of a reader that is reading.
#[expect(
    clippy::large_enum_variant,
    reason = "the open transport is the common case and stays inline"
)]
enum Stream {
    /// Transport packets are being read.
    Open(TransportStream),
    /// The transport finished and released its storage; lane fragments remain.
    Released,
}

impl Stream {
    fn open(&self) -> Option<&TransportStream> {
        match self {
            Self::Open(stream) => Some(stream),
            Self::Released => None,
        }
    }
}

/// Reads complete access units from a TS188 or M2TS192 transport stream, beside every source
/// event of the stream. It does no I/O. A stream with no framer is reported once
/// ([`ReaderEvent::Unsupported`]); its PMT and PES still arrive as source events.
pub struct Reader {
    session: ReaderSession,
    run: ReaderRun,
}

struct ReaderSession {
    pool: Budget,
    window: usize,
    limits: ReaderLimits,
    packet_tracks: PacketTracks,
}

struct ReaderRun {
    source: SourceId,
    caps: SourceCapabilities,
    transport: Transport,
    lanes: BudgetVec<Lane>,
    tracks: BudgetVec<Track>,
    staged_tracks: BudgetVec<Track>,
    map: Option<Shared<ProgramMapEvent>>,
    flight: InFlight,
    lane_work: LaneWork,
    tsid: Option<u16>,
    boundary: Option<SourceEvent>,
    ending: Ending,
    storage: Option<StorageScan>,
    seek: BudgetVec<seek::Seeking>,
    seek_index: Option<Shared<seek::SeekIndex>>,
    seek_entities: Option<Charged<Box<seek::EntityPlan>>>,
    continued_entity: bool,
}

impl ReaderSession {
    #[inline(always)]
    fn open(&self, source: SourceId, caps: SourceCapabilities) -> Result<ReaderRun> {
        let pool = &self.pool;
        let limits = self.limits;
        let input_window = self.window;
        if let Some(selection) = limits.unlabelled_dts_core
            && (selection.program == 0
                || !crate::transport::pid::ELEMENTARY.contains(&selection.pid))
        {
            return Err(Error::Invalid("unlabelled DTS core selection"));
        }
        if limits.maximum_audio_frame_bytes == 0
            || limits.maximum_dts_hd_pes_bytes == 0
            || limits.maximum_access_units == 0
            || limits.maximum_pes_per_access_unit == 0
            || limits.elementary_input_window == 0
            || limits.program == Some(0)
        {
            return Err(Error::Invalid("MPEG-TS access-unit reader limits"));
        }
        limits.transport.validate()?;
        let input = InputCursor::new(pool, source, caps, input_window)?;
        let mut stream = TransportStream::new_with_program(
            pool.clone(),
            limits.format,
            limits.transport,
            limits.program,
            limits.descriptor_namespace,
        )?;
        stream.share_input();
        stream.set_pcr_policy(limits.pcr_policy);
        if limits.adts_pes_policy == adts::PesPolicy::ReportUnbounded {
            stream.allow_unbounded_adts();
        }
        Ok(ReaderRun {
            source,
            caps,
            transport: Transport::Reading {
                input,
                stream: Stream::Open(stream),
            },
            lanes: BudgetVec::new(pool),
            tracks: BudgetVec::new(pool),
            staged_tracks: BudgetVec::new(pool),
            map: None,
            flight: InFlight::Idle,
            lane_work: LaneWork::Idle,
            tsid: None,
            boundary: None,
            ending: Ending::Open,
            storage: None,
            seek: BudgetVec::new(pool),
            seek_index: None,
            seek_entities: None,
            continued_entity: false,
        })
    }
}

impl ReaderRun {
    fn input(&self) -> Result<&InputCursor> {
        match &self.transport {
            Transport::Reading { input, .. } => Ok(input),
            Transport::Stopped(error) => Err(*error),
        }
    }

    fn input_mut(&mut self) -> Result<&mut InputCursor> {
        match &mut self.transport {
            Transport::Reading { input, .. } => Ok(input),
            Transport::Stopped(error) => Err(*error),
        }
    }

    fn request(&self) -> Result<InputRequest> {
        Ok(self.input()?.request())
    }
}

impl std::fmt::Debug for Reader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reader")
            .field("source", &self.run.source)
            .field("limits", &self.session.limits)
            .field("tracks", &self.run.lanes.len())
            .field("finished", &matches!(self.run.ending, Ending::Finished(_)))
            .field("failure", &self.healthy().err())
            .finish_non_exhaustive()
    }
}

impl Reader {
    /// A reader of the transport stream in `source`, charging its state to `pool`, with an input
    /// window of `input_window` bytes.
    ///
    /// Fails with `Invalid` when a count or byte limit in `limits` is zero, `program` is 0 or the
    /// unlabelled DTS core selection names program 0 or a reserved PID, and when the transport
    /// limits or the input window are invalid.
    pub fn new(
        pool: &Budget,
        source: SourceId,
        caps: SourceCapabilities,
        limits: ReaderLimits,
        input_window: usize,
    ) -> Result<Self> {
        let session = ReaderSession {
            pool: pool.clone(),
            window: input_window,
            limits,
            packet_tracks: PacketTracks::All,
        };
        let run = session.open(source, caps)?;
        Ok(Self { session, run })
    }
    /// Frame access units only for the supplied elementary PIDs.
    ///
    /// All track metadata and original transport events remain available,
    /// including diagnostics and PES on unselected PIDs. An empty selection
    /// reads source events only. Reset keeps the selection until the reader closes.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid or duplicate PID, invalid reader
    /// limits, or insufficient storage for the bounded selection.
    pub fn new_with_packet_tracks(
        pool: &Budget,
        source: SourceId,
        caps: SourceCapabilities,
        limits: ReaderLimits,
        input_window: usize,
        tracks: &[TrackId],
    ) -> Result<Self> {
        let mut reader = Self::new(pool, source, caps, limits, input_window)?;
        if tracks.len() > limits.transport.streams {
            return Err(Error::Policy("MPEG-TS stream count"));
        }
        let mut selection = BudgetVec::new(pool);
        selection.try_reserve_exact(tracks.len())?;
        for track in tracks {
            let pid = u16::try_from(track.0)
                .ok()
                .filter(|pid| crate::transport::pid::ELEMENTARY.contains(pid))
                .ok_or(Error::Invalid("MPEG-TS packet track selection"))?;
            selection.try_push(pid).map_err(|rejected| rejected.error)?;
        }
        selection.as_mut_slice().sort_unstable();
        if selection
            .as_slice()
            .windows(2)
            .any(|pair| pair[0] == pair[1])
        {
            return Err(Error::Invalid("MPEG-TS packet track selection"));
        }
        reader.session.packet_tracks = PacketTracks::Selected(selection);
        Ok(reader)
    }

    fn selected_track(&self, pid: u16) -> bool {
        match &self.session.packet_tracks {
            PacketTracks::All => true,
            PacketTracks::Selected(selection) => selection.as_slice().binary_search(&pid).is_ok(),
            PacketTracks::Closed => false,
        }
    }

    fn frames_track(&self, pid: u16) -> bool {
        if let Some(track) = self
            .run
            .seek
            .as_slice()
            .first()
            .and_then(seek::Seeking::scan_track)
        {
            return track == TrackId(pid.into());
        }
        self.selected_track(pid)
    }

    pub(crate) fn continuity_source(&self) -> Option<(&InputCursor, Option<&TransportStream>)> {
        match &self.run.transport {
            Transport::Reading { input, stream } => Some((input, stream.open())),
            Transport::Stopped(_) => None,
        }
    }

    fn input(&self) -> Result<&InputCursor> {
        self.run.input()
    }

    fn input_mut(&mut self) -> Result<&mut InputCursor> {
        self.run.input_mut()
    }

    fn stream(&self) -> Option<&TransportStream> {
        match &self.run.transport {
            Transport::Reading { stream, .. } => stream.open(),
            Transport::Stopped(_) => None,
        }
    }

    /// Drops the finished transport's storage and keeps the input.
    fn release_transport(&mut self) {
        if let Transport::Reading { stream, .. } = &mut self.run.transport {
            *stream = Stream::Released;
        }
    }
    /// Tracks in the active PMT’s stream order. The slice is empty until a map is accepted.
    pub fn tracks(&self) -> &[Track] {
        self.run.tracks.as_slice()
    }
    /// The outstanding input entity, byte offset, length bound and reply token.
    ///
    /// Fails with the reader's stopping error once it has failed or been closed.
    pub fn request(&self) -> Result<InputRequest> {
        Ok(self.input()?.request())
    }
    /// Supply charged bytes for the outstanding input request.
    /// A stopped reader returns its stopping error. A reply must match the requested entity,
    /// token and offset and use the reader’s byte pool.
    pub fn provide(&mut self, window: &InputWindow) -> Result<()> {
        self.input_mut()?.provide(window)?;
        if self.run.storage.is_some() && !window.bytes().is_empty() {
            // An early reply can add backing storage while a growth audit yields.
            self.run.storage = None;
        }
        Ok(())
    }
    /// Declares definitive end of the current entity's input. During a seek over a planned sequence
    /// of entities, this moves on to the next entity instead.
    ///
    /// A stopped reader returns its stopping error. The source and token must match the
    /// outstanding request. A `Truncated` result also stops the reader.
    pub fn finish(&mut self, source: SourceId, token: InputToken) -> Result<()> {
        self.healthy()?;
        if let Some(next) = self
            .run
            .seek_entities
            .as_deref()
            .and_then(|plan| plan.next())
        {
            self.queue_entity(
                source,
                token,
                next.source,
                next.capabilities(),
                EntityTransition::Contiguous,
            )?;
            if let Some(plan) = self.run.seek_entities.as_deref_mut() {
                plan.advance();
            }
            return Ok(());
        }
        self.finish_input(source, token)
    }

    fn finish_input(&mut self, source: SourceId, token: InputToken) -> Result<()> {
        let input = self.input_mut()?;
        let result = input.finish(source, token);
        self.run.caps = input.capabilities();
        if let Err(error) = result
            && error == Error::Truncated
        {
            self.stop(error);
        }
        result
    }
    /// Complete one entity and queue its successor. The reader consumes the
    /// final supplied bytes before requesting offset zero of the next entity.
    /// The generation is preserved and the request number advances.
    /// Use [`Self::finish`] for the last entity of the logical stream. The current source and
    /// token must match, and the successor must have a different source ID. A pending
    /// continuation, stopped reader or active seek refuses the request.
    pub fn finish_entity(
        &mut self,
        source: SourceId,
        token: InputToken,
        next: SourceId,
        capabilities: SourceCapabilities,
        transition: EntityTransition,
    ) -> Result<()> {
        self.healthy()?;
        if self.run.seek_entities.is_some() {
            return Err(Error::Invalid(
                "MPEG-TS entity continuation is managed by seek",
            ));
        }
        if !self.run.seek.is_empty() {
            return Err(Error::Unsupported("MPEG-TS seek across entities"));
        }
        self.queue_entity(source, token, next, capabilities, transition)
    }

    fn queue_entity(
        &mut self,
        source: SourceId,
        token: InputToken,
        next: SourceId,
        capabilities: SourceCapabilities,
        transition: EntityTransition,
    ) -> Result<()> {
        if !matches!(self.run.ending, Ending::Open) {
            return Err(Error::Invalid(
                "MPEG-TS entity completion already specified",
            ));
        }
        if self.run.source == next {
            return Err(Error::SourceMismatch);
        }
        token.request().checked_add(1).ok_or(Error::Overflow)?;
        self.finish_input(source, token)?;
        self.run.ending = Ending::Continues(NextEntity {
            source: next,
            capabilities,
            transition,
        });
        self.run.continued_entity = true;
        if self.run.seek_entities.is_none() {
            self.run.seek_index = None;
        }
        Ok(())
    }
    /// Reports that the current request failed; the reader stops with `Transport` or `Cancelled`.
    ///
    /// Fails with the stopping error once the reader has stopped, and when `source` and `token` do
    /// not match the current request.
    pub fn fail(
        &mut self,
        source: SourceId,
        token: InputToken,
        failure: SourceFailure,
    ) -> Result<()> {
        self.input_mut()?.fail(source, token, failure)?;
        self.stop(match failure {
            SourceFailure::Transport => Error::Transport,
            SourceFailure::Cancelled => Error::Cancelled,
        });
        Ok(())
    }
    /// Release reader-owned state, including the packet selection. Previously
    /// returned packets and events remain valid.
    pub fn close(&mut self) {
        self.stop(Error::Closed);
        if matches!(self.session.packet_tracks, PacketTracks::Selected(_)) {
            self.session.packet_tracks = PacketTracks::Closed;
        }
    }
    /// Restart the current entity with fresh transport state and a new generation.
    /// A closed reader with an explicit packet selection cannot be reset.
    pub fn reset(&mut self) -> Result<InputRequest> {
        if matches!(self.session.packet_tracks, PacketTracks::Closed) {
            return Err(Error::Closed);
        }
        let next = self.session.open(self.run.source, self.run.caps)?;
        let request = next.request()?;
        self.run = next;
        Ok(request)
    }
    fn healthy(&self) -> Result<()> {
        match self.run.transport {
            Transport::Stopped(error) => Err(error),
            Transport::Reading { .. } => Ok(()),
        }
    }
    fn stop(&mut self, error: Error) {
        self.run.transport = Transport::Stopped(error);
        self.run.lanes = BudgetVec::new(&self.session.pool);
        self.run.tracks = BudgetVec::new(&self.session.pool);
        self.run.staged_tracks = BudgetVec::new(&self.session.pool);
        self.run.flight = InFlight::Idle;
        self.run.map = None;
        self.run.lane_work = LaneWork::Idle;
        self.run.boundary = None;
        if let Ending::Continues(_) = self.run.ending {
            self.run.ending = Ending::Open;
        }
        self.run.storage = None;
        self.run.seek = BudgetVec::new(&self.session.pool);
        self.run.seek_index = None;
        self.run.seek_entities = None;
    }
    /// Advances within `work` to the next packet, other source event or progress step.
    ///
    /// Backpressure is returned as a progress step. Other errors stop the reader and are
    /// returned by later calls, except for `Allocation`, which can be retried.
    pub fn step(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<ReaderStep<Self>> {
        self.step_observing::<false>(work, cancel, |_| ())
    }

    /// Inspect carriers and ordinary continuity events in source order, then
    /// return the next packet, other source event or progress step.
    ///
    /// The callback borrows each carrier within the caller's work grant. The
    /// reader preserves the input, yield and backpressure protocol of [Self::step].
    /// During a seek, the callback resumes after the landing packet.
    pub fn step_with_carriers(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        mut observe: impl FnMut(CarrierObservation<'_>),
    ) -> Result<ReaderStep<Self>> {
        loop {
            let step = self.step_observing::<true>(work, cancel, &mut observe)?;
            if let Step::Ready(Event::Other(event)) = &step
                && let Some(event) = event.carrier_observation()
            {
                observe(event);
            } else {
                return Ok(step);
            }
        }
    }
}

impl triergon_core::source::Provide for Reader {
    fn provide(&mut self, window: &InputWindow) -> Result<()> {
        Self::provide(self, window)
    }
    fn finish(&mut self, source: SourceId, token: InputToken) -> Result<()> {
        Self::finish(self, source, token)
    }
    fn fail(&mut self, source: SourceId, token: InputToken, failure: SourceFailure) -> Result<()> {
        Self::fail(self, source, token, failure)
    }
}

impl ContainerReader for Reader {
    type Packet = Packet;
    type Track = Track;
    type Other = ReaderEvent;

    fn reset(&mut self) -> Result<InputRequest> {
        Self::reset(self)
    }
    fn step(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<ReaderStep<Self>> {
        Self::step(self, work, cancel)
    }
    fn request_seek(&mut self, request: SeekRequest) -> Result<InputRequest> {
        Self::request_seek(self, request)
    }
    fn track_count(&self) -> usize {
        self.run.tracks.len()
    }
    fn track(&self, index: usize) -> Option<&Track> {
        self.run.tracks.as_slice().get(index)
    }
    fn capabilities(&self) -> SourceCapabilities {
        self.run.caps
    }
}
