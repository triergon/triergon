//! The MP4 engine: indexed rows, buffered samples, the demux view and the
//! forward continuation of a progressive source.

pub(crate) mod demux_replay;
pub(crate) mod progressive;

use crate::engine::mp4::demux_replay::{DemuxReplay, DemuxReplayStep};
use crate::event::{
    EngineStep, Event, Mp4EmptyPacket, Mp4Event, Mp4MissingSample, Mp4Packet, Mp4ShortPacket,
};
use crate::{
    MAXIMUM_TRACKS, Result, SeekIntent, TrackKey,
    mp4::open::PendingMedia,
    mp4::plan::{Mp4Configuration, PreparedMp4, SourceRow},
};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Error, InputCursor, Step, WorkBudget};
use triergon_isobmff::{
    CursorStatus,
    compat::mov::{
        front::FrontReadBoundary,
        packets::{PacketCursor, PacketOccurrence},
        recovery::{RecoverySampleExtent, RecoverySampleRead},
    },
    payload::{SampleReader, SourcePacket},
};
#[derive(Clone, Copy, Debug)]
pub(crate) struct CachedDescription {
    pub(crate) track: u32,
    pub(crate) description: u32,
    pub(crate) revision: u64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Mp4SyncLanding {
    pub(crate) first_row: usize,
    pub(crate) sync_row: usize,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Mp4RangeLanding<'a> {
    Source(Mp4SyncLanding),
    Demux(&'a DemuxReplay),
    DemuxCursor(u64),
}

/// How an MP4 engine chooses its rows after a seek.
#[expect(
    clippy::large_enum_variant,
    reason = "the replay is polled in place per packet; a box would add a load to each"
)]
#[derive(Debug)]
pub(crate) enum SeekReplay {
    /// In plan order.
    Forward,
    /// After a sync-sample seek: rows of the video track `video` (a `track_ID`)
    /// before row `sync` are skipped.
    SkipVideoUntil { video: u32, sync: usize },
    /// After a demux-view seek: in the order the replay yields.
    DemuxOrder(DemuxReplay),
}

/// The MP4 demuxer over one plan: the engine of [`Engine::Mp4`](crate::Engine::Mp4).
#[derive(Debug)]
// Fields in the order the compiler chose for them, held by `repr(C)`.
#[cfg_attr(target_pointer_width = "64", repr(C))]
pub struct Mp4Engine {
    pub(crate) plan: PreparedMp4,
    /// The sample being read, as `(track index, reader)`.
    pub(crate) packet: Option<(usize, SampleReader)>,
    /// The forward continuation of a progressive source, if it is one.
    pub(crate) progressive: Option<progressive::ProgressiveState>,
    /// The front read boundary, once a packet reached it.
    front_boundary: Option<FrontReadBoundary>,
    pub(crate) configs: [Option<CachedDescription>; MAXIMUM_TRACKS],
    pub(crate) seek: SeekReplay,
    pub(crate) input: InputCursor,
    /// The media a demux-order replay serves from memory, until it is read.
    media_cache_fill: Option<PendingMedia>,
    /// The empty packet still to deliver at the boundary and how many times.
    empty_run: Option<(Mp4EmptyPacket, u32)>,
    pub(crate) row: usize,
    pub(crate) revision: u64,
    maximum_packet: usize,
    /// Whether the demux view ended at a short or missing sample.
    ended_short: bool,
}

#[cfg(target_arch = "aarch64")]
const _: () = assert!(size_of::<Mp4Engine>() <= 7_344);
#[cfg(all(target_arch = "arm", target_os = "linux"))]
const _: () = assert!(size_of::<Mp4Engine>() <= 5_768);

