//! Group complete E-AC-3 syncframes in a single private audio stream.
use crate::pes::Pes;
use crate::psi::{descriptor_tag, stream_type};
use crate::reader::model::{DependentSyncframe, Shared};
use crate::reader::{Ac3AccessUnit, ReaderConfig, Track};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{
    Budget, BudgetVec, Bytes, Error, InputRequest, InputWindow, Result, SourceCapabilities,
    SourceId, SourceLocation, Step, WorkBudget,
};
use triergon_framing::BuildStep;
use triergon_framing::ac3::{
    Ac3Frame, Ac3FrameDetails, Ac3FrameFacts, Ac3FrameLimits, Ac3FrameReader, Ac3StreamSelection,
    Eac3BsiLimits, Eac3BsiParser,
};

// A/52 Annex E §2.3.1 permits eight sequential dependent substreams
// immediately following their independent substream.
const MAX_DEPENDENTS: usize = 8;
// The 11-bit frame size gives the number of 16-bit words minus one.
const MAX_SYNCFRAME_BYTES: usize = 2 * (1 << 11);

#[expect(
    clippy::large_enum_variant,
    reason = "the resumable parser stays inline without a separate allocation"
)]
enum ConverterSync {
    Unchecked,
    Reading(Eac3BsiParser),
    Confirmed,
}

pub(super) struct Reader {
    framer: Ac3FrameReader,
    pool: Budget,
    direct_carriage: bool,
    maximum_group_bytes: usize,
    maximum_incomplete_bytes: usize,
    group: Option<Group>,
    pending: Option<Ac3Frame>,
    converter_sync: ConverterSync,
    end: Option<SourceLocation>,
}

impl Reader {
    pub(super) fn new(
        pool: &Budget,
        track: &Track,
        limits: ReaderConfig,
        source: SourceId,
        caps: SourceCapabilities,
    ) -> Result<Self> {
        // EN 300 468 Annex D.5 signals additional independent services
        // separately. This lane admits only the primary independent service.
        for descriptor in track.stream().descriptors() {
            let descriptor = descriptor?;
            if track.stream().stream_type == stream_type::PES_PRIVATE_DATA
                && descriptor.tag == descriptor_tag::DVB_EAC3
                && descriptor
                    .dvb_eac3()?
                    .substreams
                    .iter()
                    .any(Option::is_some)
            {
                return Err(Error::Unsupported(
                    "DVB E-AC-3 additional independent services",
                ));
            }
        }
        let syncframe_bytes = limits.maximum_audio_frame_bytes.min(MAX_SYNCFRAME_BYTES);
        let direct_carriage = track.stream().stream_type == stream_type::ATSC_EAC3;
        let maximum_syncframes = (1 + MAX_DEPENDENTS) * if direct_carriage { 6 } else { 1 };
        let maximum_group_bytes = syncframe_bytes
            .checked_mul(maximum_syncframes)
            .ok_or(Error::Overflow)?;
        // A partial lookahead syncframe may follow the entire pending group.
        let maximum_incomplete_bytes = maximum_group_bytes
            .checked_add(syncframe_bytes)
            .ok_or(Error::Overflow)?;
        let framer = Ac3FrameReader::new(
            pool,
            source,
            caps,
            Ac3StreamSelection::Eac3Only,
            Ac3FrameLimits {
                maximum_frame_bytes: syncframe_bytes,
                // Lane counts emitted AUs. Allow a group beyond its cap and
                // one more primary to prove that group's extent.
                maximum_frames: limits
                    .framer_output_limit()
                    .saturating_add(1)
                    .saturating_mul(maximum_syncframes)
                    .saturating_add(1),
                maximum_input_window: limits.elementary_input_window,
            },
        )?;
        Ok(Self {
            framer,
            pool: pool.clone(),
            direct_carriage,
            maximum_group_bytes,
            maximum_incomplete_bytes,
            group: None,
            pending: None,
            converter_sync: ConverterSync::Unchecked,
            end: None,
        })
    }

