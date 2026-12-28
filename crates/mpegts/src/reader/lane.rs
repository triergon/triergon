mod aligned_audio;
mod dts_hd;
mod dts_probe;
mod dvb;
mod eac3;
mod loas;
mod mpeg_audio;
mod mpeg_video;
mod pes_storage;
mod unframed_audio;

mod build;
mod fragment;
mod storage;

use super::model::{
    ClockContext, PacketData, PayloadSources, ProgramMapEvent, Shared, UnframedData,
};
use super::seek::{PictureDelivery, SeekProbe};
use super::{
    Ac3AccessUnit, AccessUnit, AudioEofPolicy, DtsAudioFrame, DtsExtensionFrame, FramedSource,
    LoasFrame, PacketClock, PayloadSource, PesSource, ReaderConfig, Track,
};
use super::{LatmPes, UnframedAudioPolicy, UnframedVideoPolicy};
use crate::clock::{SourceTimePolicy, source_timestamp};
use crate::compat::adts::PacketPolicy;
use crate::compat::latm;
use crate::pes::stream_id;
use crate::psi::{CodecIdentification, DescriptorNamespace, stream_type};
use crate::psi::{PrivateAudioCarriage, PrivateAudioDescriptors};
use crate::stream::{StorageItem, TransportStorageCursor};
use crate::{SourceEpochs, table_storage};
use build::{Build, BuildUnit};
use fragment::{
    FragmentKind, FragmentStorage, Incomplete, ResidueScan, UnframedKind, VideoResidueScan,
};
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
pub(super) use storage::{FramedCopy, NoCause, StorageScan};
use triergon_core::container::CodecId;
use triergon_core::{
    Budget, BudgetVec, Bytes, Charged, Error, InputRequest, InputWindow, Refused, Result,
    SourceCapabilities, SourceId, SourceLocation, Step, Time, WorkBudget,
};
use triergon_framing::nal::ANNEX_B_LEADING_BYTES;
use triergon_framing::{
    aac::{AacAdtsCarrierLimits, AacAdtsCarrierReader, AacAdtsStreamLimits, AacAdtsStreamReader},
    ac3::{Ac3FrameLimits, Ac3FrameReader, Ac3StreamSelection},
    dts,
    nal::{Codec, RawAccessUnit, RawAnnexBReader},
};

/// The access-unit reader of a lane's track.
///
/// The video reader, six times the size of the next, is boxed and charged on its own, so a
/// lane moves and rebuilds without copying it. The explicit tag byte keeps each dispatch a
/// byte load; without it the enum takes a niche in the largest audio reader and decodes the
/// tag on every step.
#[expect(
    clippy::large_enum_variant,
    reason = "the audio and subtitle readers stay inline in the charged lane table"
)]
#[repr(u8)]
enum Framer {
    Bytes(ByteFramer),
    MpegVideo(mpeg_video::Reader),
    LatmPes,
    Dvb(dvb::Reader),
}

#[expect(
    clippy::large_enum_variant,
    reason = "keep E-AC-3 state inline in the charged lane table"
)]
enum ByteFramer {
    Video(Charged<Box<RawAnnexBReader>>),
    Adts(AacAdtsStreamReader),
    AdtsFragments(AacAdtsCarrierReader),
    Loas(aligned_audio::Reader<3, ()>),
    MpegAudio(mpeg_audio::Reader),
    Dts(aligned_audio::Reader<15, Time>),
    DtsHd(dts_hd::Reader),
    DtsExtension(dts_hd::ExtensionReader),
    Ac3(Ac3FrameReader),
    Eac3(eac3::Reader),
}

impl Framer {
    /// Storage the reader retains between inputs, its own box included.
    fn retained_storage(&self) -> Result<usize> {
        Ok(match self {
            // The boxed reader's own charge, then the units it holds between inputs.
            Self::Bytes(ByteFramer::Video(reader)) => reader
                .charged_bytes()
                .checked_add(reader.input_wait_storage()?.0)
                .ok_or(Error::Overflow)?,
            Self::Bytes(ByteFramer::Adts(reader)) => reader.input_wait_buffer_capacity(),
            Self::Bytes(ByteFramer::AdtsFragments(reader)) => reader.input_wait_buffer_capacity(),
            Self::Bytes(ByteFramer::Loas(reader)) => reader.input_wait_buffer_capacity(),
            Self::Bytes(ByteFramer::MpegAudio(reader)) => reader.input_wait_buffer_capacity()?,
            Self::Bytes(ByteFramer::Dts(reader)) => reader.input_wait_buffer_capacity(),
            Self::Bytes(ByteFramer::DtsHd(reader)) => reader.input.input_wait_buffer_capacity(),
            Self::Bytes(ByteFramer::DtsExtension(reader)) => {
                reader.input.input_wait_buffer_capacity()
            }
            Self::Bytes(ByteFramer::Ac3(reader)) => reader.input_wait_buffer_capacity(),
            Self::Bytes(ByteFramer::Eac3(reader)) => reader.input_wait_storage()?,
            // Direct PES carriages do not keep a pending unit between inputs.
            Self::LatmPes | Self::Dvb(_) | Self::MpegVideo(_) => 0,
        })
    }

