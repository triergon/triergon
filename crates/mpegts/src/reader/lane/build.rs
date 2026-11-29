//! Access units being assembled from their PES pieces and published as packets.
use super::*;

pub(super) enum BuildUnit {
    Packet(AccessUnit<RawAccessUnit>, PayloadSources),
    Unframed {
        kind: UnframedKind,
        range: Range<u64>,
        bytes: Bytes,
        sources: BudgetVec<PayloadSource>,
    },
}

impl BuildUnit {
    fn range_and_anchor(&self) -> (Range<u64>, u64) {
        match self {
            Self::Packet(unit, _) => (unit.range(), unit.anchor_offset()),
            Self::Unframed { range, .. } => (range.clone(), range.start),
        }
    }

    fn sources(&self) -> &[PayloadSource] {
        match self {
            Self::Packet(_, sources) => sources.as_slice(),
            Self::Unframed { sources, .. } => sources.as_slice(),
        }
    }

    fn push_source(&mut self, pool: &Budget, source: PayloadSource) -> Result<()> {
        match self {
            Self::Packet(_, sources) => sources.try_push(pool, source),
            Self::Unframed { sources, .. } => {
                sources.try_reserve_exact(1)?;
                sources.try_push(source).map_err(|error| error.error)
            }
        }
    }
}

/// The piece of a NAL unit the coalescing copy is writing.
#[derive(Clone, Copy)]
pub(super) enum Part {
    LeadingZeros,
    StartCode,
    Body,
    TrailingZeros,
}

pub(super) struct Build {
    pub(super) unit: BuildUnit,
    buffer: BudgetVec<u8>,
    pub(super) bytes: Option<Bytes>,
    pub(super) nal: usize,
    pub(super) part: Part,
    pub(super) copied: usize,
    pub(super) origin: usize,
    pub(super) clock: Option<PacketClock>,
    pub(super) picture_origin: Option<(SourceEpochs, u64, u64)>,
    pub(super) picture_anchor: Option<usize>,
    pub(super) last_anchor: u64,
    pub(super) retire: usize,
    pub(super) recovered_adts_bytes: bool,
}

impl Build {
    pub(super) fn video_copy(&self) -> Option<&RawAccessUnit> {
        match &self.unit {
            BuildUnit::Packet(AccessUnit::Video(unit), _) if self.bytes.is_none() => Some(unit),
            _ => None,
        }
    }

    pub(super) fn copy_buffer_capacity(&self) -> usize {
        self.buffer.capacity()
    }

    pub(super) fn new(unit: AccessUnit<RawAccessUnit>, pool: &Budget, last_anchor: u64) -> Self {
        let sources = if matches!(unit, AccessUnit::DvbSubtitle(_)) {
            // The DVB storage check already accounts for a separate table.
            PayloadSources::Table(BudgetVec::new(pool))
        } else {
            PayloadSources::Inline(None)
        };
        Self::with_unit(BuildUnit::Packet(unit, sources), pool, last_anchor)
    }

