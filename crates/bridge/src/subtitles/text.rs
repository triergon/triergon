//! Text subtitles as cues: [`TextBridge`] takes one complete packet or document of a
//! track at a time and reports the cues the text extractor of `triergon-subtitles`
//! reads from it.
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{
    Budget, BudgetVec, Bytes, Error, Result, SourceId, SourceLocation, Time, WorkBudget,
};
use triergon_playback::{Event, Output, mp4::Mp4Packet};
use triergon_subtitles::text::{self, Input, Packet, PacketOutcome, RawClock, Receiver, Timing};
#[derive(Clone, Debug)]
enum Record {
    Mp4(Mp4Packet),
    Matroska(triergon_matroska::TypedPacket),
    Document(Input),
}
/// One text subtitle packet or document, as a [`TextBridge`] takes it.
#[derive(Clone, Debug)]
pub struct TextSource {
    record: Record,
    source: SourceId,
    pool: Budget,
}
/// Where a caption receiver's event comes from.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AssIdentity {
    pub source: SourceId,
    pub generation: u64,
    pub sequence: u64,
}
/// A receiver event's timing from its start in microseconds and display time
/// in milliseconds; `None` where unknown.
pub(crate) fn receiver_timing(start_us: Option<i64>, display_ms: Option<u32>) -> Result<Timing> {
    Ok(Timing::exact(
        start_us
            .map(|us| Time::new(i128::from(us), 1_000_000))
            .transpose()?,
        display_ms
            .map(|ms| Time::new(i128::from(ms), 1_000))
            .transpose()?,
    ))
}
/// An output without a text packet, returned with the reason.
#[derive(Debug)]
pub struct RejectedOutput {
    /// The untouched output, with its storage and delivery scope still attached.
    pub output: Output,
    /// Why it was refused.
    pub error: Error,
}
impl TextSource {
    /// The MP4 or Matroska packet of `output`. Refuses any other event with `Invalid`,
    /// returning the output.
    pub fn from_output(output: Output) -> std::result::Result<Self, RejectedOutput> {
        let record = match output.event() {
            Event::Mp4(triergon_playback::mp4::Mp4Event::Packet(packet)) => {
                Record::Mp4(packet.clone())
            }
            Event::Matroska(triergon_matroska::Event::Packet(packet)) => {
                Record::Matroska(packet.clone())
            }
            _ => {
                return Err(RejectedOutput {
                    output,
                    error: Error::Invalid("text handoff requires complete source packet"),
                });
            }
        };
        let source = output.source_id();
        let pool = output.pool().clone();
        Ok(Self {
            record,
            source,
            pool,
        })
    }
    /// A complete document or receiver event, read as `input` describes it.
    pub fn document(pool: &Budget, input: Input) -> Self {
        Self {
            source: input.source_id,
            pool: pool.clone(),
            record: Record::Document(input),
        }
    }
    /// One ASS event line a caption receiver produced, laid out as a Matroska
    /// `S_TEXT/ASS` block (`ReadOrder,Layer,Style,...,Text`), with its script
    /// `header`: the bridge reports it as an opaque ASS cue.
    pub(crate) fn ass_event(
        pool: &Budget,
        header: &Bytes,
        line: &[u8],
        timing: Timing,
        identity: AssIdentity,
    ) -> Result<Self> {
        let input = Input {
            format: text::Format::OpaqueAss,
            encoding: text::Encoding::Opaque,
            payload: Bytes::copy_from_slice(pool, line)?,
            codec_id: None,
            codec_private: Some(header.clone()),
            charset_label: None,
            addition: None,
            timing,
            source_id: identity.source,
            generation: identity.generation,
            sequence: identity.sequence,
            configuration_epoch: 0,
            container_position: None,
        };
        Ok(Self::document(pool, input))
    }
    /// The MP4 packet, for a source made from one.
    pub fn mp4(&self) -> Option<&Mp4Packet> {
        if let Record::Mp4(p) = &self.record {
            Some(p)
        } else {
            None
        }
    }
    /// The Matroska packet, for a source made from one.
    pub fn matroska(&self) -> Option<&triergon_matroska::TypedPacket> {
        if let Record::Matroska(p) = &self.record {
            Some(p)
        } else {
            None
        }
    }
}
/// One cue with its source.
#[derive(Debug)]
pub struct TextOutput {
    /// The packet or document the cue came from.
    pub source: TextSource,
    /// The cue's text, decoded where it can be, with its input and exact times.
    pub cue: text::Cue,
}
/// One step of a [`TextBridge`].
pub type TextStep = super::ReceiverStep<TextOutput, TextRejection>;
/// A refused source, returned with the reason.
#[derive(Debug)]
pub struct TextRejection {
    /// Returns ownership of the original packet or document for caller handling.
    pub source: TextSource,
    /// Why it was refused.
    pub error: Error,
}
#[derive(Clone, Copy, Debug)]
struct Mapping {
    format: text::Format,
    encoding: text::Encoding,
}