    fn input_wait_backing(&self, index: usize) -> Result<Option<&Bytes>> {
        Ok(match self {
            Self::Bytes(ByteFramer::Video(reader)) => reader
                .input_wait_storage()?
                .1
                .get(index)
                .map(triergon_framing::nal::NalUnit::bytes),
            Self::Bytes(ByteFramer::Eac3(reader)) => reader.input_wait_backing(index),
            _ => None,
        })
    }

    fn new(pool: &Budget, track: &Track, limits: ReaderConfig) -> Result<Self> {
        // Private concatenated elementary view, never an external source request.
        let source = SourceId(0);
        let caps = SourceCapabilities {
            length: None,
            random_access: false,
        };
        let stream = track.stream();
        let namespace = stream.descriptor_namespace();
        match stream.stream_type {
            stream_type::MPEG1_VIDEO | stream_type::MPEG2_VIDEO => {
                Ok(Self::MpegVideo(mpeg_video::Reader::default()))
            }
            kind @ (stream_type::H264 | stream_type::HEVC) => {
                Ok(Self::Bytes(ByteFramer::Video(Charged::boxed(
                    pool,
                    RawAnnexBReader::new(
                        pool,
                        if kind == stream_type::H264 {
                            Codec::Avc
                        } else {
                            Codec::Hevc
                        },
                        source,
                        caps,
                        limits.video,
                    )?,
                )?)))
            }
            stream_type::AAC_ADTS if limits.adts_packet_policy == PacketPolicy::ReportFragments => {
                Ok(Self::Bytes(ByteFramer::AdtsFragments(
                    triergon_framing::compat::adts::for_parser_packets(
                        pool,
                        source,
                        caps,
                        AacAdtsCarrierLimits {
                            maximum_packet_bytes: limits.maximum_audio_frame_bytes,
                            maximum_packets: limits.framer_output_limit(),
                            maximum_input_window: limits.elementary_input_window,
                        },
                    )?,
                )))
            }
            stream_type::AAC_ADTS => Ok(Self::Bytes(ByteFramer::Adts(AacAdtsStreamReader::new(
                pool,
                source,
                caps,
                AacAdtsStreamLimits {
                    maximum_frame_bytes: limits.maximum_audio_frame_bytes,
                    maximum_frames: limits.framer_output_limit(),
                    maximum_input_window: limits.elementary_input_window,
                },
            )?))),
            stream_type::AAC_LATM
                if limits.latm_packet_policy == latm::PacketPolicy::PreservePes =>
            {
                Ok(Self::LatmPes)
            }
            // H.222.0 Table 2-34 assigns these streams to ISO/IEC 11172-3
            // and ISO/IEC 13818-3 audio respectively.
            stream_type::MPEG1_AUDIO | stream_type::MPEG2_AUDIO => {
                Ok(Self::Bytes(ByteFramer::MpegAudio(mpeg_audio::Reader::new(
                    pool,
                    source,
                    caps,
                    limits.maximum_audio_frame_bytes,
                    limits.elementary_input_window,
                )?)))
            }
            stream_type::AAC_LATM => Ok(Self::Bytes(ByteFramer::Loas(aligned_audio::Reader::new(
                pool,
                source,
                caps,
                limits.maximum_audio_frame_bytes,
                limits.elementary_input_window,
            )?))),
            stream_type::PES_PRIVATE_DATA
                if stream.codec_identification() == CodecIdentification::DvbSubtitles =>
            {
                Ok(Self::Dvb(dvb::Reader::new(limits.dvb_subtitle_tail_policy)))
            }
            stream_type::PES_PRIVATE_DATA
                if track.unlabelled_dts_core || stream.codec() == Some(CodecId::Dts) =>
            {
                if !track.unlabelled_dts_core
                    && stream.dvb_descriptor_codec() != Some(CodecId::Dts)
                    && let Some(descriptor) = stream.dvb_dts_hd()?
                {
                    if descriptor.core.is_none() {
                        return Ok(Self::Bytes(ByteFramer::DtsExtension(
                            dts_hd::ExtensionReader::new(
                                pool,
                                source,
                                caps,
                                limits.maximum_dts_hd_pes_bytes,
                                limits.elementary_input_window,
                                descriptor,
                            )?,
                        )));
                    }
                    Ok(Self::Bytes(ByteFramer::DtsHd(dts_hd::Reader::new(
                        pool,
                        source,
                        caps,
                        limits.maximum_dts_hd_pes_bytes,
                        limits.elementary_input_window,
                        descriptor,
                    )?)))
                } else {
                    Ok(Self::Bytes(ByteFramer::Dts(aligned_audio::Reader::new(
                        pool,
                        source,
                        caps,
                        limits.maximum_audio_frame_bytes,
                        limits.elementary_input_window,
                    )?)))
                }
            }
            stream_type::PES_PRIVATE_DATA if matches!(namespace, DescriptorNamespace::Dvb) => {
                let descriptors = PrivateAudioDescriptors {
                    program: track.program_map().program_descriptors.as_ref(),
                    elementary: stream.descriptor_bytes.as_ref(),
                };
                let carriage = PrivateAudioCarriage::from_dvb_pmt(descriptors, limits.transport)?;
                if carriage == PrivateAudioCarriage::DvbEac3Tag {
                    Ok(Self::Bytes(ByteFramer::Eac3(eac3::Reader::new(
                        pool, track, limits, source, caps,
                    )?)))
                } else {
                    Self::ac3(pool, limits, source, caps)
                }
            }
            stream_type::ATSC_AC3 if namespace == DescriptorNamespace::Atsc => {
                Self::ac3(pool, limits, source, caps)
            }
            stream_type::ATSC_EAC3 if namespace == DescriptorNamespace::Atsc => Ok(Self::Bytes(
                ByteFramer::Eac3(eac3::Reader::new(pool, track, limits, source, caps)?),
            )),
            _ => Err(Error::Unsupported(
                "MPEG-TS carriage has no admitted access-unit framer",
            )),
        }
    }
    fn ac3(
        pool: &Budget,
        limits: ReaderConfig,
        source: SourceId,
        caps: SourceCapabilities,
    ) -> Result<Self> {
        Ok(Self::Bytes(ByteFramer::Ac3(Ac3FrameReader::new(
            pool,
            source,
            caps,
            Ac3StreamSelection::Ac3Only,
            Ac3FrameLimits {
                maximum_frame_bytes: limits.maximum_audio_frame_bytes,
                maximum_frames: limits.framer_output_limit(),
                maximum_input_window: limits.elementary_input_window,
            },
        )?)))
    }
}