    pub(super) fn with_unit(unit: BuildUnit, pool: &Budget, last_anchor: u64) -> Self {
        Self {
            unit,
            buffer: BudgetVec::new(pool),
            bytes: None,
            nal: 0,
            part: Part::LeadingZeros,
            copied: 0,
            origin: 0,
            clock: None,
            picture_origin: None,
            picture_anchor: None,
            last_anchor,
            retire: 0,
            recovered_adts_bytes: false,
        }
    }
    fn record_sources(
        &mut self,
        pieces: &[Piece],
        (range, anchor_offset): (&Range<u64>, u64),
        track: &Track,
        time_policy: SourceTimePolicy,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        let pool = self.buffer.budget();
        while let Some(piece) = pieces.get(self.origin) {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(false);
            }
            let start = range.start.max(piece.range.start);
            let end = range.end.min(piece.range.end);
            if start < end {
                if !self.unit.sources().is_empty()
                    && track.stream().stream_type == stream_type::ATSC_EAC3
                    && matches!(&self.unit, BuildUnit::Packet(AccessUnit::Ac3(_), _))
                {
                    return Err(Error::Invalid("ATSC E-AC-3 access unit crosses PES"));
                }
                self.unit.push_source(
                    pool,
                    PayloadSource {
                        elementary_range: start..end,
                        payload_range: usize::try_from(start - piece.range.start)
                            .map_err(|_| Error::Overflow)?
                            ..usize::try_from(end - piece.range.start)
                                .map_err(|_| Error::Overflow)?,
                        pes: piece.source.clone(),
                    },
                )?;
                self.recovered_adts_bytes |= piece.source.is_unbounded_adts();
            }
            if piece.range.start <= anchor_offset && piece.serial > self.last_anchor {
                let pes = piece.source.pes();
                let policy = if piece.clock.quarantined {
                    SourceTimePolicy::Unanchored
                } else {
                    time_policy
                };
                self.clock = Some(PacketClock {
                    key: piece.clock.key,
                    quarantined: piece.clock.quarantined,
                    pts: source_timestamp(pes.header.pts_raw33, piece.clock.key, policy)?,
                    dts: source_timestamp(pes.header.dts_raw33, piece.clock.key, policy)?,
                    pes: piece.source.clone(),
                });
                self.last_anchor = piece.serial;
            }
            self.origin += 1;
        }
        Ok(true)
    }

    fn finish_piece_walk(
        &mut self,
        pieces: &[Piece],
        consumed_end: u64,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        while let Some(piece) = pieces.get(self.retire) {
            if piece.range.end > consumed_end || piece.serial > self.last_anchor {
                break;
            }
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(false);
            }
            self.retire += 1;
        }
        Ok(work.try_charge(1))
    }

    pub(super) fn copy(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<bool> {
        if self.bytes.is_some() {
            return Ok(true);
        }
        let BuildUnit::Packet(AccessUnit::Video(unit), _) = &self.unit else {
            return Ok(true);
        };
        let size =
            usize::try_from(unit.range.end - unit.range.start).map_err(|_| Error::Overflow)?;
        let buffer = &mut self.buffer;
        buffer.try_reserve_exact(size.saturating_sub(buffer.len()))?;
        const ZEROS: [u8; 256] = [0; 256];
        while let Some(nal) = unit.nals().get(self.nal) {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let facts = nal.facts();
            let (bytes, total, zeros): (&[u8], usize, bool) = match self.part {
                Part::LeadingZeros => (&ZEROS, facts.framing.leading_zero_bytes, true),
                Part::StartCode if facts.framing.start_code_bytes == 4 => (&[0, 0, 0, 1], 4, false),
                Part::StartCode => (&[0, 0, 1], 3, false),
                Part::Body => (nal.bytes().as_ref(), nal.bytes().len(), false),
                Part::TrailingZeros => (&ZEROS, facts.trailing_zero_bytes, true),
            };
            if self.copied == total {
                if !work.try_charge(1) {
                    return Ok(false);
                }
                self.copied = 0;
                self.part = match self.part {
                    Part::LeadingZeros => Part::StartCode,
                    Part::StartCode => Part::Body,
                    Part::Body => Part::TrailingZeros,
                    Part::TrailingZeros => {
                        self.nal += 1;
                        Part::LeadingZeros
                    }
                };
                continue;
            }
            let count = (total - self.copied).min(if zeros { ZEROS.len() } else { total });
            let count = usize::try_from(work.take(count as u64)).map_err(|_| Error::Overflow)?;
            if count == 0 {
                return Ok(false);
            }
            let start = if zeros { 0 } else { self.copied };
            buffer.try_extend_from_slice(&bytes[start..start + count])?;
            self.copied += count;
        }
        if buffer.len() != size {
            return Err(Error::Internal("MPEG-TS AU source extent"));
        }
        if !work.try_charge(1) {
            return Ok(false);
        }
        let empty = BudgetVec::new(buffer.budget());
        match std::mem::replace(buffer, empty).freeze() {
            Ok(bytes) => self.bytes = Some(bytes),
            Err(error) => {
                *buffer = error.value;
                return Err(error.error);
            }
        }
        Ok(true)
    }
}