impl Mapping {
    fn matroska(codec: &str) -> Result<Self> {
        let (format, encoding) = match codec {
            "S_TEXT/UTF8" => (text::Format::Utf8Packet, text::Encoding::Utf8),
            "S_TEXT/WEBVTT" => (text::Format::MatroskaWebVtt, text::Encoding::Utf8),
            "S_TEXT/ASS" | "S_TEXT/SSA" => (text::Format::OpaqueAss, text::Encoding::Opaque),
            _ => return Err(Error::Unsupported("source text codec mapping")),
        };
        Ok(Self { format, encoding })
    }
}
enum Admission {
    Direct(Input),
    Matroska(Mapping),
}

#[derive(Debug)]
struct TrackText {
    configuration: triergon_matroska::Configuration,
    codec: Bytes,
    private: Bytes,
}

#[derive(Debug)]
struct CopyStage {
    mapping: Mapping,
    buffer: BudgetVec<u8>,
    payload: Option<Bytes>,
    addition: AdditionScan,
}

#[derive(Debug)]
enum AdditionScan {
    Reading { next: usize, found: Option<usize> },
    Ready(Option<usize>),
}

#[derive(Debug)]
struct PendingText {
    source: TextSource,
    copy: CopyStage,
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "the admitted packet and its spans stay inline during copying"
)]
enum Phase {
    Idle,
    Copy(PendingText),
    Receiving,
}

/// Extracts the cues of one text track's packets in order, one pending packet at a
/// time. A packet the bridge or its extractor refuses is returned as
/// [`TextStep::Refused`], and later packets are read as if it had not been sent.
#[derive(Debug)]
pub struct TextBridge {
    receiver: Receiver<TextSource>,
    pool: Budget,
    source: SourceId,
    track: u64,
    generation: u64,
    limits: text::Limits,
    phase: Phase,
    configuration: Option<TrackText>,
    sequence: u64,
    finishing: bool,
}
fn exact_ns(t: triergon_matroska::timing::ExactTime) -> Result<Time> {
    Time::new(t.numerator(), u128::from(t.denominator()) * 1_000_000_000)
}
impl TextBridge {
    /// A bridge for `track` of `source` in playback `generation`.
    pub fn new(
        pool: &Budget,
        source: SourceId,
        track: u64,
        generation: u64,
        limits: text::Limits,
    ) -> Self {
        Self {
            receiver: Receiver::new(pool, source, generation, limits),
            pool: pool.clone(),
            source,
            track,
            generation,
            limits,
            phase: Phase::Idle,
            configuration: None,
            sequence: 0,
            finishing: false,
        }
    }
    /// Starts over in `generation`, dropping a pending packet.
    pub fn reset(&mut self, generation: u64) {
        self.receiver.reset(generation);
        self.generation = generation;
        self.phase = Phase::Idle;
        self.configuration = None;
        self.sequence = 0;
        self.finishing = false;
    }
    /// Marks the end of the track's packets.
    pub fn finish(&mut self) {
        self.finishing = true;
        if !matches!(self.phase, Phase::Copy(_)) {
            self.receiver.finish_input();
        }
    }
    fn admit(&self, source: &TextSource) -> Result<Admission> {
        if source.source != self.source {
            return Err(Error::SourceMismatch);
        }
        if !source.pool.same_pool(&self.pool) {
            return Err(Error::ForeignPool);
        }
        match &source.record {
            Record::Document(input) => Ok(Admission::Direct(input.clone())),
            Record::Matroska(p) => {
                let track = p
                    .configuration
                    .tracks()
                    .get(p.packet.track)
                    .ok_or(Error::Invalid("text track index"))?;
                if track.number != self.track {
                    return Err(Error::Invalid("selected text track"));
                }
                let mapping = Mapping::matroska(track.codec.as_ref())?;
                if p.configuration.generation() != self.generation {
                    return Err(Error::StaleGeneration {
                        expected: self.generation,
                        received: p.configuration.generation(),
                    });
                }
                for (n, max) in [
                    (p.packet.data.len(), self.limits.max_input_bytes),
                    (track.codec.len(), self.limits.max_label_bytes),
                    (
                        p.configuration
                            .initialization(p.packet.track)
                            .ok_or(Error::Invalid("text initialization"))?
                            .data
                            .len(),
                        self.limits.max_config_bytes,
                    ),
                ] {
                    if n > max {
                        return Err(Error::Limit {
                            requested: n,
                            maximum: max,
                        });
                    }
                }
                Ok(Admission::Matroska(mapping))
            }
            Record::Mp4(p) => {
                if u64::from(p.configuration.track.track_id) != self.track
                    || p.configuration.description.format != *b"tx3g"
                {
                    return Err(Error::Invalid("selected source tx3g track"));
                }
                let base = p.configuration.track.base.require()?;
                let sample = &p.source.sample;
                Ok(Admission::Direct(Input {
                    format: text::Format::Tx3g,
                    encoding: text::Encoding::Tx3gInBand,
                    payload: p.source.payload.clone(),
                    codec_id: None,
                    codec_private: Some(p.configuration.description.raw().bytes().clone()),
                    charset_label: None,
                    addition: None,
                    timing: Timing::from_ticks(RawClock {
                        numerator: base.numerator(),
                        denominator: base.denominator(),
                        pts_ticks: sample.cts_ticks,
                        dts_ticks: sample.dts_ticks,
                        duration_ticks: Some(i128::from(sample.duration_ticks)),
                    })?,
                    source_id: p.source.source,
                    generation: p.source.token.generation(),
                    sequence: sample.ordinal,
                    configuration_epoch: p.configuration.revision,
                    container_position: Some(SourceLocation {
                        source: p.source.source,
                        offset: sample.range.start,
                    }),
                }))
            }
        }
    }
    /// Takes the next packet. Refuses it, returning it, while one is pending or after
    /// `finish` (`Invalid`), for another source (`SourceMismatch`), or when the
    /// extractor refuses it.
    pub fn provide(&mut self, source: TextSource) -> std::result::Result<(), TextRejection> {
        if !matches!(self.phase, Phase::Idle) || self.finishing {
            return Err(TextRejection {
                source,
                error: Error::Invalid("text packet pending or finished"),
            });
        }
        self.phase = match self.admit(&source) {
            Ok(Admission::Direct(input)) => {
                self.receiver
                    .provide(Packet {
                        input,
                        metadata: source,
                    })
                    .map_err(|refused| TextRejection {
                        source: refused.value.metadata,
                        error: refused.error,
                    })?;
                Phase::Receiving
            }
            Ok(Admission::Matroska(mapping)) => Phase::Copy(PendingText {
                source,
                copy: CopyStage {
                    mapping,
                    buffer: BudgetVec::new(&self.pool),
                    payload: None,
                    addition: AdditionScan::Reading {
                        next: 0,
                        found: None,
                    },
                },
            }),
            Err(error) => return Err(TextRejection { source, error }),
        };
        Ok(())
    }