fn map_frame_step<T, U>(step: Step<T>, frame: impl FnOnce(T) -> U) -> Step<U> {
    match step {
        Step::Ready(unit) => Step::Ready(frame(unit)),
        Step::Yield => Step::Yield,
        Step::NeedInput(request) => Step::NeedInput(request),
        Step::End(location) => Step::End(location),
        Step::Backpressure(never) => match never {},
    }
}

impl ByteFramer {
    fn is_audio(&self) -> bool {
        matches!(
            self,
            Self::Adts(_)
                | Self::Loas(_)
                | Self::MpegAudio(_)
                | Self::Dts(_)
                | Self::DtsHd(_)
                | Self::DtsExtension(_)
                | Self::Ac3(_)
                | Self::Eac3(_)
        )
    }
    fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<AccessUnit<RawAccessUnit>>> {
        Ok(match self {
            Self::Video(reader) => map_frame_step(reader.step(work, cancel)?, AccessUnit::Video),
            Self::Adts(reader) => map_frame_step(reader.step(work, cancel)?, AccessUnit::Adts),
            Self::Loas(reader) => {
                map_frame_step(reader.step(work, cancel, loas::parse)?, |frame| {
                    AccessUnit::Loas(LoasFrame {
                        bytes: frame.bytes,
                        offset: frame.offset,
                    })
                })
            }
            Self::MpegAudio(reader) => {
                map_frame_step(reader.step(work, cancel)?, AccessUnit::MpegAudio)
            }
            Self::Dts(reader) => map_frame_step(
                reader.step(work, cancel, |prefix| {
                    let header = dts::probe_core_header(prefix)?;
                    Ok((header.window, header.frame_bytes))
                })?,
                |frame| {
                    AccessUnit::Dts(DtsAudioFrame {
                        core_bytes: frame.bytes.len(),
                        bytes: frame.bytes,
                        offset: frame.offset,
                        duration: frame.header,
                    })
                },
            ),
            Self::DtsHd(reader) => map_frame_step(reader.step(work, cancel)?, AccessUnit::Dts),
            Self::DtsExtension(reader) => {
                map_frame_step(reader.step(work, cancel)?, AccessUnit::DtsExtension)
            }
            Self::AdtsFragments(reader) => map_frame_step(reader.step(work, cancel)?, |carrier| {
                match carrier.into_selected_frame() {
                    Ok(frame) => AccessUnit::Adts(frame),
                    Err(fragment) => AccessUnit::AdtsFragment(fragment),
                }
            }),
            Self::Ac3(reader) => map_frame_step(reader.step(work, cancel)?, |frame| {
                AccessUnit::Ac3(Ac3AccessUnit::single(frame))
            }),
            Self::Eac3(reader) => map_frame_step(reader.step(work, cancel)?, AccessUnit::Ac3),
        })
    }
    fn provide(&mut self, window: InputWindow) -> Result<()> {
        match self {
            Self::Video(reader) => reader.provide_owned(window),
            Self::Adts(reader) => reader.provide_owned(window),
            Self::Loas(reader) => reader.provide(window),
            Self::MpegAudio(reader) => reader.provide(window),
            Self::Dts(reader) => reader.provide(window),
            Self::DtsHd(reader) => reader.input.provide(window),
            Self::DtsExtension(reader) => reader.input.provide(window),
            Self::AdtsFragments(reader) => reader.provide_owned(window),
            Self::Ac3(reader) => reader.provide_owned(window),
            Self::Eac3(reader) => reader.provide(window),
        }
    }
    fn finish(&mut self, request: InputRequest) -> Result<()> {
        match self {
            Self::Video(reader) => reader.finish(request.source, request.token),
            Self::Adts(reader) => reader.finish(request.source, request.token),
            Self::Loas(reader) => reader.finish(request),
            Self::MpegAudio(reader) => reader.finish(request),
            Self::Dts(reader) => reader.finish(request),
            Self::DtsHd(reader) => reader.input.finish(request),
            Self::DtsExtension(reader) => reader.input.finish(request),
            Self::AdtsFragments(reader) => reader.finish(request.source, request.token),
            Self::Ac3(reader) => reader.finish(request.source, request.token),
            Self::Eac3(reader) => reader.finish(request),
        }
    }
}

