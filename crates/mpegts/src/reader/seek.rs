//! Bounded source seeks in the exact presentation clock.
mod dts_hd;
mod latm;
mod physical;
mod retained;

use super::{AccessUnit, MpegAudioFrame, Packet, PacketTracks, Reader, ReaderEvent, Shared};
use crate::reader::ObservationKind;
use crate::stream::TraceEvent;
use crate::{SourceEpochs, clock::SourceTimePolicy};
use retained::{Retain, RetainedOutput};
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::container::{
    CodecId, Event, PacketInfo, ReaderStep, SeekMethod, SeekPolicy, SeekReceipt, SeekRequest,
    TrackId, TrackInfo,
};
use triergon_core::{
    Budget, BudgetVec, Charged, Error, InputRequest, Result, SourceCapabilities, SourceId,
    SourceLocation, Step, Time, WorkBudget,
};
use triergon_framing::{
    dts,
    mpeg_audio::{MpegLayer, MpegVersion},
};

/// A length-known, seekable part of the original contiguous transport stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeekEntity {
    /// The source entity this part is read from.
    pub source: SourceId,
    /// Known byte length of this entity, used to bound reads and the combined scan.
    pub length: u64,
}

/// Source scope and optional landing index for a seek.
#[derive(Clone, Copy, Debug, Default)]
pub struct SeekOptions<'a> {
    /// The clock and configuration epoch of eligible units. Without a pair the scan
    /// refuses a change of either epoch.
    pub epochs: Option<SourceEpochs>,
    /// Consecutive parts of one logical stream, in source order. Without a plan the
    /// seek stays in the current entity.
    pub entities: Option<&'a [SeekEntity]>,
    /// Maximum distinct landing times cached for later seeks of the same track and
    /// scope. The seek still completes if the optional index cannot be retained.
    pub index_entries: Option<NonZeroUsize>,
}

impl SeekEntity {
    pub(super) const fn capabilities(self) -> SourceCapabilities {
        SourceCapabilities {
            length: Some(self.length),
            random_access: true,
        }
    }
}

pub(super) struct EntityPlan {
    entries: BudgetVec<SeekEntity>,
    total: u64,
    next: usize,
}

impl EntityPlan {
    fn new(
        pool: &Budget,
        entities: &[SeekEntity],
        maximum_bytes: Option<NonZeroU64>,
    ) -> Result<Charged<Box<Self>>> {
        if entities.is_empty() || entities.len() > 4096 {
            return Err(Error::Policy("MPEG-TS seek entity count"));
        }
        let mut total = 0_u64;
        for (i, entity) in entities.iter().enumerate() {
            if entity.length == 0 || (i != 0 && entity.source == entities[i - 1].source) {
                return Err(Error::Invalid("MPEG-TS seek entity layout"));
            }
            total = total.checked_add(entity.length).ok_or(Error::Overflow)?;
        }
        if maximum_bytes.is_none_or(|maximum| total > maximum.get()) {
            return Err(Error::Policy("MPEG-TS seek scan bytes"));
        }
        let mut entries = BudgetVec::new(pool);
        entries.try_extend_from_slice(entities)?;
        Charged::boxed(
            pool,
            Self {
                entries,
                total,
                next: 1,
            },
        )
    }

    pub(super) fn entries_bytes(&self) -> Result<usize> {
        self.entries
            .capacity()
            .checked_mul(size_of::<SeekEntity>())
            .ok_or(Error::Overflow)
    }

    fn same_source(&self, other: &Self) -> bool {
        self.entries.as_slice() == other.entries.as_slice()
    }

    fn first(&self) -> (SourceId, SourceCapabilities) {
        let first = self.entries.as_slice()[0];
        (first.source, first.capabilities())
    }

    pub(super) fn next(&self) -> Option<SeekEntity> {
        self.entries.as_slice().get(self.next).copied()
    }

    pub(super) fn advance(&mut self) {
        self.next += 1;
    }
}

#[derive(Clone, Copy)]
struct Landing {
    time: Time,
    offset: u64,
    epochs: SourceEpochs,
    byte_run: u64,
    pes_offset: u64,
}

#[derive(Default)]
struct Scan {
    landing: Option<Landing>,
    epochs: Option<SourceEpochs>,
    previous: Option<i128>,
    index: Option<IndexBuilder>,
    probing: Option<Probing>,
}

pub(super) struct SeekIndex {
    track: TrackId,
    epochs: Option<SourceEpochs>,
    points: BudgetVec<Landing>,
    physical: Option<Shared<physical::Index>>,
}