    // Without this boundary and the inline span gather, span copies cost 0.0046% more than byte copies in subtitle views.
    #[inline(never)]
    fn copy_step(&mut self, work: &mut WorkBudget) -> Result<()> {
        let Phase::Copy(PendingText {
            source,
            copy: stage,
        }) = &mut self.phase
        else {
            return Err(Error::Internal("text copy state"));
        };
        let Record::Matroska(packet) = &source.record else {
            return Err(Error::Internal("Matroska text copy source"));
        };
        let addition = match &mut stage.addition {
            AdditionScan::Ready(index) => *index,
            AdditionScan::Reading { next, found } => {
                if !work.try_charge(1) {
                    return Ok(());
                }
                if let Some(group) = packet.group.as_ref()
                    && let Some(addition) = group.additions().nth(*next)
                {
                    if addition.id() == 1 && found.replace(*next).is_some() {
                        return Err(Error::Invalid("duplicate source text BlockAdditional1"));
                    }
                    *next += 1;
                } else {
                    stage.addition = AdditionScan::Ready(*found);
                }
                return Ok(());
            }
        };
        if stage.payload.is_none() {
            let data = &packet.packet.data;
            stage.payload = match data.shared_bytes()? {
                Some(bytes) => Some(bytes),
                None => collect_bytes(&mut stage.buffer, data.as_ref(), &self.pool, work)?,
            };
            return Ok(());
        }
        let revision = packet.configuration.revision();
        if self.configuration.as_ref().is_none_or(|cached| {
            !crate::timeline::same_configuration(&cached.configuration, &packet.configuration)
        }) {
            self.configuration = None;
            if !work.try_charge(1) {
                return Ok(());
            }
            let track = packet.packet.track;
            let codec = Bytes::copy_from_slice(
                &self.pool,
                packet.configuration.tracks()[track].codec.as_bytes(),
            )?;
            let private = match packet.configuration.initialization_bytes(track) {
                Some(bytes) => bytes,
                None => Bytes::copy_from_slice(&self.pool, &[])?,
            };
            self.configuration = Some(TrackText {
                configuration: packet.configuration.clone(),
                codec,
                private,
            });
        }
        let addition = if let Some(index) = addition {
            let data = packet
                .group
                .as_ref()
                .and_then(|group| group.additions().nth(index))
                .ok_or(Error::Internal("text addition"))?
                .data();
            if data.len() > self.limits.max_addition_bytes {
                return Err(Error::Limit {
                    requested: data.len(),
                    maximum: self.limits.max_addition_bytes,
                });
            }
            let Some(bytes) = collect_bytes(&mut stage.buffer, data, &self.pool, work)? else {
                return Ok(());
            };
            Some(text::Addition { id: 1, bytes })
        } else {
            if !work.try_charge(1) {
                return Ok(());
            }
            None
        };
        let configuration = self
            .configuration
            .as_ref()
            .ok_or(Error::Internal("text init"))?;
        let timing = packet.packet.timing.source()?;
        let sequence = self.sequence.checked_add(1).ok_or(Error::Overflow)?;
        let input = Input {
            format: stage.mapping.format,
            encoding: stage.mapping.encoding,
            payload: stage
                .payload
                .take()
                .ok_or(Error::Internal("text payload"))?,
            codec_id: Some(configuration.codec.clone()),
            codec_private: Some(configuration.private.clone()),
            charset_label: None,
            addition,
            timing: Timing::exact(
                timing.pts.map(exact_ns).transpose()?,
                timing.duration.map(exact_ns).transpose()?,
            ),
            source_id: self.source,
            generation: packet.configuration.generation(),
            sequence,
            configuration_epoch: revision,
            container_position: None,
        };
        let Phase::Copy(PendingText { source, copy }) =
            std::mem::replace(&mut self.phase, Phase::Receiving)
        else {
            return Err(Error::Internal("text copy state"));
        };
        if let Err(refused) = self.receiver.provide(Packet {
            input,
            metadata: source,
        }) {
            self.phase = Phase::Copy(PendingText {
                source: refused.value.metadata,
                copy,
            });
            return Err(refused.error);
        }
        self.sequence = sequence;
        if self.finishing {
            self.receiver.finish_input();
        }
        Ok(())
    }
    /// Extracts within `work`. A packet whose bytes break the format or exceed a limit
    /// is [`TextStep::Refused`]. Memory pressure or cancellation keeps it pending.
    /// A feature the bridge cannot read returns [`Error::Unsupported`].
    pub fn step(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<TextStep> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if work.remaining() == 0 {
            return Ok(TextStep::Yield);
        }
        if matches!(self.phase, Phase::Copy(_)) {
            if let Err(error) = self.copy_step(work) {
                return self.refuse_copy(error);
            }
            return Ok(TextStep::Yield);
        }
        Ok(match self.receiver.poll(work, cancel)? {
            text::Status::Yield | text::Status::Backpressure(_) => TextStep::Yield,
            text::Status::NeedInput => {
                self.phase = Phase::Idle;
                TextStep::NeedPacket
            }
            text::Status::End => {
                self.phase = Phase::Idle;
                TextStep::Finished
            }
            text::Status::Ready(PacketOutcome::Cue { cue, metadata }) => {
                TextStep::Output(TextOutput {
                    source: metadata,
                    cue,
                })
            }
            text::Status::Ready(PacketOutcome::Refused(refused)) => {
                self.phase = Phase::Idle;
                TextStep::Refused(TextRejection {
                    source: refused.value.metadata,
                    error: refused.error,
                })
            }
        })
    }