struct Piece {
    range: Range<u64>,
    source: PesSource,
    clock: ClockContext,
    serial: u64,
}

/// A position within the immutable spans of one admitted PES.
#[derive(Default)]
struct SpanCursor {
    span: usize,
    offset: usize,
}

impl SpanCursor {
    /// Charge the prefix of this span still under the cursor. The caller
    /// advances only once its use of those bytes succeeds.
    #[inline(always)]
    fn take<'a>(&self, span: &'a [u8], maximum: usize, work: &mut WorkBudget) -> Option<&'a [u8]> {
        let count = work.take((span.len() - self.offset).min(maximum) as u64) as usize;
        (count != 0).then(|| &span[self.offset..self.offset + count])
    }

    #[inline(always)]
    fn advance(&mut self, count: usize, span_len: usize) {
        self.offset += count;
        if self.offset == span_len {
            self.next_span();
        }
    }

    #[inline(always)]
    fn next_span(&mut self) {
        self.span += 1;
        self.offset = 0;
    }
}

/// Whether a PES can join a lane.
enum Prepared {
    /// The lane frames nothing from it.
    Ignored,
    /// The work grant is spent.
    Yield,
    /// Its piece is reserved and covers the lane's bytes up to `end`.
    Piece { end: u64, serial: u64 },
}

pub(super) enum LaneStep {
    Packet(FramedSource),
    PictureProbe(SeekProbe),
    /// An unframed video run, copied and ready to report.
    UnframedVideo(Shared<UnframedData>),
    LatmPes(LatmPes),
    /// The opaque PES of a private-audio carriage, copied and ready to report.
    UnframedAudio(Shared<UnframedData>, PrivateAudioCarriage),
    NeedPayload,
    Yield,
    End,
    DeferredFragment,
}

#[derive(Clone, Copy)]
pub(super) enum PesRun {
    Idle,
    BeforeBoundary(SourceLocation),
    Active(SourceEpochs, u64),
}

#[cfg_attr(target_pointer_width = "64", repr(C))]
pub(super) struct Lane {
    limits: ReaderConfig,
    build: Option<Build>,
    incomplete: Option<Incomplete>,
    pub run: PesRun,
    framer: Option<Framer>,
    input: Option<SpanCursor>,
    residue: Option<ResidueScan>,
    pieces: BudgetVec<Piece>,
    pub track: Track,
    pub unsupported: Option<Error>,
    pool: Budget,
    supplied: u64,
    serial: u64,
    last_anchor: u64,
    retire: usize,
    retire_credit: usize,
    completed: usize,
    published: u64,
    eof: bool,
    probe: Option<dts_probe::Probe>,
}
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Lane>() == 2272 && align_of::<Lane>() == 16);

impl Lane {
    pub(super) fn copies_framed_video(&self) -> bool {
        self.build.as_ref().and_then(Build::video_copy).is_some()
    }

    pub(super) fn is_probing_dts(&self) -> bool {
        self.probe.is_some()
    }

    pub(super) fn new(
        pool: &Budget,
        track: Track,
        limits: ReaderConfig,
        frame: bool,
    ) -> Result<Self> {
        let mut track = track;
        if limits.probe_unlabelled_dts_core
            && !limits.unlabelled_dts_core.is_some_and(|selection| {
                selection.program == track.program() && selection.pid == track.stream().pid
            })
        {
            track.unlabelled_dts_core = false;
        }
        let (framer, unsupported, residue) = if frame {
            match Framer::new(pool, &track, limits) {
                Ok(framer) => (Some(framer), None, None),
                Err(error @ Error::Unsupported(_)) => {
                    let residue =
                        unframed_audio::Scan::for_track(&track, limits)?.map(ResidueScan::Audio);
                    (None, residue.is_none().then_some(error), residue)
                }
                Err(error) => return Err(error),
            }
        } else {
            (None, None, None)
        };
        let probe = (frame
            && limits.probe_unlabelled_dts_core
            && !track.unlabelled_dts_core
            && dts_probe::eligible(&track))
        .then(dts_probe::Probe::default);
        Ok(Self {
            track,
            unsupported,
            probe,
            framer,
            pool: pool.clone(),
            limits,
            input: None,
            pieces: BudgetVec::new(pool),
            build: None,
            incomplete: None,
            residue,
            supplied: 0,
            serial: 0,
            last_anchor: 0,
            retire: 0,
            retire_credit: 0,
            eof: false,
            completed: 0,
            published: 0,
            run: PesRun::Idle,
        })
    }
    pub(super) fn unpublished(&self) -> Option<Range<u64>> {
        (self.published < self.supplied).then_some(self.published..self.supplied)
    }