impl SeekIndex {
    fn previous(&self, target: Time) -> Result<Landing> {
        let points = self.points.as_slice();
        let after = points.partition_point(|point| point.time <= target);
        points[..after].last().copied().ok_or(Error::Unsupported(
            "MPEG-TS seek index has no point at or before the target",
        ))
    }
}

struct IndexBuilder {
    points: BudgetVec<Landing>,
    maximum: usize,
    physical: Option<Charged<Box<physical::Capture>>>,
}

impl IndexBuilder {
    fn packet(&mut self, packet: &Packet) {
        if let Some(capture) = &mut self.physical {
            capture.packet(packet);
            if !capture.usable() {
                self.physical = None;
            }
        }
    }

    fn other(&mut self, event: &ReaderEvent) {
        if let Some(capture) = &mut self.physical {
            capture.other(event);
            if !capture.usable() {
                self.physical = None;
            }
        }
    }

    fn record(&mut self, point: Landing) -> bool {
        if let Some(last) = self.points.as_mut_slice().last_mut() {
            match point.time.cmp(&last.time) {
                std::cmp::Ordering::Less => return false,
                std::cmp::Ordering::Equal => {
                    *last = point;
                    return true;
                }
                std::cmp::Ordering::Greater => (),
            }
        }
        self.points.len() < self.maximum && self.points.try_push(point).is_ok()
    }
}

enum Phase {
    Scan(Scan),
    Replay {
        landing: Landing,
        scanned_bytes: Option<u64>,
        skipped: bool,
        probing: Option<Probing>,
    },
    Deliver(Packet),
    Retained {
        output: RetainedOutput,
        end: SourceLocation,
    },
}

pub(super) struct Seeking {
    request: SeekRequest,
    selected_epochs: Option<SourceEpochs>,
    phase: Phase,
    retain: Option<Retain>,
    full_scan: bool,
    direct: Option<physical::Direct>,
}

struct Probing {
    packet: Packet,
    probe: SeekProbe,
    check: ProbeCheck,
}

enum ProbePoll {
    Empty,
    Yield,
    Ready(Probing),
}

fn poll_probe(
    pending: &mut Option<Probing>,
    work: &mut WorkBudget,
    replay: bool,
) -> Result<ProbePoll> {
    let Some(probing) = pending.as_mut() else {
        return Ok(ProbePoll::Empty);
    };
    match &mut probing.check {
        ProbeCheck::Complete => {}
        ProbeCheck::Latm(probe) => {
            let AccessUnit::Loas(frame) = probing.packet.access_unit() else {
                return Err(Error::SourceMismatch);
            };
            let Some(valid) = probe.step(frame.multiplex_element(), work) else {
                return Ok(ProbePoll::Yield);
            };
            probing.probe.random_access = valid;
        }
        ProbeCheck::Xll(header) => {
            let checked = header
                .step(probing.packet.bytes().as_ref(), work)
                .map_err(|error| if replay { Error::SourceMismatch } else { error })?;
            if !checked {
                return Ok(ProbePoll::Yield);
            }
        }
    }
    Ok(pending.take().map_or(ProbePoll::Empty, ProbePoll::Ready))
}

/// An entry whose complete envelope still needs validation.
enum ProbeCheck {
    Complete,
    Xll(dts_hd::XllEntryProbe),
    Latm(latm::EntryProbe),
}

#[derive(Clone, Copy)]
pub(super) enum PictureDelivery {
    Full,
    Scan,
    Discard,
    Landing {
        offset: u64,
        byte_run: u64,
        publish_headers: bool,
    },
}

pub(super) struct SeekProbe {
    pub offset: u64,
    pub epochs: SourceEpochs,
    pub byte_run: u64,
    pub pes_offset: u64,
    pub ticks: Option<i128>,
    pub time: Option<Time>,
    pub random_access: bool,
    pub has_vcl: bool,
}

/// A picture or access unit observed for the landing after the seek has landed.
const PROBE_AFTER_LANDING: &str = "MPEG-TS seek probe after landing";

fn seekable_audio(codec: CodecId) -> bool {
    matches!(
        codec,
        CodecId::Aac
            | CodecId::AacLatm
            | CodecId::Ac3
            | CodecId::Eac3
            | CodecId::MpegAudio
            | CodecId::Dts
    )
}