    #[cold]
    #[inline(never)]
    fn refuse_copy(&mut self, error: Error) -> Result<TextStep> {
        if !matches!(
            error,
            Error::Invalid(_)
                | Error::Truncated
                | Error::Overflow
                | Error::Limit { .. }
                | Error::Policy(_)
        ) {
            return Err(error);
        }
        let Phase::Copy(PendingText { source, .. }) =
            std::mem::replace(&mut self.phase, Phase::Idle)
        else {
            return Err(error);
        };
        if self.finishing {
            self.receiver.finish_input();
        }
        Ok(TextStep::Refused(TextRejection { source, error }))
    }
}

/// Gathers unshared packet storage in spans bounded by the caller's work.
fn collect_bytes(
    buffer: &mut BudgetVec<u8>,
    bytes: &[u8],
    pool: &Budget,
    work: &mut WorkBudget,
) -> Result<Option<Bytes>> {
    if buffer.capacity() == 0 && !bytes.is_empty() {
        if !work.try_charge(1) {
            return Ok(None);
        }
        buffer.try_reserve_exact(bytes.len())?;
    }
    if buffer.len() < bytes.len() {
        let offset = buffer.len();
        super::copy_prefix(buffer, &bytes[offset..], work)?;
    }
    if buffer.len() < bytes.len() || !work.try_charge(1) {
        return Ok(None);
    }
    match std::mem::replace(buffer, BudgetVec::new(pool)).freeze() {
        Ok(bytes) => Ok(Some(bytes)),
        Err(rejected) => {
            *buffer = rejected.value;
            Err(rejected.error)
        }
    }
}