impl Lane {
    pub(super) fn start_build(&mut self, unit: AccessUnit<RawAccessUnit>) -> Result<()> {
        self.check_output_limit()?;
        self.build = Some(Build::new(unit, &self.pool, self.last_anchor));
        Ok(())
    }

    // Returning the build as a checked result measured +0.80% with `Build::copy`'s refusals.
    #[expect(
        clippy::expect_used,
        reason = "moving the build out to publish +0.35 to +0.72%, a checked result +0.80%"
    )]
    fn finish_build(&mut self, consumed_end: u64) -> Build {
        let build = self.build.take().expect("prepared publication");
        self.retire = build.retire;
        self.last_anchor = build.last_anchor;
        self.completed = self.completed.saturating_add(1);
        self.published = consumed_end;
        build
    }

    fn probe_picture(
        &mut self,
        range: Range<u64>,
        anchor_offset: u64,
        (has_vcl, random_access): (bool, bool),
        scan: bool,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<LaneStep> {
        let Some(build) = self.build.as_mut() else {
            return Err(Error::Internal(
                "MPEG-TS access unit published without a build",
            ));
        };
        let pieces = self.pieces.as_slice();
        // Track the same source extent and anchor as a delivered packet without
        // retaining PES owners or computing decode times for discarded pictures.
        while let Some(piece) = pieces.get(build.origin) {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(LaneStep::Yield);
            }
            if piece.range.start < range.end
                && range.start < piece.range.end
                && build.picture_origin.is_none()
            {
                let pes = piece.source.pes();
                build.picture_origin =
                    Some((pes.epochs, pes.byte_run_epoch, pes.elementary_offset));
            }
            if piece.range.start <= anchor_offset && piece.serial > build.last_anchor {
                build.picture_anchor = Some(build.origin);
                build.last_anchor = piece.serial;
            }
            build.origin += 1;
        }
        if !build.finish_piece_walk(pieces, range.end, work, cancel)? {
            return Ok(LaneStep::Yield);
        }
        let (epochs, byte_run, pes_offset) = build
            .picture_origin
            .ok_or(Error::Internal("MPEG-TS AU has no source extent"))?;
        let anchor = build.picture_anchor.map(|index| &pieces[index]);
        let (ticks, time) = if scan
            && has_vcl
            && let Some(anchor) = anchor
            && !anchor.clock.quarantined
        {
            let pts = anchor.source.pes().header.pts_raw33;
            if self.limits.time_policy == SourceTimePolicy::RelativeEpochZero && !random_access {
                // The validated raw PTS is sufficient for detecting a wrap.
                (pts.map(i128::from), None)
            } else if random_access {
                let stamp = source_timestamp(pts, anchor.clock.key, self.limits.time_policy)?;
                (stamp.ticks90, stamp.exact())
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        self.finish_build(range.end);
        Ok(LaneStep::PictureProbe(SeekProbe {
            offset: range.start,
            epochs,
            byte_run,
            pes_offset,
            ticks,
            time,
            random_access,
            has_vcl,
        }))
    }

    pub(super) fn publish(
        &mut self,
        picture_delivery: PictureDelivery,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<LaneStep> {
        let Some(build) = self.build.as_mut() else {
            return Err(Error::Internal(
                "MPEG-TS access unit published without a build",
            ));
        };
        let (range, anchor_offset) = build.unit.range_and_anchor();
        let probing = match picture_delivery {
            PictureDelivery::Full => false,
            PictureDelivery::Scan | PictureDelivery::Discard => true,
            PictureDelivery::Landing {
                offset,
                byte_run,
                publish_headers,
            } => {
                let header_group = publish_headers
                    && matches!(&build.unit, BuildUnit::Packet(AccessUnit::Video(unit), _) if !unit.has_vcl);
                !header_group
                    && (offset != range.start
                        || !matches!(self.run, PesRun::Active(_, run) if run == byte_run))
            }
        };
        if probing && let BuildUnit::Packet(AccessUnit::Video(unit), _) = &build.unit {
            let flags = (unit.has_vcl, unit.random_access);
            return self.probe_picture(
                range,
                anchor_offset,
                flags,
                matches!(picture_delivery, PictureDelivery::Scan),
                work,
                cancel,
            );
        }
        if !build.copy(work, cancel)? {
            return Ok(LaneStep::Yield);
        }
        let consumed_end = match &build.unit {
            BuildUnit::Packet(AccessUnit::DvbSubtitle(unit), _) => unit.pes_end,
            _ => range.end,
        };
        if !build.record_sources(
            self.pieces.as_slice(),
            (&range, anchor_offset),
            &self.track,
            self.limits.time_policy,
            work,
            cancel,
        )? {
            return Ok(LaneStep::Yield);
        }
        if !build.finish_piece_walk(self.pieces.as_slice(), consumed_end, work, cancel)? {
            return Ok(LaneStep::Yield);
        }
        let epochs = build
            .unit
            .sources()
            .first()
            .ok_or(Error::Internal("MPEG-TS AU has no source extent"))?
            .pes
            .pes()
            .epochs;
        let (charge, duration) = match &build.unit {
            BuildUnit::Packet(unit, _) => {
                (Shared::<PacketData>::reserve(&self.pool)?, unit.duration()?)
            }
            BuildUnit::Unframed { .. } => (Shared::<UnframedData>::reserve(&self.pool)?, None),
        };
        let duration90 = duration
            .map(|time| -> Result<Option<i64>> {
                const TICKS_PER_SECOND: u32 = 90_000;
                // Time is reduced, so the denominator must divide the clock rate.
                let Ok(denominator) = u32::try_from(time.denominator()) else {
                    return Ok(None);
                };
                if !TICKS_PER_SECOND.is_multiple_of(denominator) {
                    return Ok(None);
                }
                let numerator = i64::try_from(time.numerator()).map_err(|_| Error::Overflow)?;
                let scale = i64::from(TICKS_PER_SECOND / denominator);
                Ok(Some(numerator.checked_mul(scale).ok_or(Error::Overflow)?))
            })
            .transpose()?
            .flatten();
        let packet_clock = match &build.unit {
            BuildUnit::Packet(..) => build.clock.as_ref(),
            BuildUnit::Unframed { .. } => None,
        };
        let pts = packet_clock
            .and_then(|clock| clock.pts.ticks90)
            .map(i64::try_from)
            .transpose()
            .map_err(|_| Error::Overflow)?;
        let dts = packet_clock
            .and_then(|clock| clock.dts.ticks90)
            .map(i64::try_from)
            .transpose()
            .map_err(|_| Error::Overflow)?;
        let build = self.finish_build(consumed_end);
        let recovered_adts = build.recovered_adts_bytes
            || build
                .clock
                .as_ref()
                .is_some_and(|clock| clock.pes.is_unbounded_adts());
        let track = self.track.clone();
        match build.unit {
            BuildUnit::Packet(unit, sources) => Ok(LaneStep::Packet(FramedSource(Shared::new(
                PacketData {
                    track,
                    unit: unit.publish(build.bytes)?,
                    sources,
                    clock: build.clock,
                    epochs,
                    duration,
                    pts,
                    dts,
                    duration90,
                    recovered_adts,
                },
                charge,
            )))),
            BuildUnit::Unframed {
                kind,
                range,
                bytes,
                sources,
            } => {
                let data = Shared::new(
                    UnframedData {
                        track,
                        range,
                        bytes,
                        sources,
                        clock: build.clock,
                        epochs,
                    },
                    charge,
                );
                Ok(match kind {
                    UnframedKind::Video => LaneStep::UnframedVideo(data),
                    UnframedKind::Audio(carriage) => LaneStep::UnframedAudio(data, carriage),
                })
            }
        }
    }
}