impl Mp4Engine {
    /// An engine over `plan`, which must have been indexed from `input`'s source,
    /// pool, generation and length; packets of at most `maximum_packet` bytes.
    pub(crate) fn new(
        input: InputCursor,
        plan: PreparedMp4,
        maximum_packet: usize,
    ) -> Result<Self> {
        Self::check_binding(&input, &plan)?;
        if maximum_packet == 0 {
            return Err(Error::Invalid("zero packet policy"));
        }
        let mut engine = Self {
            progressive: None,
            media_cache_fill: None,
            front_boundary: None,
            empty_run: None,
            ended_short: false,
            input,
            plan,
            row: 0,
            seek: SeekReplay::Forward,
            packet: None,
            configs: [None; MAXIMUM_TRACKS],
            revision: 0,
            maximum_packet,
        };
        if engine.plan.demux_order_replay {
            engine.media_cache_fill = Some(progressive::prepare_media_replay(
                &engine.input,
                &mut engine.plan,
            )?);
        }
        Ok(engine)
    }

    /// Whether `plan` was indexed from `input`'s pool, source, generation and length.
    // Inlined, so that each caller compiles the four tests in its own frame: one
    // call for both cost 26 instructions per open, which is timed.
    #[inline(always)]
    pub(crate) fn check_binding(input: &InputCursor, plan: &PreparedMp4) -> Result<()> {
        if !input.budget().same_pool(&plan.pool) {
            return Err(Error::ForeignPool);
        }
        if input.source() != plan.source {
            return Err(Error::SourceMismatch);
        }
        if input.generation() != plan.opening_generation {
            return Err(Error::StaleGeneration {
                expected: plan.opening_generation,
                received: input.generation(),
            });
        }
        if input.capabilities().length != plan.source_length {
            return Err(Error::Invalid("plan source extent changed"));
        }
        Ok(())
    }

    /// Starts replaying the plan from the landing, or from its start without one.
    pub(crate) fn begin_seek(
        &mut self,
        intent: &SeekIntent,
        mp4_landing: Option<Mp4RangeLanding<'_>>,
    ) -> Result<()> {
        if self.progressive.is_some() {
            return Err(Error::Unsupported(
                "progressive replay requires retained source/index context",
            ));
        }
        if !self.input.capabilities().random_access {
            return Err(Error::Unsupported("MP4 replay needs source ranges"));
        }
        if self.plan.unavailable_first.is_some() {
            return Err(Error::Unsupported("first demux sample is unavailable"));
        }
        let TrackKey::Mp4(id) = intent.track else {
            return Err(Error::Invalid("seek track format"));
        };
        let t = self.plan.track(id)?;
        if t.snapshot.handler != *b"vide" {
            return Err(Error::Invalid("MP4 seek track is not video"));
        }
        let (row, offset, seek) = match mp4_landing {
            Some(Mp4RangeLanding::Source(landing)) => {
                let rows = self.plan.source_rows();
                let first = rows
                    .get(landing.first_row)
                    .ok_or(Error::Invalid("MP4 seek first row"))?;
                let sync = rows
                    .get(landing.sync_row)
                    .ok_or(Error::Invalid("MP4 seek sync row"))?;
                if landing.first_row > landing.sync_row
                    || sync.track_id != id
                    || !sync.sample.is_container_sync()
                {
                    return Err(Error::Invalid("MP4 seek landing"));
                }
                let seek = if landing.first_row < landing.sync_row {
                    SeekReplay::SkipVideoUntil {
                        video: id,
                        sync: landing.sync_row,
                    }
                } else {
                    SeekReplay::Forward
                };
                (landing.first_row, first.sample.range.start, seek)
            }
            Some(Mp4RangeLanding::Demux(replay)) => {
                let first = replay.first_row();
                let occurrence = self
                    .plan
                    .demux_row(first)
                    .ok_or(Error::Invalid("MP4 demux seek is missing its first row"))?;
                (
                    first,
                    occurrence.source.range.start,
                    SeekReplay::DemuxOrder(replay.clone()),
                )
            }
            Some(Mp4RangeLanding::DemuxCursor(offset)) => (0, offset, SeekReplay::Forward),
            None => (0, 0, SeekReplay::Forward),
        };
        self.input.reset(offset)?;
        self.row = row;
        self.seek = seek;
        self.packet = None;
        self.ended_short = false;
        self.configs = [None; MAXIMUM_TRACKS];
        Ok(())
    }
    pub(crate) fn is_progressive(&self) -> bool {
        self.progressive.is_some()
    }