// MPEG Layer III side information begins with the reservoir back-pointer
// (RFC 5219 §3). An entry point can use only bits available from its own frame.
fn mpeg_audio_entry(frame: &MpegAudioFrame) -> Result<bool> {
    let header = frame.header();
    if header.layer != MpegLayer::III {
        return Ok(true);
    }
    let mpeg1 = header.version == MpegVersion::Mpeg1;
    let side_bytes = header.side_info_bytes();
    let offset = if header.crc { 6 } else { 4 };
    let side = frame
        .bytes()
        .as_ref()
        .get(offset..offset + side_bytes)
        .ok_or(Error::Invalid("MPEG Layer III side information"))?;
    Ok(side[0] == 0 && (!mpeg1 || side[1] & 0x80 == 0))
}

fn packet_probe(packet: Packet, check_latm: impl FnOnce(Time) -> bool) -> Result<Probing> {
    let clock = packet.clock();
    let time = clock.and_then(|clock| clock.pts.exact());
    let mut check = ProbeCheck::Complete;
    let (offset, random_access) = match packet.access_unit() {
        AccessUnit::Video(unit) => (unit.range.start, unit.random_access),
        AccessUnit::Adts(frame) => (frame.source().offset, time.is_some()),
        AccessUnit::Loas(frame) => {
            // An unindexed scan still observes clocks and delivers the suffix.
            // An envelope after its target cannot supply a landing.
            if time.is_some_and(check_latm)
                && let Some(probe) = latm::EntryProbe::new(frame.multiplex_element())
            {
                check = ProbeCheck::Latm(probe);
            }
            (
                frame.elementary_range().start,
                matches!(check, ProbeCheck::Latm(_)),
            )
        }
        // E-AC-3 access units begin with the independent syncframe and
        // include its associated dependent substreams (A/52 Annex E §2.3.1).
        AccessUnit::Ac3(frame) => (frame.facts().offset, time.is_some()),
        AccessUnit::MpegAudio(frame) => (
            frame.elementary_range().start,
            time.is_some() && mpeg_audio_entry(frame)?,
        ),
        AccessUnit::Dts(frame) => {
            let header = dts::probe_core_header(frame.bytes().as_ref())?;
            if header.frame_bytes != frame.bytes().len() {
                let descriptor = packet.track_info().stream().dvb_dts_hd()?;
                if !descriptor.is_some_and(|descriptor| {
                    descriptor.extensions[0].is_some_and(|extension| {
                        extension
                            .assets()
                            .next()
                            .is_some_and(|asset| asset.construction == 14)
                    })
                }) {
                    return Err(Error::Unsupported("MPEG-TS DTS-HD seek"));
                }
                if let Some(header) = dts_hd::entry(&packet)? {
                    check = ProbeCheck::Xll(header);
                }
            }
            // DTS TS 102 114 §5.4.2, HFLAG signals prior predictor history.
            (
                frame.elementary_range().start,
                time.is_some()
                    && header.history == 0
                    && (header.frame_bytes == frame.bytes().len()
                        || matches!(check, ProbeCheck::Xll(_))),
            )
        }
        AccessUnit::DtsExtension(frame) => {
            if let Some(header) = dts_hd::entry(&packet)? {
                check = ProbeCheck::Xll(header);
            }
            (
                frame.elementary_range().start,
                time.is_some() && matches!(check, ProbeCheck::Xll(_)),
            )
        }
        AccessUnit::AdtsFragment(fragment) => (fragment.source().offset, false),
        _ => {
            return Err(Error::Unsupported(
                "MPEG-TS seek requires a supported video or audio track",
            ));
        }
    };
    let pes = packet.sources()[0].pes.pes();
    let probe = SeekProbe {
        offset,
        epochs: packet.epochs(),
        byte_run: pes.byte_run_epoch,
        pes_offset: pes.elementary_offset,
        ticks: clock.and_then(|clock| clock.pts.ticks90),
        time,
        random_access,
        has_vcl: true,
    };
    Ok(Probing {
        packet,
        probe,
        check,
    })
}

impl Seeking {
    pub(super) fn scan_track(&self) -> Option<TrackId> {
        matches!(self.phase, Phase::Scan(_)).then_some(self.request.track)
    }

    pub(super) fn publishes_source(&self, event: super::SourceEventView<'_>) -> bool {
        use super::SourceEventView::{Other, Pat, ProgramMap};
        matches!(self.phase, Phase::Replay { .. })
            && (matches!(event, Pat(_) | ProgramMap { .. })
                || (self.selected_epochs.is_some()
                    && matches!(
                        event,
                        Other(TraceEvent::Timeline { .. } | TraceEvent::Discontinuity { .. })
                    )))
    }