    /// Resume an independently framed PES with its proved original private
    /// coordinates, output bounds and one-use PES anchor numbering.
    pub(super) fn resume_independent(
        &mut self,
        offset: u64,
        frames: usize,
        nals: usize,
        map: Shared<ProgramMapEvent>,
    ) -> Result<()> {
        if self.supplied != 0 || self.serial != 0 || self.completed != 0 {
            return Err(Error::SourceMismatch);
        }
        match &mut self.framer {
            Some(Framer::Bytes(ByteFramer::MpegAudio(framer))) if nals == 0 => {
                framer.resume_at(offset, self.limits.elementary_input_window)?;
            }
            Some(Framer::Bytes(ByteFramer::Video(framer))) => framer.resume_at(offset, nals)?,
            _ => return Err(Error::SourceMismatch),
        }
        self.supplied = offset;
        self.published = offset;
        self.serial = frames as u64;
        self.last_anchor = frames as u64;
        self.completed = frames;
        self.track.source = map;
        Ok(())
    }
    pub(super) fn has_incomplete(&self) -> bool {
        self.incomplete.is_some()
    }
    /// Whether the lane holds an unframed run that the end of its byte run publishes: PES
    /// payload no framer accepted, scanned or on its way out as a fragment.
    pub(super) fn holds_unframed_run(&self) -> bool {
        (self.residue.is_some() && !self.pieces.is_empty())
            || matches!(
                self.incomplete,
                Some(Incomplete {
                    kind: FragmentKind::Unframed(_),
                    ..
                })
            )
            || matches!(
                self.build,
                Some(Build {
                    unit: BuildUnit::Unframed { .. },
                    ..
                })
            )
    }
    pub(super) fn set_reader_storage(&mut self, bytes: usize) -> Result<()> {
        let Some(incomplete) = &mut self.incomplete else {
            return Err(Error::Internal("missing MPEG-TS fragment at storage audit"));
        };
        incomplete.reader_storage = FragmentStorage::Audited(bytes);
        Ok(())
    }
    /// Stops treating what the lane holds as an unframed run to publish.
    pub(super) fn abandon_unframed_run(&mut self) {
        self.residue = None;
        self.incomplete = None;
        self.build = None;
    }
    /// Lets the fragment of a run that ends inside the stream be copied before its storage
    /// is audited: the audit runs only if the pool refuses the copy.
    pub(super) fn copy_fragment_unaudited(&mut self) {
        if let Some(incomplete) = &mut self.incomplete {
            incomplete.reader_storage = FragmentStorage::Unaudited;
        }
    }
    /// Whether the fragment is being copied without an audit.
    pub(super) fn copies_unaudited(&self) -> bool {
        matches!(
            self.incomplete,
            Some(Incomplete {
                reader_storage: FragmentStorage::Unaudited,
                bytes: None,
                ..
            })
        )
    }
    /// Admits the PES of `source`: `Ok(None)` once admitted or ignored, `Ok(Some(source))` when
    /// the work grant is spent; a refusal returns the source with the error.
    pub(super) fn push(
        &mut self,
        source: PesSource,
        clock: ClockContext,
        work: &mut WorkBudget,
    ) -> std::result::Result<Option<PesSource>, Refused<PesSource>> {
        let prepared = if self.probe.is_some() {
            self.prepare_probed_piece(source.pes(), work)
        } else {
            self.prepare_piece(source.pes(), work)
        };
        let (end, serial) = match prepared {
            Ok(Prepared::Piece { end, serial }) => (end, serial),
            Ok(Prepared::Ignored) => return Ok(None),
            Ok(Prepared::Yield) => return Ok(Some(source)),
            Err(error) => {
                return Err(Refused {
                    error,
                    value: source,
                });
            }
        };
        let pes = source.pes();
        let payload_len = pes.payload_len;
        let run = PesRun::Active(pes.epochs, pes.byte_run_epoch);
        if let Err(rejected) = self.pieces.try_push(Piece {
            range: self.supplied..end,
            source,
            clock,
            serial,
        }) {
            return Err(Refused {
                error: rejected.error,
                value: rejected.value.source,
            });
        }
        match &mut self.framer {
            Some(Framer::Bytes(ByteFramer::DtsHd(reader))) => reader.input.begin_pes(payload_len),
            Some(Framer::Bytes(ByteFramer::DtsExtension(reader))) => {
                reader.input.begin_pes(payload_len);
            }
            _ => (),
        }
        self.serial = serial;
        self.run = run;
        self.input = self.framer.as_ref().map(|_| SpanCursor::default());
        Ok(None)
    }

    #[cold]
    fn prepare_probed_piece(
        &mut self,
        pes: &crate::pes::Pes,
        work: &mut WorkBudget,
    ) -> Result<Prepared> {
        if let Some(probe) = &mut self.probe {
            match probe.step(pes, work) {
                None => return Ok(Prepared::Yield),
                Some(dts_probe::Verdict::Proved) => {
                    let mut track = self.track.clone();
                    track.unlabelled_dts_core = true;
                    let framer = Framer::new(&self.pool, &track, self.limits)?;
                    self.track = track;
                    self.framer = Some(framer);
                    self.unsupported = None;
                }
                Some(dts_probe::Verdict::Refused) => {
                    self.unsupported = Some(Error::Unsupported(
                        "MPEG-TS private PES does not prove DTS core",
                    ));
                }
            }
            self.probe = None;
        }
        self.prepare_piece(pes, work)
    }