    pub(crate) fn supports_range_replay(&self) -> bool {
        self.progressive.is_none()
            && self.plan.unavailable_first.is_none()
            && self.input.capabilities().random_access
    }

    fn packet_config(&self, at_track: usize, description: u32) -> Result<Mp4Configuration> {
        // The configuration event installs the revision before delivering its first sample.
        let revision = self.configs[at_track]
            .ok_or(Error::Invalid("configuration missing"))?
            .revision;
        self.plan.tracks.as_slice()[at_track].configuration(description, revision)
    }

    fn skip_samples(
        &self,
        at_track: usize,
        occurrence: &PacketOccurrence,
    ) -> Result<Option<crate::mp4::SampleTrim>> {
        if occurrence.source.fragment_flags.is_some() && occurrence.source.ordinal == 1 {
            let samples = self.plan.tracks.as_slice()[at_track].fragment_aac_trim;
            return Ok((samples != 0).then_some(crate::mp4::SampleTrim {
                start: samples,
                end: 0,
            }));
        }
        match &self.plan.encoded_edits {
            Some(plans) => plans.as_slice()[at_track]
                .as_ref()
                .map_or(Ok(None), |plan| {
                    Ok(plan.skip_samples(&occurrence.source)?.map(
                        |[a, b, c, d, e, f, g, h, _, _]| crate::mp4::SampleTrim {
                            start: u32::from_le_bytes([a, b, c, d]),
                            end: u32::from_le_bytes([e, f, g, h]),
                        },
                    ))
                }),
            None => Ok(None),
        }
    }

    fn emit_packet(
        &mut self,
        at_track: usize,
        source: SourcePacket,
        cursor: Option<&mut PacketCursor<'_>>,
    ) -> Result<EngineStep> {
        let cfg = self.packet_config(at_track, source.sample.description_index)?;
        let occurrence = match cursor {
            Some(cursor) => Some(cursor.take_occurrence()?),
            None => self.plan.demux_row(self.row).cloned(),
        };
        let sample_trim = occurrence.as_ref().map_or(Ok(None), |occurrence| {
            self.skip_samples(at_track, occurrence)
        })?;
        if occurrence.is_some() && source.sample.range.is_empty() {
            self.front_boundary = self.plan.front_read_boundary().filter(|boundary| {
                boundary.track_id == cfg.track.track_id
                    && boundary.source_ordinal == source.sample.ordinal
                    && boundary.source_offset == source.sample.range.start
            });
        }
        if let SeekReplay::DemuxOrder(replay) = &mut self.seek {
            replay.delivered(self.row)?;
        } else {
            self.row += 1;
        }
        Ok(EngineStep::Event(Event::Mp4(Mp4Event::Packet(Mp4Packet {
            front_read_boundary: self.front_boundary,
            source,
            configuration: cfg,
            occurrence,
            sample_trim,
        }))))
    }

    fn poll_progressive(&mut self, w: &mut WorkBudget, c: &AtomicBool) -> Result<EngineStep> {
        let Some(state) = self.progressive.as_mut() else {
            return Ok(EngineStep::End);
        };
        let mut continuation = progressive::Continuation {
            input: &mut self.input,
            plan: &mut self.plan,
            row: &mut self.row,
            media_cache_fill: &mut self.media_cache_fill,
            empty_run: &mut self.empty_run,
        };
        state.poll(&mut continuation, w, c)
    }

    fn poll_unavailable_first(
        &mut self,
        start: u64,
        w: &mut WorkBudget,
        c: &AtomicBool,
    ) -> Result<EngineStep> {
        let within_source = if self.plan.demux_recovery {
            Error::Invalid("first demux sample starts before the physical end of the source")
        } else {
            crate::mp4::plan::BACKWARD_LAYOUT_REFUSAL
        };
        if self.input.position() > start {
            return Err(within_source);
        }
        let step = self.poll_progressive(w, c)?;
        if !matches!(step, EngineStep::End) {
            return Ok(step);
        }
        match self.input.read_discard(1, w, c)? {
            Step::End(end) => {
                if end.offset > start {
                    return Err(within_source);
                }
                if !self.plan.demux_recovery {
                    return Err(Error::Invalid("sample outside media extent"));
                }
                if !w.try_charge(1) {
                    return Ok(EngineStep::Yield);
                }
                let row = self
                    .plan
                    .unavailable_first
                    .as_ref()
                    .ok_or(Error::Invalid("missing first sample declaration"))?;
                self.ended_short = true;
                Ok(EngineStep::Event(Event::Mp4(Mp4Event::MissingSample(
                    Mp4MissingSample {
                        declared: row.sample.clone(),
                        track_id: row.track_id,
                        end,
                    },
                ))))
            }
            Step::NeedInput(r) => Ok(EngineStep::NeedInput(r)),
            Step::Yield => Ok(EngineStep::Yield),
            Step::Ready(_) => Err(Error::Invalid("first sample requires source end")),
        }
    }