    pub(super) fn picture_delivery(&self, track: TrackId) -> PictureDelivery {
        match self.phase {
            Phase::Scan(ref scan)
                if self.full_scan
                    || scan
                        .index
                        .as_ref()
                        .is_some_and(|index| index.physical.is_some()) =>
            {
                PictureDelivery::Full
            }
            Phase::Scan(_) => PictureDelivery::Scan,
            Phase::Replay { landing, .. } if track == self.request.track => {
                PictureDelivery::Landing {
                    offset: landing.offset,
                    byte_run: landing.byte_run,
                    publish_headers: self.selected_epochs.is_some(),
                }
            }
            Phase::Replay { .. } => PictureDelivery::Discard,
            Phase::Deliver(_) | Phase::Retained { .. } => PictureDelivery::Full,
        }
    }
}

impl Scan {
    fn finish_index(
        &mut self,
        pool: &Budget,
        track: TrackId,
        epochs: Option<SourceEpochs>,
    ) -> Option<Shared<SeekIndex>> {
        let index = self.index.take()?;
        let charge = Shared::<SeekIndex>::reserve(pool).ok()?;
        Some(Shared::new(
            SeekIndex {
                track,
                epochs,
                points: index.points,
                physical: index
                    .physical
                    .and_then(|capture| physical::Capture::finish(capture, pool)),
            },
            charge,
        ))
    }