    pub(super) fn input_wait_storage(&self) -> Result<usize> {
        debug_assert!(self.pending.is_none());
        debug_assert!(self.group.as_ref().is_none_or(Group::is_collecting));
        let frames = self
            .group
            .as_ref()
            .and_then(|group| group.dependents.as_ref())
            .map_or(Ok(0), crate::table_storage)?;
        frames
            .checked_add(self.framer.input_wait_buffer_capacity())
            .ok_or(Error::Overflow)
    }

    pub(super) fn input_wait_backing(&self, index: usize) -> Option<&Bytes> {
        let group = self.group.as_ref()?;
        if index == 0 {
            return group.primary.as_ref();
        }
        group
            .dependents
            .as_ref()?
            .as_slice()
            .get(index - 1)?
            .pending_bytes
            .as_ref()
    }

    pub(super) fn maximum_incomplete_bytes(&self) -> usize {
        self.maximum_incomplete_bytes
    }

    pub(super) fn provide(&mut self, window: InputWindow) -> Result<()> {
        self.framer.provide_owned(window)
    }

    pub(super) fn provide_complete(
        &mut self,
        request: &InputRequest,
        pes: &Pes,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        debug_assert!(self.pending.is_none());
        debug_assert!(self.group.as_ref().is_none_or(Group::is_collecting));
        match self.framer.read_frame_parts(
            request,
            pes.payload_len,
            pes.spans().iter().map(AsRef::as_ref),
            work,
            cancel,
        ) {
            Ok(Some(frame)) => {
                self.pending = Some(frame);
                Ok(true)
            }
            Ok(None)
            | Err(Error::Backpressure { .. } | Error::Allocation | Error::Limit { .. }) => {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn finish(&mut self, request: InputRequest) -> Result<()> {
        self.framer.finish(request.source, request.token)
    }

    pub(super) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<Ac3AccessUnit>> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if work.remaining() == 0 {
                return Ok(Step::Yield);
            }
            if let Some(group) = &mut self.group
                && !group.is_collecting()
            {
                let lookahead = self.pending.as_ref().map(Ac3Frame::bytes);
                if self.direct_carriage {
                    group.validate_complete()?;
                }
                let Some(unit) = group.materialize(&self.pool, lookahead, work, cancel)? else {
                    return Ok(Step::Yield);
                };
                self.group = None;
                return Ok(Step::Ready(unit));
            }
            if let Some(location) = self.end {
                return Ok(Step::End(location));
            }
            let Some(frame) = &self.pending else {
                match self.framer.step(work, cancel) {
                    Ok(Step::Ready(frame)) => self.pending = Some(frame),
                    Ok(Step::NeedInput(request)) => return Ok(Step::NeedInput(request)),
                    Ok(Step::Yield) => return Ok(Step::Yield),
                    Ok(Step::End(location)) => {
                        self.end = Some(location);
                        if let Some(group) = &mut self.group {
                            group.phase = GroupPhase::Sealed;
                        }
                        continue;
                    }
                    Ok(Step::Backpressure(never)) => match never {},
                    Err(
                        error @ Error::Backpressure(triergon_core::Backpressure {
                            requested, ..
                        }),
                    ) => {
                        if let Some(group) = &self.group {
                            require(&self.pool, group.storage()?, requested)?;
                        }
                        return Err(error);
                    }
                    Err(error) => return Err(error),
                }
                // A completed frame remains staged if its framer used the grant.
                continue;
            };
            if let ConverterSync::Reading(parser) = &mut self.converter_sync {
                match parser.step(work, cancel)? {
                    BuildStep::Complete => return Err(Error::Truncated),
                    BuildStep::Yield => return Ok(Step::Yield),
                    BuildStep::Ready(bsi) => {
                        if bsi.facts().converter_sync != Some(true) {
                            return Err(Error::Invalid("ATSC E-AC-3 first converter sync"));
                        }
                        self.converter_sync = ConverterSync::Confirmed;
                    }
                }
                continue;
            }
            if !work.try_charge(1) {
                return Ok(Step::Yield);
            }
            let facts = frame.facts();
            if let Some(group) = &self.group
                && group.end()? != facts.offset
            {
                return Err(Error::Invalid("DVB E-AC-3 source extent"));
            }
            match facts.header.details {
                Ac3FrameDetails::Eac3 {
                    stream_type: stream_type @ (0 | 2),
                    substream_id: 0,
                    ..
                } => {
                    if self.direct_carriage
                        && stream_type != 0
                        && self.group.as_ref().is_none_or(|group| group.blocks < 6)
                    {
                        return Err(Error::Unsupported(
                            "ATSC E-AC-3 requires a six-block independent syncframe",
                        ));
                    }
                    if let Some(group) = &mut self.group {
                        if self.direct_carriage && group.blocks < 6 {
                            group.append(
                                &self.pool,
                                &mut self.pending,
                                Member::Primary,
                                self.maximum_group_bytes,
                            )?;
                        } else {
                            group.phase = GroupPhase::Sealed;
                        }
                    } else {
                        // A/52 Annex G §3.3 requires convsync on a short first
                        // independent frame. Inspect its BSI cooperatively.
                        if self.direct_carriage
                            && facts.header.blocks < 6
                            && matches!(self.converter_sync, ConverterSync::Unchecked)
                        {
                            self.converter_sync = ConverterSync::Reading(Eac3BsiParser::new(
                                &self.pool,
                                frame.clone(),
                                Eac3BsiLimits {
                                    maximum_frame_bytes: MAX_SYNCFRAME_BYTES,
                                    maximum_bsi_bits: MAX_SYNCFRAME_BYTES * 8,
                                },
                            )?);
                            continue;
                        }
                        let frame = self
                            .pending
                            .take()
                            .ok_or(Error::Internal("E-AC-3 primary"))?;
                        self.group = Some(Group::new(frame)?);
                        self.converter_sync = ConverterSync::Unchecked;
                    }
                }
                Ac3FrameDetails::Eac3 {
                    stream_type: 1,
                    substream_id,
                    ..
                } => {
                    let group = self
                        .group
                        .as_mut()
                        .ok_or(Error::Invalid("DVB E-AC-3 dependent without primary"))?;
                    group.append(
                        &self.pool,
                        &mut self.pending,
                        Member::Dependent(substream_id),
                        self.maximum_group_bytes,
                    )?;
                }
                Ac3FrameDetails::Eac3 {
                    stream_type: 0 | 2, ..
                } => {
                    return Err(Error::Unsupported(
                        "DVB E-AC-3 additional independent service",
                    ));
                }
                _ => return Err(Error::Invalid("DVB E-AC-3 syncframe type")),
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Member {
    Primary,
    Dependent(u8),
}

enum GroupPhase {
    Collecting,
    Sealed,
    Copying(GroupCopy),
}

struct GroupCopy {
    buffer: BudgetVec<u8>,
    frame: usize,
    copied: usize,
}

struct Group {
    phase: GroupPhase,
    first: Ac3FrameFacts,
    current_blocks: u8,
    blocks: u8,
    dependent_count: u8,
    expected_dependents: Option<u8>,
    primary: Option<Bytes>,
    // Allocate only when another syncframe is admitted; retain wire order.
    dependents: Option<BudgetVec<DependentSyncframe>>,
    // An E-AC-3 group holds at most 54 independently allocated 4096-byte frames.
    length: u32,
    source_storage: u32,
}

impl Group {
    fn new(frame: Ac3Frame) -> Result<Self> {
        Ok(Self {
            phase: GroupPhase::Collecting,
            first: frame.facts(),
            current_blocks: frame.facts().header.blocks,
            blocks: frame.facts().header.blocks,
            dependent_count: 0,
            expected_dependents: None,
            length: u32::try_from(frame.bytes().len()).map_err(|_| Error::Overflow)?,
            source_storage: u32::try_from(frame.bytes().retained_storage_bytes())
                .map_err(|_| Error::Overflow)?,
            primary: Some(frame.into_bytes()),
            dependents: None,
        })
    }

    fn is_collecting(&self) -> bool {
        matches!(self.phase, GroupPhase::Collecting)
    }

    fn end(&self) -> Result<u64> {
        self.first
            .offset
            .checked_add(u64::from(self.length))
            .ok_or(Error::Overflow)
    }

    fn storage(&self) -> Result<usize> {
        let capacity = self
            .dependents
            .as_ref()
            .map_or(Ok(0), crate::table_storage)?
            .checked_add(match &self.phase {
                GroupPhase::Copying(copy) => copy.buffer.capacity(),
                GroupPhase::Collecting | GroupPhase::Sealed => 0,
            })
            .ok_or(Error::Overflow)?;
        capacity
            .checked_add(self.source_storage as usize)
            .ok_or(Error::Overflow)
    }

    fn validate_complete(&self) -> Result<()> {
        if self.blocks != 6
            || self
                .expected_dependents
                .is_some_and(|count| count != self.dependent_count)
        {
            return Err(Error::Invalid("ATSC E-AC-3 incomplete six-block group"));
        }
        Ok(())
    }

    // Cloning the dependent into a reserved slot measured +0.161%, a cold refusal +0.226%.
    fn append(
        &mut self,
        pool: &Budget,
        pending: &mut Option<Ac3Frame>,
        member: Member,
        maximum_bytes: usize,
    ) -> Result<()> {
        let frame = pending.as_ref().ok_or(match member {
            Member::Primary => Error::Internal("staged E-AC-3 primary"),
            Member::Dependent(_) => Error::Internal("staged E-AC-3 dependent"),
        })?;
        let first = self.first.header;
        let facts = frame.facts();
        let header = facts.header;
        let blocks = match member {
            Member::Primary => {
                let blocks = self.blocks + header.blocks;
                if blocks > 6 || first.sample_rate_hz != header.sample_rate_hz {
                    return Err(Error::Invalid("ATSC E-AC-3 independent block sequence"));
                }
                if self
                    .expected_dependents
                    .is_some_and(|count| count != self.dependent_count)
                {
                    return Err(Error::Invalid("ATSC E-AC-3 incomplete dependent group"));
                }
                blocks
            }
            Member::Dependent(id) => {
                if !matches!(first.details, Ac3FrameDetails::Eac3 { stream_type: 0, .. })
                    || id != self.dependent_count
                    || first.sample_rate_hz != header.sample_rate_hz
                    || self.current_blocks != header.blocks
                {
                    return Err(Error::Invalid("DVB E-AC-3 dependent substream sequence"));
                }
                self.blocks
            }
        };
        let count = self.dependents.as_ref().map_or(0, BudgetVec::len);
        let length = (self.length as usize)
            .checked_add(frame.bytes().len())
            .ok_or(Error::Overflow)?;
        if length > maximum_bytes {
            return Err(Error::Limit {
                requested: length,
                maximum: maximum_bytes,
            });
        }
        // Six primary intervals with eight dependents bound the table to 53
        // entries after the first primary. Growth temporarily
        // retains both capacities, as well as the staged syncframe.
        let allocation = if self
            .dependents
            .as_ref()
            .is_none_or(|frames| count == frames.capacity())
        {
            (count + 1) * size_of::<DependentSyncframe>()
        } else {
            0
        };
        let frame_storage = frame.bytes().retained_storage_bytes();
        let retained = self
            .source_storage
            .checked_add(u32::try_from(frame_storage).map_err(|_| Error::Overflow)?)
            .ok_or(Error::Overflow)?;
        let group_length = u32::try_from(length).map_err(|_| Error::Overflow)?;
        require(
            pool,
            self.storage()?,
            frame_storage
                .checked_add(allocation)
                .ok_or(Error::Overflow)?,
        )?;
        // Reserve before moving the staged syncframe so a failed append can retry.
        let dependents = if let Some(dependents) = &mut self.dependents {
            dependents.try_reserve_exact(1)?;
            dependents
        } else {
            let mut dependents = BudgetVec::new(pool);
            dependents.try_reserve_exact(1)?;
            self.dependents.insert(dependents)
        };
        let frame = pending
            .take()
            .ok_or(Error::Internal("staged E-AC-3 frame"))?;
        dependents
            .try_push(DependentSyncframe {
                facts,
                pending_bytes: Some(frame.into_bytes()),
            })
            .map_err(|refused| refused.error)?;
        self.length = group_length;
        self.source_storage = retained;
        match member {
            Member::Primary => {
                self.expected_dependents = Some(self.dependent_count);
                self.dependent_count = 0;
                self.current_blocks = header.blocks;
                self.blocks = blocks;
            }
            Member::Dependent(_) => self.dependent_count += 1,
        }
        Ok(())
    }

    fn materialize(
        &mut self,
        pool: &Budget,
        lookahead: Option<&Bytes>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<Ac3AccessUnit>> {
        if self.dependents.is_none() {
            return Ok(if work.try_charge(1) {
                self.source_storage = 0;
                self.primary.take().map(|bytes| Ac3AccessUnit {
                    first: self.first,
                    bytes,
                    dependents: None,
                })
            } else {
                None
            });
        }
        let lookahead = lookahead.map_or(0, Bytes::retained_storage_bytes);
        if matches!(self.phase, GroupPhase::Sealed) {
            if !work.try_charge(1) {
                return Ok(None);
            }
            require(
                pool,
                self.storage()?
                    .checked_add(lookahead)
                    .ok_or(Error::Overflow)?,
                self.length as usize,
            )?;
            let mut buffer = BudgetVec::new(pool);
            buffer.try_reserve_exact(self.length as usize)?;
            self.phase = GroupPhase::Copying(GroupCopy {
                buffer,
                frame: 0,
                copied: 0,
            });
        }
        let GroupPhase::Copying(joined) = &mut self.phase else {
            return Err(Error::Internal("E-AC-3 group still collecting"));
        };
        let dependents = self
            .dependents
            .as_mut()
            .ok_or(Error::Internal("E-AC-3 group source table"))?;
        while joined.frame <= dependents.len() {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let source = if joined.frame == 0 {
                &mut self.primary
            } else {
                &mut dependents.as_mut_slice()[joined.frame - 1].pending_bytes
            };
            let Some(bytes) = source.as_ref() else {
                return Err(Error::Internal("E-AC-3 group source frame"));
            };
            let count = work.take((bytes.len() - joined.copied).min(4096) as u64) as usize;
            if count == 0 {
                return Ok(None);
            }
            let end = joined.copied + count;
            joined
                .buffer
                .try_extend_from_slice(&bytes[joined.copied..end])?;
            joined.copied = end;
            if end == bytes.len() {
                self.source_storage -= bytes.retained_storage_bytes() as u32;
                *source = None;
                joined.frame += 1;
                joined.copied = 0;
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if !work.try_charge(1) {
            return Ok(None);
        }
        let metadata = Shared::<BudgetVec<DependentSyncframe>>::allocation_bytes()?;
        let overhead = metadata
            .checked_add(Bytes::owner_overhead_bytes())
            .ok_or(Error::Overflow)?;
        require(
            pool,
            self.storage()?
                .checked_add(lookahead)
                .ok_or(Error::Overflow)?,
            overhead,
        )?;
        let charge = pool.reserve(metadata)?;
        let GroupPhase::Copying(joined) = std::mem::replace(&mut self.phase, GroupPhase::Sealed)
        else {
            return Err(Error::Internal("E-AC-3 group output buffer"));
        };
        match joined.buffer.freeze() {
            Ok(bytes) => {
                let Some(frames) = self.dependents.take() else {
                    return Err(Error::Internal("E-AC-3 group source table"));
                };
                Ok(Some(Ac3AccessUnit {
                    first: self.first,
                    bytes,
                    dependents: Some(Shared::new(frames, charge)),
                }))
            }
            Err(error) => {
                self.phase = GroupPhase::Copying(GroupCopy {
                    buffer: error.value,
                    ..joined
                });
                Err(error.error)
            }
        }
    }
}

// The local transition needs both charges. Other pool charges can still cause
// backpressure and may be released by the caller.
fn require(pool: &Budget, retained: usize, additional: usize) -> Result<()> {
    let requested = Budget::control_storage_bytes()
        .checked_add(retained)
        .and_then(|n| n.checked_add(additional))
        .ok_or(Error::Overflow)?;
    if requested > pool.limit() {
        return Err(Error::Limit {
            requested,
            maximum: pool.limit(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use triergon_framing::ac3;

    const FRAME_BYTES: usize = 32;
    const GROUP_BYTES: usize = 2 * FRAME_BYTES;

    fn syncframe(dependent: bool) -> [u8; FRAME_BYTES] {
        let mut frame = [0; FRAME_BYTES];
        frame[..8].copy_from_slice(&[0x0b, 0x77, 0, 15, 0xb5, 0x87, 0xc0, 0]);
        if dependent {
            frame[2] = 0x40;
        }
        frame
    }

    fn group(pool: &Budget) -> Group {
        let frame = syncframe(false);
        let first = Ac3FrameFacts {
            source: SourceId(0),
            generation: 1,
            offset: 0,
            header: ac3::probe_header(&frame).unwrap(),
        };
        let primary = Bytes::copy_from_slice(pool, &frame).unwrap();
        let frame = syncframe(true);
        let mut dependents = BudgetVec::new(pool);
        dependents.try_reserve_exact(1).unwrap();
        dependents
            .try_push(DependentSyncframe {
                facts: Ac3FrameFacts {
                    offset: FRAME_BYTES as u64,
                    header: ac3::probe_header(&frame).unwrap(),
                    ..first
                },
                pending_bytes: Some(Bytes::copy_from_slice(pool, &frame).unwrap()),
            })
            .unwrap();
        let source_storage = primary.retained_storage_bytes()
            + dependents.as_slice()[0]
                .pending_bytes
                .as_ref()
                .unwrap()
                .retained_storage_bytes();
        Group {
            phase: GroupPhase::Sealed,
            first,
            current_blocks: first.header.blocks,
            blocks: first.header.blocks,
            dependent_count: 1,
            expected_dependents: None,
            primary: Some(primary),
            dependents: Some(dependents),
            length: GROUP_BYTES as u32,
            source_storage: u32::try_from(source_storage).unwrap(),
        }
    }

    #[test]
    fn first_dependent_survives_table_reservation_backpressure() {
        let pool = Budget::new(4096).unwrap();
        let mut framer = Ac3FrameReader::new(
            &pool,
            SourceId(0),
            SourceCapabilities {
                length: None,
                random_access: false,
            },
            Ac3StreamSelection::Eac3Only,
            Ac3FrameLimits {
                maximum_frame_bytes: FRAME_BYTES,
                maximum_frames: 2,
                maximum_input_window: GROUP_BYTES,
            },
        )
        .unwrap();
        let input = [syncframe(false), syncframe(true)].concat();
        let request = framer.request();
        let bytes = Bytes::copy_from_slice(&pool, &input).unwrap();
        framer
            .provide_owned(
                InputWindow::new(request.source, request.token, request.offset, bytes).unwrap(),
            )
            .unwrap();
        let mut work = WorkBudget::new(1024);
        let cancel = AtomicBool::new(false);
        let [first, dependent] = std::array::from_fn(|_| {
            let Step::Ready(frame) = framer.step(&mut work, &cancel).unwrap() else {
                panic!("complete syncframe");
            };
            frame
        });
        let mut group = Group::new(first).unwrap();
        let facts = dependent.facts();
        let backing = dependent.bytes().as_ptr();
        let mut pending = Some(dependent);
        let before = pool.used();
        let pressure = pool.reserve(pool.available()).unwrap();
        assert_eq!(
            group
                .append(&pool, &mut pending, Member::Dependent(0), GROUP_BYTES)
                .unwrap_err(),
            Error::Backpressure(triergon_core::Backpressure {
                requested: size_of::<DependentSyncframe>(),
                available: 0,
            })
        );
        assert_eq!(pending.as_ref().unwrap().facts(), facts);
        assert_eq!(pool.available(), 0);
        drop(pressure);
        assert_eq!(pool.used(), before);

        group
            .append(&pool, &mut pending, Member::Dependent(0), GROUP_BYTES)
            .unwrap();
        assert!(pending.is_none());
        let frame = &group.dependents.as_ref().unwrap().as_slice()[0];
        assert_eq!(frame.facts, facts);
        assert_eq!(frame.pending_bytes.as_ref().unwrap().as_ptr(), backing);
        assert_eq!(pool.used(), before + size_of::<DependentSyncframe>());
        drop((group, framer));
        assert_eq!(pool.used(), Budget::control_storage_bytes());
    }

    #[test]
    fn materialization_distinguishes_storage_limit_from_retryable_pressure() {
        let cancel = AtomicBool::new(false);
        let lookahead = FRAME_BYTES + Bytes::owner_overhead_bytes();
        let minimum = Budget::control_storage_bytes()
            + size_of::<DependentSyncframe>()
            + 3 * lookahead
            + GROUP_BYTES;
        let small = Budget::new(minimum - 1).unwrap();
        let staged_small = Bytes::copy_from_slice(&small, &[0; FRAME_BYTES]).unwrap();
        let mut short = group(&small);
        assert_eq!(
            short
                .materialize(
                    &small,
                    Some(&staged_small),
                    &mut WorkBudget::new(1),
                    &cancel
                )
                .unwrap_err(),
            Error::Limit {
                requested: minimum,
                maximum: minimum - 1
            }
        );
        assert!(matches!(short.phase, GroupPhase::Sealed));

        let pool = Budget::new(minimum).unwrap();
        let staged = Bytes::copy_from_slice(&pool, &[0; FRAME_BYTES]).unwrap();
        let mut group = group(&pool);
        let pressure = pool.reserve(1).unwrap();
        for _ in 0..2 {
            assert_eq!(
                group
                    .materialize(&pool, Some(&staged), &mut WorkBudget::new(1), &cancel)
                    .unwrap_err(),
                Error::Backpressure(triergon_core::Backpressure {
                    requested: GROUP_BYTES,
                    available: GROUP_BYTES - 1
                })
            );
            assert!(matches!(group.phase, GroupPhase::Sealed));
        }
        drop(pressure);
        assert!(
            group
                .materialize(&pool, Some(&staged), &mut WorkBudget::new(1), &cancel)
                .unwrap()
                .is_none()
        );
        let expected = [
            group.primary.as_ref().unwrap().as_ref(),
            group.dependents.as_ref().unwrap().as_slice()[0]
                .pending_bytes
                .as_ref()
                .unwrap()
                .as_ref(),
        ]
        .concat();
        assert!(
            group
                .materialize(
                    &pool,
                    Some(&staged),
                    &mut WorkBudget::new(GROUP_BYTES as u64),
                    &cancel,
                )
                .unwrap()
                .is_none()
        );
        assert!(group.primary.is_none());
        assert!(
            group.dependents.as_ref().unwrap().as_slice()[0]
                .pending_bytes
                .is_none()
        );
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(
            group
                .materialize(&pool, Some(&staged), &mut WorkBudget::new(0), &cancel)
                .unwrap_err(),
            Error::Cancelled
        );
        cancel.store(false, Ordering::Relaxed);
        let metadata = Shared::<BudgetVec<DependentSyncframe>>::allocation_bytes().unwrap();
        let pressure = pool.reserve(pool.available() - metadata).unwrap();
        assert_eq!(
            group
                .materialize(&pool, Some(&staged), &mut WorkBudget::new(1), &cancel)
                .unwrap_err(),
            Error::Backpressure(triergon_core::Backpressure {
                requested: Bytes::owner_overhead_bytes(),
                available: 0
            })
        );
        drop(pressure);
        let joined = group
            .materialize(&pool, Some(&staged), &mut WorkBudget::new(1), &cancel)
            .unwrap()
            .unwrap();
        assert_eq!(joined.bytes().as_ref(), expected);
        drop((group, joined, staged));
        assert_eq!(pool.used(), Budget::control_storage_bytes());
    }
}