    fn publish_pending(
        &mut self,
        cursor: Option<&mut PacketCursor<'_>>,
        at_track: usize,
        step: Step<RecoverySampleRead>,
    ) -> Result<EngineStep> {
        match step {
            Step::Ready(RecoverySampleRead::Complete(source)) => {
                let event = self.emit_packet(at_track, source, cursor)?;
                self.packet = None;
                Ok(event)
            }
            Step::Ready(RecoverySampleRead::Short(prefix)) => {
                let configuration =
                    self.packet_config(at_track, prefix.declared.description_index)?;
                let mut occurrence = self
                    .plan
                    .demux_row(self.row)
                    .ok_or(Error::Invalid("short packet needs a demux occurrence"))?
                    .clone();
                occurrence.demux.flags |= 2;
                let sample_trim = self.skip_samples(at_track, &occurrence)?;
                self.packet = None;
                self.ended_short = true;
                Ok(EngineStep::Event(Event::Mp4(Mp4Event::ShortPacket(
                    Mp4ShortPacket {
                        prefix,
                        configuration,
                        occurrence,
                        sample_trim,
                    },
                ))))
            }
            Step::NeedInput(r) => Ok(EngineStep::NeedInput(r)),
            Step::Yield => Ok(EngineStep::Yield),
            Step::End(_) => Err(Error::Truncated),
        }
    }