    /// Checks `pes` against the lane, pays its work unit and reserves its piece.
    fn prepare_piece(&mut self, pes: &crate::pes::Pes, work: &mut WorkBudget) -> Result<Prepared> {
        if self.framer.is_none() && self.residue.is_none() {
            return Ok(Prepared::Ignored);
        }
        if self.input.is_some() {
            return Err(Error::Internal("MPEG-TS PES mailbox occupied"));
        }
        match &self.framer {
            Some(Framer::Bytes(ByteFramer::DtsHd(reader))) => reader.input.check_pes(pes, 15)?,
            Some(Framer::Bytes(ByteFramer::DtsExtension(reader))) => {
                reader.input.check_pes(pes, 12)?;
            }
            Some(Framer::Bytes(ByteFramer::Dts(_)))
                if self.track.unlabelled_dts_core
                    && pes.header.stream_id != stream_id::PRIVATE_STREAM_1 =>
            {
                return Err(Error::Invalid("unlabelled DTS core PES stream ID"));
            }
            _ => (),
        }
        let stream_type = self.track.stream().stream_type;
        if !stream_id::AUDIO.contains(&pes.header.stream_id) {
            match stream_type {
                stream_type::MPEG1_AUDIO | stream_type::MPEG2_AUDIO => {
                    return Err(Error::Invalid("MPEG audio PES stream ID"));
                }
                stream_type::AAC_LATM => return Err(Error::Invalid("LATM audio PES stream ID")),
                _ => (),
            }
        }
        if stream_type == stream_type::AAC_LATM
            && pes.payload_len == 0
            && matches!(self.framer, Some(Framer::LatmPes))
        {
            return Ok(Prepared::Ignored);
        }
        if pes.header.stream_id != stream_id::PRIVATE_STREAM_1 {
            if self.track.stream().descriptor_namespace() == DescriptorNamespace::Atsc
                && matches!(stream_type, stream_type::ATSC_AC3 | stream_type::ATSC_EAC3)
            {
                return Err(Error::Invalid("ATSC private audio PES stream ID"));
            }
            if matches!(self.framer, Some(Framer::Bytes(ByteFramer::Eac3(_)))) {
                return Err(Error::Invalid("DVB E-AC-3 PES stream ID"));
            }
        }
        if self.pieces.len() == self.limits.maximum_pes_per_access_unit {
            return Err(Error::Policy("MPEG-TS PES per access unit"));
        }
        if !work.try_charge(1) {
            return Ok(Prepared::Yield);
        }
        let end = self
            .supplied
            .checked_add(u64::try_from(pes.payload_len).map_err(|_| Error::Overflow)?)
            .ok_or(Error::Overflow)?;
        match &self.residue {
            Some(ResidueScan::Video(_)) => self.check_video_residue_extent(end)?,
            Some(ResidueScan::Audio(_)) => unframed_audio::Scan::check_pes(
                pes,
                self.pieces.is_empty(),
                self.limits.maximum_audio_frame_bytes,
            )?,
            None => (),
        }
        self.pieces.try_reserve_exact(1)?;
        let serial = self.serial.checked_add(1).ok_or(Error::Overflow)?;
        Ok(Prepared::Piece { end, serial })
    }
    fn check_video_residue_extent(&self, end: u64) -> Result<()> {
        let size = usize::try_from(end).map_err(|_| Error::Overflow)?;
        let maximum = self.limits.video.maximum_access_unit_bytes;
        if size > maximum {
            return Err(crate::limit(size, maximum));
        }
        Ok(())
    }
    pub(super) fn step(
        &mut self,
        draining: bool,
        picture_delivery: PictureDelivery,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<LaneStep> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if work.remaining() == 0 {
                return Ok(LaneStep::Yield);
            }
            if self.retire != 0 {
                let cost = self.pieces.len() - self.retire_credit;
                self.retire_credit +=
                    usize::try_from(work.take(cost as u64)).map_err(|_| Error::Overflow)?;
                if self.retire_credit != self.pieces.len() {
                    return Ok(LaneStep::Yield);
                }
                self.pieces.as_mut_slice().rotate_left(self.retire);
                self.pieces.truncate(self.pieces.len() - self.retire);
                self.retire = 0;
                self.retire_credit = 0;
                continue;
            }
            // Outlining tail work with typed coalescing added at least 0.129% to a transport workload.
            if self.build.is_some() {
                return self.publish(picture_delivery, work, cancel);
            }
            if self.incomplete.is_some() {
                if let Some(step) = self.copy_fragment(work, cancel)? {
                    return Ok(step);
                }
                continue;
            }
            // A single framing state added at least 0.478% to split PES-header reads.
            if let Some(residue) = &mut self.residue {
                let pieces = self.pieces.as_slice();
                let (ready, kind) = match residue {
                    ResidueScan::Video(scan) => {
                        (scan.step(pieces, work, cancel)?, UnframedKind::Video)
                    }
                    ResidueScan::Audio(scan) => {
                        let [piece] = pieces else {
                            return Err(unframed_audio::NEED_PES);
                        };
                        (
                            scan.step(piece.source.pes(), work, cancel)?,
                            UnframedKind::Audio(scan.carriage),
                        )
                    }
                };
                if !ready {
                    return Ok(LaneStep::Yield);
                }
                let Some(piece) = pieces.last() else {
                    self.residue = None;
                    return Ok(if draining {
                        LaneStep::End
                    } else {
                        LaneStep::NeedPayload
                    });
                };
                self.supplied = piece.range.end;
                if !draining {
                    return Ok(LaneStep::NeedPayload);
                }
                self.residue = None;
                self.eof = true;
                self.incomplete = Some(Incomplete::new(
                    FragmentKind::Unframed(kind),
                    0..self.supplied,
                    &self.pool,
                ));
                continue;
            }
            let Some(framer) = &mut self.framer else {
                if draining && self.eof {
                    if !self.pieces.is_empty() {
                        self.retire = self.pieces.len();
                        continue;
                    }
                    self.pieces = BudgetVec::new(&self.pool);
                }
                return Ok(LaneStep::End);
            };
            let framer = match framer {
                Framer::Bytes(framer) => framer,
                Framer::LatmPes => return self.preserve_latm_pes(draining, work),
                Framer::MpegVideo(reader) => {
                    if self.input.is_some() {
                        let Some(unit) = reader.step(
                            &self.pieces,
                            self.track.stream().stream_type,
                            work,
                            cancel,
                        )?
                        else {
                            return Ok(LaneStep::Yield);
                        };
                        let end = unit.range.end;
                        self.start_build(AccessUnit::MpegVideo(unit))?;
                        self.supplied = end;
                        self.input = None;
                        continue;
                    }
                    return Ok(if draining {
                        LaneStep::End
                    } else {
                        LaneStep::NeedPayload
                    });
                }
                Framer::Dvb(reader) => {
                    if self.input.is_some() {
                        self.supplied = match reader.step(&self.pieces, work, cancel)? {
                            dvb::Scan::Yield => return Ok(LaneStep::Yield),
                            dvb::Scan::Empty { pes_end } => {
                                self.published = pes_end;
                                self.retire = self.pieces.len();
                                pes_end
                            }
                            dvb::Scan::Unit(unit) => {
                                let end = unit.pes_end;
                                self.start_build(AccessUnit::DvbSubtitle(unit))?;
                                end
                            }
                        };
                        self.input = None;
                        continue;
                    }
                    if draining && self.limits.audio_eof_policy == AudioEofPolicy::Report {
                        self.eof = true;
                        self.framer = None;
                        continue;
                    }
                    return Ok(if draining {
                        LaneStep::End
                    } else {
                        LaneStep::NeedPayload
                    });
                }
            };
            let step = match framer.step(work, cancel) {
                Err(ANNEX_B_LEADING_BYTES)
                    if matches!(framer, ByteFramer::Video(_))
                        && self.completed == 0
                        && self.limits.unframed_video_policy == UnframedVideoPolicy::Report =>
                {
                    let Some(piece) = self.pieces.as_slice().last() else {
                        return Err(ANNEX_B_LEADING_BYTES);
                    };
                    let end = piece.range.end;
                    self.check_video_residue_extent(end)?;
                    // Recheck all retained bytes, including the portion the
                    // framer already read and any unsupplied part of this PES.
                    self.residue = Some(ResidueScan::Video(VideoResidueScan::default()));
                    self.framer = None;
                    self.input = None;
                    continue;
                }
                Err(Error::Truncated)
                    if draining
                        && self.eof
                        && self.input.is_none()
                        && framer.is_audio()
                        && self.limits.audio_eof_policy == AudioEofPolicy::Report =>
                {
                    let maximum = match framer {
                        ByteFramer::Eac3(reader) => reader.maximum_incomplete_bytes(),
                        ByteFramer::DtsHd(_) | ByteFramer::DtsExtension(_) => {
                            self.limits.maximum_dts_hd_pes_bytes
                        }
                        _ => self.limits.maximum_audio_frame_bytes,
                    };
                    let range = self.unpublished().ok_or(Error::Truncated)?;
                    self.check_output_limit()?;
                    let size =
                        usize::try_from(range.end - range.start).map_err(|_| Error::Overflow)?;
                    if size > maximum {
                        return Err(Error::Limit {
                            requested: size,
                            maximum,
                        });
                    }
                    self.incomplete = Some(Incomplete::new(FragmentKind::Audio, range, &self.pool));
                    self.framer = None;
                    continue;
                }
                result => result?,
            };
            match step {
                Step::Ready(unit) => self.start_build(unit)?,
                Step::Yield => return Ok(LaneStep::Yield),
                Step::End(_) => {
                    if draining
                        && (self.limits.audio_eof_policy == AudioEofPolicy::Report
                            || self.limits.unframed_video_policy == UnframedVideoPolicy::Report
                            || self.limits.unframed_audio_policy == UnframedAudioPolicy::Report)
                    {
                        self.framer = None;
                        continue;
                    }
                    return Ok(LaneStep::End);
                }
                Step::NeedInput(request) => {
                    if request.offset != self.supplied {
                        return Err(Error::Internal("MPEG-TS elementary input offset"));
                    }
                    if let Some(input) = &mut self.input {
                        // Retiring a consumed prefix leaves the current PES at
                        // the tail until its final byte has been handed off.
                        let Some(piece) = self.pieces.as_slice().last() else {
                            self.input = None;
                            continue;
                        };
                        let pes = piece.source.pes();
                        let mut request = request;
                        loop {
                            let Some(span) = pes.spans().get(input.span) else {
                                self.input = None;
                                break;
                            };
                            if !work.try_charge(1) {
                                return Ok(LaneStep::Yield);
                            }
                            if let ByteFramer::Eac3(reader) = framer
                                && input.span == 0
                                && input.offset == 0
                                && reader.provide_complete(&request, pes, work, cancel)?
                            {
                                self.supplied = piece.range.end;
                                self.input = None;
                                break;
                            }
                            let payload = span.as_ref();
                            let length = payload.len();
                            let count = (length - input.offset).min(request.maximum);
                            if count == 0 {
                                return Err(Error::Internal("empty MPEG-TS payload span"));
                            }
                            let end = self
                                .supplied
                                .checked_add(count as u64)
                                .ok_or(Error::Overflow)?;
                            let range = input.offset..input.offset + count;
                            let appended = match framer {
                                ByteFramer::Video(reader) => reader.append_payload(
                                    &request,
                                    &payload[range.clone()],
                                    work,
                                    cancel,
                                )?,
                                ByteFramer::Loas(reader) => reader.append_payload(
                                    &request,
                                    &payload[range.clone()],
                                    work,
                                    cancel,
                                )?,
                                _ => false,
                            };
                            if !appended {
                                let bytes = span.payload_bytes()?;
                                let bytes = if count == length {
                                    bytes
                                } else {
                                    bytes.into_slice(range)?
                                };
                                framer.provide(InputWindow::new(
                                    request.source,
                                    request.token,
                                    request.offset,
                                    bytes,
                                )?)?;
                            }
                            self.supplied = end;
                            input.advance(count, length);
                            if !appended {
                                break;
                            }
                            request.offset = end;
                        }
                    } else if draining {
                        if self.eof {
                            return Err(Error::Internal(
                                "MPEG-TS framer requested input after EOF",
                            ));
                        }
                        if !work.try_charge(1) {
                            return Ok(LaneStep::Yield);
                        }
                        framer.finish(request)?;
                        self.eof = true;
                    } else {
                        return Ok(LaneStep::NeedPayload);
                    }
                }
            }
        }
    }
    // Keep incomplete-tail copy and publication out of the byte-framing loop.
    #[inline(never)]
    fn copy_fragment(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<LaneStep>> {
        let Some(incomplete) = self.incomplete.as_mut() else {
            return Ok(None);
        };
        let Some(reader_storage) = incomplete.reader_storage.bytes() else {
            return Ok(Some(LaneStep::DeferredFragment));
        };
        let Some(bytes) = incomplete.copy(reader_storage, self.pieces.as_slice(), work, cancel)?
        else {
            return Ok(Some(LaneStep::Yield));
        };
        let reserved = (|| {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(None);
            }
            let mut origins = BudgetVec::new(&self.pool);
            origins.try_reserve_exact(incomplete.origins)?;
            Ok(Some(origins))
        })();
        let origins = match reserved {
            Ok(Some(origins)) => origins,
            result => {
                incomplete.bytes = Some(bytes);
                return result.map(|_| Some(LaneStep::Yield));
            }
        };
        let unit = match incomplete.kind {
            FragmentKind::Audio => BuildUnit::Packet(
                AccessUnit::IncompleteAudio {
                    range: incomplete.range.clone(),
                    bytes,
                    reason: Error::Truncated,
                },
                PayloadSources::Table(origins),
            ),
            FragmentKind::Unframed(kind) => BuildUnit::Unframed {
                kind,
                range: incomplete.range.clone(),
                bytes,
                sources: origins,
            },
        };
        self.incomplete = None;
        self.build = Some(Build::with_unit(unit, &self.pool, self.last_anchor));
        Ok(None)
    }

    fn check_output_limit(&self) -> Result<()> {
        if self
            .limits
            .maximum_access_units
            .is_some_and(|limit| self.completed >= limit.get())
        {
            return Err(Error::Policy("MPEG-TS access unit count"));
        }
        Ok(())
    }

    fn preserve_latm_pes(&mut self, draining: bool, work: &mut WorkBudget) -> Result<LaneStep> {
        let Some(piece) = self.pieces.as_slice().last() else {
            return Ok(if draining {
                LaneStep::End
            } else {
                LaneStep::NeedPayload
            });
        };
        if !work.try_charge(1) {
            return Ok(LaneStep::Yield);
        }
        self.check_output_limit()?;
        let packet = LatmPes::new(
            self.track.clone(),
            piece.source.clone(),
            piece.clock.key,
            piece.clock.quarantined,
        );
        self.supplied = piece.range.end;
        self.published = piece.range.end;
        self.last_anchor = piece.serial;
        self.retire = self.pieces.len();
        self.completed = self.completed.saturating_add(1);
        self.input = None;
        Ok(LaneStep::LatmPes(packet))
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod incomplete_audio_tests;