    fn observe(
        &mut self,
        probe: SeekProbe,
        target: Time,
        policy: SourceTimePolicy,
        selected_epochs: Option<SourceEpochs>,
    ) -> Result<bool> {
        let SeekProbe {
            offset,
            epochs,
            byte_run,
            pes_offset,
            ticks,
            time,
            random_access,
            ..
        } = probe;
        if selected_epochs.is_some_and(|selected| selected != epochs) {
            return Ok(false);
        }
        if *self.epochs.get_or_insert(epochs) != epochs {
            return Err(Error::Unsupported("MPEG-TS seek across source epochs"));
        }
        if let Some(ticks) = ticks
            && let Some(previous) = self.previous.replace(ticks)
            && policy == SourceTimePolicy::RelativeEpochZero
            && ticks.abs_diff(previous) >= (crate::clock::PERIOD90 / 2) as u128
        {
            return Err(Error::Unsupported(
                "MPEG-TS seek across an ambiguous clock wrap",
            ));
        }
        if random_access {
            let time = time.ok_or(Error::Unsupported(
                "MPEG-TS seek point without a resolved PTS",
            ))?;
            let point = Landing {
                time,
                offset,
                epochs,
                byte_run,
                pes_offset,
            };
            if let Some(index) = &mut self.index
                && !index.record(point)
            {
                self.index = None;
            }
            if time <= target && self.landing.is_none_or(|old| time >= old.time) {
                self.landing = Some(point);
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn seek_result(
    request: SeekRequest,
    landing: Landing,
    scanned_bytes: Option<u64>,
    skipped: bool,
) -> SeekReceipt {
    SeekReceipt {
        requested: request.target,
        landing: landing.time,
        discard_until: match request.policy {
            SeekPolicy::PreviousRandomAccess => landing.time,
            SeekPolicy::PlaybackPreroll => request.target,
        },
        method: if scanned_bytes.is_some() {
            SeekMethod::BoundedScan
        } else {
            SeekMethod::Index
        },
        scanned_bytes: scanned_bytes.unwrap_or(0),
        replays_from_start: !skipped,
    }
}

impl Reader {
    pub(super) fn observe_seek_picture(&mut self, picture: SeekProbe) -> Result<()> {
        if !picture.has_vcl {
            return Ok(());
        }
        let seek = &mut self.run.seek.as_mut_slice()[0];
        match &mut seek.phase {
            Phase::Scan(scan) => scan
                .observe(
                    picture,
                    seek.request.target,
                    self.session.limits.time_policy,
                    seek.selected_epochs,
                )
                .map(|_| ()),
            Phase::Replay { skipped, .. } => {
                *skipped = true;
                Ok(())
            }
            Phase::Deliver(_) | Phase::Retained { .. } => {
                // Returning seek refusals inline measured +0.41% with index observation inlined.
                crate::refuse(Error::Internal(PROBE_AFTER_LANDING))
            }
        }
    }

    /// Seek a selected AVC, HEVC, AAC-LC in ADTS or LOAS, AC-3, E-AC-3, MPEG audio,
    /// DTS core or self-contained lossless-only DTS-HD XLL
    /// track in one length-known, seekable entity. The reader lands on the last coded
    /// random-access picture or complete audio frame carrying the greatest
    /// resolved PTS at or before the target. It delivers original transport,
    /// clocks and PES provenance, including untimed frames after the landing.
    /// Short single-track suffixes can be retained as the reader scans.
    /// The caller supplies any decoder configuration needed at the landing.
    /// Requests from a previously continued entity or with unresolved clock
    /// epochs are refused. A completed index for the same track skips the
    /// landing scan. Verified in-band Layer I/II checkpoints can also skip
    /// prefix reads; other indexed landings reconstruct state by replay.
    /// DTS-HD entries require one extension-zero asset with its own static setup,
    /// XLL sync at offset zero, no smoothing buffer or decoding delay, and a complete
    /// XLL frame with a valid common-header CRC. Other DTS-HD recovery layouts are refused.
    #[cold]
    pub fn request_seek(&mut self, request: SeekRequest) -> Result<InputRequest> {
        self.begin_seek(request, None, None, None)
    }

    /// Seek within the scope set by `options`.
    ///
    /// The reader requests each length-known entity in source order. Index reuse
    /// requires the same track, epoch pair, source IDs, lengths and ordering. Buffers
    /// and source bytes must stay stable across scanning, replay and index reuse.
    ///
    /// Fails as [`Self::request_seek`] does. An empty or repeated adjacent entity,
    /// an invalid byte extent or an unresolved epoch also fails.
    #[inline(always)]
    pub fn request_seek_with_options(
        &mut self,
        request: SeekRequest,
        options: SeekOptions<'_>,
    ) -> Result<InputRequest> {
        let plan = if let Some(entities) = options.entities {
            self.healthy()?;
            Some(EntityPlan::new(
                &self.session.pool,
                entities,
                self.session.limits.maximum_seek_scan_bytes,
            )?)
        } else {
            None
        };
        self.begin_seek(
            request,
            options.index_entries.map(NonZeroUsize::get),
            plan,
            options.epochs,
        )
    }

    fn validate_seek(
        &self,
        track: TrackId,
        entities: Option<&EntityPlan>,
        selected_epochs: Option<SourceEpochs>,
    ) -> Result<u64> {
        self.healthy()?;
        let length = if let Some(plan) = entities {
            plan.total
        } else {
            self.run
                .caps
                .length
                .filter(|_| {
                    self.run.caps.random_access
                        && !self.run.continued_entity
                        && self.run.seek_entities.is_none()
                })
                .ok_or(Error::Unsupported(
                    "MPEG-TS seek needs one length-known seekable entity",
                ))?
        };
        if self
            .session
            .limits
            .maximum_seek_scan_bytes
            .is_none_or(|maximum| length > maximum.get())
        {
            return Err(Error::Policy("MPEG-TS seek scan bytes"));
        }
        if self.session.limits.time_policy == SourceTimePolicy::Unanchored {
            return Err(Error::Unsupported("MPEG-TS seek needs a resolved clock"));
        }
        let pid = u16::try_from(track.0)
            .ok()
            .filter(|pid| {
                crate::transport::pid::ELEMENTARY.contains(pid) && self.selected_track(*pid)
            })
            .ok_or(Error::Invalid("MPEG-TS seek track is not selected"))?;
        if selected_epochs.is_none()
            && entities.is_none()
            && let Some(track) = self.tracks().iter().find(|track| track.stream().pid == pid)
            && !matches!(track.codec(), CodecId::H264 | CodecId::Hevc)
            && !seekable_audio(track.codec())
        {
            return Err(Error::Unsupported(
                "MPEG-TS seek requires a supported video or audio track",
            ));
        }
        Ok(length)
    }

    // Outlining the options wrapper added 12–13 instructions per seek comparison.
    #[inline(never)]
    fn begin_seek(
        &mut self,
        request: SeekRequest,
        index_entries: Option<usize>,
        entities: Option<Charged<Box<EntityPlan>>>,
        selected_epochs: Option<SourceEpochs>,
    ) -> Result<InputRequest> {
        let length = self.validate_seek(
            request.track,
            entities.as_deref().map(Box::as_ref),
            selected_epochs,
        )?;
        let mut seek = BudgetVec::new(&self.session.pool);
        seek.try_reserve_exact(1)?;
        let index = self
            .run
            .seek_index
            .as_ref()
            .filter(|index| {
                index.epochs == selected_epochs
                    && index_entries.is_none()
                    && index.track == request.track
                    && match (entities.as_deref(), self.run.seek_entities.as_deref()) {
                        (None, None) => true,
                        (Some(next), Some(previous)) => next.same_source(previous),
                        _ => false,
                    }
            })
            .cloned();
        let (mut phase, retain) = if let Some(index) = &index {
            (
                Phase::Replay {
                    landing: index.previous(request.target)?,
                    scanned_bytes: None,
                    skipped: false,
                    probing: None,
                },
                None,
            )
        } else {
            let single_track = matches!(&self.session.packet_tracks, PacketTracks::Selected(pids) if pids.len() == 1);
            // An indexed scan retains landing points. Replay can then stream
            // the suffix without keeping both the index and the output packets.
            let retain = (selected_epochs.is_none()
                && index_entries.is_none()
                && length <= 256 * 1024
                && single_track)
                .then(|| Retain::new(&self.session.pool));
            (
                Phase::Scan(Scan {
                    index: index_entries.map(|maximum| IndexBuilder {
                        points: BudgetVec::new(&self.session.pool),
                        maximum,
                        physical: (selected_epochs.is_none() && entities.is_none())
                            .then(|| {
                                physical::Capture::new(
                                    &self.session.pool,
                                    self.run.source,
                                    length,
                                    maximum,
                                )
                                .ok()
                            })
                            .flatten(),
                    }),
                    ..Scan::default()
                }),
                retain,
            )
        };
        let direct = match (&phase, &index) {
            (Phase::Replay { landing, .. }, Some(index)) => physical::Direct::new(
                index.physical.as_ref(),
                *landing,
                self.run.source,
                self.run.caps,
            ),
            _ => None,
        };
        if direct.is_some()
            && let Phase::Replay {
                landing, skipped, ..
            } = &mut phase
        {
            *skipped = landing.offset != 0;
        }
        seek.try_push(Seeking {
            request,
            selected_epochs,
            phase,
            full_scan: retain.is_some(),
            retain,
            direct,
        })
        .map_err(|rejected| rejected.error)?;
        let mut input = if let Some(plan) = &entities {
            let (source, caps) = plan.first();
            let next = self.session.open(source, caps)?;
            let input = next.request()?;
            self.run = next;
            input
        } else {
            self.reset()?
        };
        self.run.seek_entities = entities;
        self.run.seek_index = index;
        self.run.seek = seek;
        if let Some(offset) = self.run.seek.as_slice()[0]
            .direct
            .as_ref()
            .map(physical::Direct::offset)
        {
            input = self.input_mut()?.request_range(offset)?;
        }
        Ok(input)
    }

    #[cold]
    #[inline(never)]
    pub(super) fn advance_seek(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ReaderStep<Self>> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if work.remaining() == 0 {
                return Ok(Step::Yield);
            }
            let seek = &mut self.run.seek.as_mut_slice()[0];
            let request = seek.request;
            match &mut seek.phase {
                Phase::Scan(scan) => match poll_probe(&mut scan.probing, work, false)? {
                    ProbePoll::Empty => {}
                    ProbePoll::Yield => return Ok(Step::Yield),
                    ProbePoll::Ready(Probing { packet, probe, .. }) => {
                        let better = scan.observe(
                            probe,
                            request.target,
                            self.session.limits.time_policy,
                            seek.selected_epochs,
                        )?;
                        if let Some(retain) = &mut seek.retain
                            && !retain.packet(packet, better)
                        {
                            seek.retain = None;
                        }
                        continue;
                    }
                },
                Phase::Replay {
                    landing,
                    scanned_bytes,
                    skipped,
                    probing,
                } => match poll_probe(probing, work, true)? {
                    ProbePoll::Empty => {}
                    ProbePoll::Yield => return Ok(Step::Yield),
                    ProbePoll::Ready(Probing { packet, probe, .. }) => {
                        if !probe.random_access || probe.time != Some(landing.time) {
                            return Err(Error::SourceMismatch);
                        }
                        let result = seek_result(request, *landing, *scanned_bytes, *skipped);
                        seek.phase = Phase::Deliver(packet);
                        seek.direct = None;
                        return Ok(Step::Ready(Event::Seek(result)));
                    }
                },
                Phase::Deliver(_) | Phase::Retained { .. } => {}
            }
            if let Phase::Retained { output, end } = &mut seek.phase {
                work.try_charge(1);
                if let Some(event) = output.next(&mut self.run.tracks) {
                    return Ok(Step::Ready(event));
                }
                let end = *end;
                self.run.seek = BudgetVec::new(&self.session.pool);
                return Ok(Step::End(end));
            }
            if matches!(seek.phase, Phase::Deliver(_)) {
                work.try_charge(1);
                let delivered = self.run.seek.pop();
                self.run.seek = BudgetVec::new(&self.session.pool);
                let Some(Seeking {
                    phase: Phase::Deliver(packet),
                    ..
                }) = delivered
                else {
                    return Err(Error::Internal("MPEG-TS seek delivery"));
                };
                return Ok(Step::Ready(Event::Packet(packet)));
            }
            let capturing = matches!(&seek.phase, Phase::Scan(scan)
                if scan.index.as_ref().is_some_and(|index| index.physical.is_some()));
            let step = if seek.retain.is_some() || capturing || seek.direct.is_some() {
                self.advance::<false, false>(work, cancel, |_| ())
            } else {
                self.advance::<true, true>(work, cancel, |_| ())
            };
            let seek = &mut self.run.seek.as_mut_slice()[0];
            if matches!(
                step,
                Ok(Step::Backpressure(_)) | Err(Error::Backpressure { .. })
            ) {
                if seek.direct.is_some() {
                    // The checkpoint is optional storage. If it prevents the
                    // restart from progressing, release it and replay normally.
                    let mut seeking =
                        std::mem::replace(&mut self.run.seek, BudgetVec::new(&self.session.pool));
                    seeking.as_mut_slice()[0].direct = None;
                    if let Phase::Replay { skipped, .. } = &mut seeking.as_mut_slice()[0].phase {
                        *skipped = false;
                    }
                    let input = self.reset()?;
                    self.run.seek = seeking;
                    return Ok(Step::NeedInput(input));
                }
                let dropped_index = if let Phase::Scan(scan) = &mut seek.phase {
                    scan.index.take().is_some()
                } else {
                    self.run.seek_index.take().is_some()
                };
                if dropped_index || seek.retain.take().is_some() {
                    self.run.storage = None;
                    continue;
                }
            }
            let mut step = step?;
            if let Some(mut direct) = self.run.seek.as_mut_slice()[0].direct.take() {
                let result = direct.observe(self, &mut step);
                self.run.seek.as_mut_slice()[0].direct = Some(direct);
                result?;
            }
            let seek = &mut self.run.seek.as_mut_slice()[0];
            match (&mut seek.phase, step) {
                (Phase::Scan(scan), Step::Ready(Event::Packet(packet))) => {
                    if packet.track() == request.track
                        && seek
                            .selected_epochs
                            .is_none_or(|epochs| epochs == packet.epochs())
                    {
                        if let Some(index) = &mut scan.index {
                            index.packet(&packet);
                        }
                        scan.probing = Some(packet_probe(packet, |time| {
                            scan.index.is_some() || time <= request.target
                        })?);
                    }
                }
                (Phase::Scan(scan), Step::Ready(Event::Other(event))) => {
                    if let Some(index) = &mut scan.index {
                        index.other(&event);
                    }
                    if let Some(retain) = &mut seek.retain
                        && !retain.other(event, !self.run.tracks.is_empty())
                    {
                        seek.retain = None;
                    }
                }
                (Phase::Scan(scan), Step::End(end)) => {
                    let landing = scan.landing.ok_or_else(|| {
                        if seek.selected_epochs.is_some() {
                            return Error::Unsupported(
                                "MPEG-TS selected epoch has no eligible access unit at or before the target",
                            );
                        }
                        let audio = self.run.tracks.as_slice().iter().any(|track| {
                            track.id() == request.track && seekable_audio(track.codec())
                        });
                        Error::Unsupported(if audio {
                            "MPEG-TS has no timestamped audio frame at or before the target"
                        } else {
                            "MPEG-TS has no random-access picture at or before the target"
                        })
                    })?;
                    if let Some(retain) = seek.retain.take() {
                        self.run.seek_index = scan.finish_index(
                            &self.session.pool,
                            request.track,
                            seek.selected_epochs,
                        );
                        let scanned = self
                            .run
                            .seek_entities
                            .as_deref()
                            .map_or(end.offset, |plan| plan.total);
                        let result = seek_result(request, landing, Some(scanned), retain.skipped);
                        let tracks = std::mem::replace(
                            &mut self.run.tracks,
                            BudgetVec::new(&self.session.pool),
                        );
                        seek.phase = Phase::Retained {
                            output: retain.finish(result, tracks),
                            end,
                        };
                        continue;
                    }
                    let (source, caps) = self
                        .run
                        .seek_entities
                        .as_deref()
                        .map_or((self.run.source, self.run.caps), |plan| plan.first());
                    let mut replay = match self.session.open(source, caps) {
                        Err(Error::Backpressure { .. }) if scan.index.take().is_some() => {
                            continue;
                        }
                        replay => replay?,
                    };
                    replay.seek_index =
                        scan.finish_index(&self.session.pool, request.track, seek.selected_epochs);
                    let direct = replay.seek_index.as_ref().and_then(|index| {
                        physical::Direct::new(index.physical.as_ref(), landing, source, caps)
                    });
                    let input = if let Some(direct) = &direct {
                        replay.input_mut()?.request_range(direct.offset())?
                    } else {
                        replay.request()?
                    };
                    let scanned = if let Some(mut plan) = self.run.seek_entities.take() {
                        plan.next = 1;
                        let total = plan.total;
                        replay.seek_entities = Some(plan);
                        total
                    } else {
                        end.offset
                    };
                    self.run.seek.as_mut_slice()[0].phase = Phase::Replay {
                        landing,
                        scanned_bytes: Some(scanned),
                        skipped: direct.is_some() && landing.offset != 0,
                        probing: None,
                    };
                    self.run.seek.as_mut_slice()[0].direct = direct;
                    std::mem::swap(&mut replay.seek, &mut self.run.seek);
                    self.run = replay;
                    return Ok(Step::NeedInput(input));
                }
                (
                    Phase::Replay {
                        landing,
                        skipped,
                        probing,
                        ..
                    },
                    Step::Ready(Event::Packet(packet)),
                ) => {
                    let pes = packet.sources()[0].pes.pes();
                    if packet.track() != request.track
                        || packet.elementary_range().start != landing.offset
                        || packet.epochs() != landing.epochs
                        || pes.byte_run_epoch != landing.byte_run
                        || pes.elementary_offset != landing.pes_offset
                    {
                        *skipped = true;
                        continue;
                    }
                    if seek
                        .direct
                        .as_ref()
                        .is_some_and(|direct| !direct.verified())
                    {
                        return Err(Error::SourceMismatch);
                    }
                    *probing =
                        Some(packet_probe(packet, |_| true).map_err(|_| Error::SourceMismatch)?);
                }
                (Phase::Replay { .. }, Step::Ready(Event::Other(event))) => {
                    if matches!(&event, ReaderEvent::Source(source)
                        if seek.publishes_source(source.event()))
                        || matches!(&event, ReaderEvent::FramedObservation { kind: ObservationKind::VideoHeaders, source: packet }
                            if packet.track() == request.track
                                && seek.selected_epochs == Some(packet.epochs()))
                    {
                        return Ok(Step::Ready(Event::Other(event)));
                    }
                }
                (Phase::Replay { .. }, Step::End(_)) => return Err(Error::SourceMismatch),
                (_, progress @ (Step::NeedInput(_) | Step::Yield | Step::Backpressure(_))) => {
                    return Ok(progress);
                }
                // Delivery and retained output return before the reader steps, and the
                // reader's own steps carry no seek receipt.
                // Returning seek refusals inline measured +0.41% with index observation inlined.
                _ => return crate::refuse(Error::Internal("MPEG-TS reader step during seek")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PacketFormat, ReaderConfig};
    use triergon_core::{Bytes, InputWindow};

    #[test]
    fn cached_landing_index_releases_storage_after_the_seek() {
        let bytes = include_bytes!("../../tests/data/ts188-basic.ts");
        let pool = Budget::new(1 << 20).unwrap();
        let source = SourceId(1);
        let caps = SourceCapabilities {
            length: Some(bytes.len() as u64),
            random_access: true,
        };
        let mut reader = Reader::new(
            &pool,
            source,
            caps,
            ReaderConfig {
                format: PacketFormat::Ts188,
                ..ReaderConfig::default()
            },
            4096,
        )
        .unwrap();
        let request = reader.request().unwrap();
        reader
            .provide(
                &InputWindow::new(
                    source,
                    request.token,
                    0,
                    Bytes::copy_from_slice(&pool, bytes).unwrap(),
                )
                .unwrap(),
            )
            .unwrap();
        let mut points = BudgetVec::new(&pool);
        points.try_reserve_exact(64).unwrap();
        let charge = Shared::<SeekIndex>::reserve(&pool).unwrap();
        reader.run.seek_index = Some(Shared::new(
            SeekIndex {
                track: TrackId(256),
                epochs: None,
                points,
                physical: None,
            },
            charge,
        ));
        let occupied = pool.reserve(pool.limit() - pool.used()).unwrap();
        let cancel = AtomicBool::new(false);
        for _ in 0..32 {
            reader.step(&mut WorkBudget::new(4096), &cancel).unwrap();
            if reader.run.seek_index.is_none() {
                drop(occupied);
                assert!(reader.healthy().is_ok());
                return;
            }
        }
        panic!("transport pressure did not release the inactive index");
    }
}