    fn read_pending(
        reader: &mut SampleReader,
        input: &mut InputCursor,
        recover: bool,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<RecoverySampleRead>> {
        if recover {
            return reader.poll_recovery(input, work, cancel);
        }
        Ok(match reader.poll(input, work, cancel)? {
            Step::Ready(packet) => Step::Ready(RecoverySampleRead::Complete(packet)),
            Step::NeedInput(request) => Step::NeedInput(request),
            Step::Yield => Step::Yield,
            Step::End(end) => Step::End(end),
        })
    }

    /// One packet of a run of empty demux packets at the front read boundary.
    #[cold]
    fn emit_empty_run(
        &mut self,
        mut packet: Mp4EmptyPacket,
        remaining: u32,
        w: &mut WorkBudget,
    ) -> Result<EngineStep> {
        if !w.try_charge(1) {
            return Ok(EngineStep::Yield);
        }
        if remaining > 1 {
            self.empty_run = Some((packet, remaining - 1));
            packet.duration = 0;
        } else {
            self.empty_run = None;
        }
        Ok(EngineStep::Event(Event::Mp4(Mp4Event::EmptyPacket(packet))))
    }

    /// Reads the media a demux-order replay serves from memory, once per engine.
    #[cold]
    fn fill_media_cache(&mut self, w: &mut WorkBudget, c: &AtomicBool) -> Result<EngineStep> {
        let Some(replay) = self.media_cache_fill.as_mut() else {
            return Ok(EngineStep::Yield);
        };
        match replay.poll(&mut self.input, w, c)? {
            Step::Ready(cached) => {
                self.plan
                    .media_cache
                    .try_push(cached)
                    .map_err(|failure| failure.error)?;
                self.media_cache_fill = None;
                Ok(EngineStep::Yield)
            }
            Step::NeedInput(r) => Ok(EngineStep::NeedInput(r)),
            Step::Yield => Ok(EngineStep::Yield),
            Step::End(_) => Err(Error::Truncated),
        }
    }

    /// Publishes the configuration of track `at` for `row`'s sample description
    /// under the next revision.
    #[cold]
    fn publish_configuration(
        &mut self,
        at: usize,
        row: &SourceRow,
        w: &mut WorkBudget,
    ) -> Result<EngineStep> {
        w.take(1);
        let revision = self.revision.checked_add(1).ok_or(Error::Overflow)?;
        let cfg = self.plan.tracks.as_slice()[at]
            .configuration(row.sample.description_index, revision)?;
        self.configs[at] = Some(CachedDescription {
            track: row.track_id,
            description: row.sample.description_index,
            revision,
        });
        self.revision = revision;
        Ok(EngineStep::Event(Event::Mp4(Mp4Event::Configuration(cfg))))
    }

    // The measured per-packet spine: row, configuration check, gap, buffered
    // sample, `emit_packet`. Its rare arms are cold methods called in tail position.
    #[inline(never)]
    pub(crate) fn poll(
        &mut self,
        w: &mut WorkBudget,
        c: &AtomicBool,
        mut cursor: Option<&mut PacketCursor<'_>>,
    ) -> Result<EngineStep> {
        if self.ended_short {
            // Check cursor failure and cancellation without consuming input.
            self.input.read_into(&mut [], w, c)?;
            return Ok(EngineStep::End);
        }
        if let Some(row) = &self.plan.unavailable_first {
            return self.poll_unavailable_first(row.sample.range.start, w, c);
        }
        if let Some((packet, remaining)) = self.empty_run
            && self.front_boundary == Some(packet.boundary)
        {
            return self.emit_empty_run(packet, remaining, w);
        }
        if self.media_cache_fill.is_some() {
            return self.fill_media_cache(w, c);
        }
        if let Some((at, reader)) = &mut self.packet {
            let at = *at;
            let recover = self.plan.demux_recovery && self.plan.demux_row(self.row).is_some();
            let step = Self::read_pending(reader, &mut self.input, recover, w, c)?;
            return self.publish_pending(cursor, at, step);
        }
        match &mut self.seek {
            SeekReplay::Forward => {}
            SeekReplay::DemuxOrder(replay) => match replay.poll(self.plan.demux_rows(), w, c)? {
                DemuxReplayStep::Ready(row) => self.row = row,
                DemuxReplayStep::Yield => return Ok(EngineStep::Yield),
                DemuxReplayStep::End => return Ok(EngineStep::End),
            },
            &mut SeekReplay::SkipVideoUntil { video, sync } => {
                while self.row < sync && self.plan.source_rows()[self.row].track_id == video {
                    if c.load(Ordering::Relaxed) {
                        return Err(Error::Cancelled);
                    }
                    if !w.try_charge(1) {
                        return Ok(EngineStep::Yield);
                    }
                    self.row += 1;
                }
                if self.row >= sync {
                    self.seek = SeekReplay::Forward;
                }
            }
        }
        let row = if let Some(cursor) = cursor.as_deref_mut() {
            match cursor.poll(w, c)? {
                CursorStatus::Ready => {
                    let occurrence = cursor
                        .occurrence()
                        .ok_or(Error::Invalid("demux range occurrence missing"))?;
                    Some(SourceRow {
                        track_id: occurrence.track_id,
                        sample: occurrence.source.clone(),
                    })
                }
                CursorStatus::Yield => return Ok(EngineStep::Yield),
                CursorStatus::End => return Ok(EngineStep::End),
            }
        } else {
            self.plan.row(self.row)
        };
        let Some(row) = row else {
            return self.poll_progressive(w, c);
        };
        if self.plan.forward_regular_extents.is_some() {
            let [extent] = self.plan.media.as_slice() else {
                return Err(Error::Invalid("forward regular live media extent"));
            };
            if row.sample.require_within(extent.clone()).is_err() {
                if row.sample.range.start >= extent.end {
                    return self.poll_progressive(w, c);
                }
                if !w.try_charge(1) {
                    return Ok(EngineStep::Yield);
                }
                return Err(Error::Invalid("sample outside media extent"));
            }
        }
        if w.remaining() == 0 {
            return Ok(EngineStep::Yield);
        }
        let at = self
            .plan
            .tracks
            .as_slice()
            .iter()
            .position(|t| t.snapshot.track_id == row.track_id)
            .ok_or(Error::Invalid("sample track missing"))?;
        let changed = self.configs[at].is_none_or(|d| {
            d.track != row.track_id || d.description != row.sample.description_index
        });
        if changed {
            return self.publish_configuration(at, &row, w);
        }
        let sequential = !self.input.capabilities().random_access;
        let position = self.input.position();
        if sequential && position < row.sample.range.start {
            let count = usize::try_from(row.sample.range.start - position).unwrap_or(usize::MAX);
            // Discard charges the byte work itself. With a one-unit quantum
            // that unit must reach the input cursor for the gap to advance.
            return match self.input.read_discard(count, w, c)? {
                Step::Ready(_) | Step::Yield => Ok(EngineStep::Yield),
                Step::NeedInput(r) => Ok(EngineStep::NeedInput(r)),
                Step::End(_) => Err(Error::Truncated),
            };
        }
        w.take(1);
        if sequential && position > row.sample.range.start {
            if let Some(payload) = self.plan.cached_payload(&row.sample.range)? {
                // Check cursor failure and cancellation without consuming input.
                self.input.read_into(&mut [], w, c)?;
                if payload.len() > self.maximum_packet {
                    return Err(Error::Limit {
                        requested: payload.len(),
                        maximum: self.maximum_packet,
                    });
                }
                let source = SourcePacket {
                    sample: row.sample.clone(),
                    payload,
                    source: self.input.source(),
                    token: self.input.token(),
                };
                return self.emit_packet(at, source, cursor);
            }
            return Err(Error::Unsupported(
                "sequential source sample bytes already passed",
            ));
        }
        let extent = self
            .plan
            .media
            .as_slice()
            .iter()
            .find(|r| row.sample.require_within((*r).clone()).is_ok())
            .cloned();
        let media = if let Some(extent) = extent {
            RecoverySampleExtent::Finite(extent)
        } else if let Some(terminal) = self.plan.terminal_mdat {
            RecoverySampleExtent::Terminal(terminal)
        } else {
            return Err(Error::Invalid("sample has no source mdat"));
        };
        let packet = if self.plan.demux_recovery && self.plan.demux_row(self.row).is_some() {
            SampleReader::new_recovery(&mut self.input, row.sample, media, self.maximum_packet)?
        } else {
            match media {
                RecoverySampleExtent::Finite(extent) => {
                    // The extent lookup checked this range. A whole sample
                    // at the cursor can be emitted without staging a read.
                    let bytes = row.sample.range.end - row.sample.range.start;
                    if position == row.sample.range.start
                        && (1..=self.maximum_packet as u64).contains(&bytes)
                        && w.remaining() > bytes
                        && self.input.buffered_owner().is_some()
                        && bytes <= self.input.buffered().len() as u64
                    {
                        if !sequential {
                            self.input.request_range_reusing_window(position)?;
                        }
                        let Step::Ready(payload) = self.input.read_span(bytes as usize, w, c)?
                        else {
                            return Err(Error::Invalid("buffered sample unavailable"));
                        };
                        w.take(1);
                        let source = SourcePacket {
                            sample: row.sample,
                            payload,
                            source: self.input.source(),
                            token: self.input.token(),
                        };
                        return self.emit_packet(at, source, cursor);
                    }
                    SampleReader::new_with_shared_window(
                        &mut self.input,
                        row.sample,
                        extent,
                        self.maximum_packet,
                    )?
                }
                RecoverySampleExtent::Terminal(terminal) => SampleReader::new_terminal_mdat(
                    &mut self.input,
                    row.sample,
                    terminal,
                    self.maximum_packet,
                )?,
            }
        };
        let (_, reader) = self.packet.insert((at, packet));
        if w.remaining() == 0 {
            return Ok(EngineStep::Yield);
        }
        let recover = self.plan.demux_recovery && self.plan.demux_row(self.row).is_some();
        let step = Self::read_pending(reader, &mut self.input, recover, w, c)?;
        self.publish_pending(cursor, at, step)
    }
}
