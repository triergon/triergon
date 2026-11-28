//! Text subtitles as cues: [`TextBridge`] takes one complete packet or document of a
//! track at a time and reports the cues the text extractor of `triergon-subtitles`
//! reads from it.
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{
    Budget, BudgetVec, Bytes, Error, Result, SourceId, SourceLocation, Time, WorkBudget,
};
use triergon_playback::{Event, Output, mp4::Mp4Packet};
use triergon_subtitles::text::{self, Extractor, Input, RawClock, Timing};
#[derive(Clone, Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "bounded source owner is inline; all backing storage remains charged"
)]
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
    #[expect(
        clippy::result_large_err,
        reason = "return exact charged producer output"
    )]
    pub fn from_output(output: Output) -> std::result::Result<Self, RejectedOutput> {
        if !matches!(
            output.event(),
            Event::Mp4(triergon_playback::mp4::Mp4Event::Packet(_))
                | Event::Matroska(triergon_matroska::Event::Packet(_))
        ) {
            return Err(RejectedOutput {
                output,
                error: Error::Invalid("text handoff requires complete source packet"),
            });
        }
        // Taking the event and rebuilding refusals out of line raises subtitle counts by up to 0.83%.
        let source = output.source_id();
        let pool = output.pool().clone();
        let record = match output.into_event() {
            Event::Mp4(triergon_playback::mp4::Mp4Event::Packet(p)) => Record::Mp4(p),
            Event::Matroska(triergon_matroska::Event::Packet(p)) => Record::Matroska(p),
            _ => unreachable!(),
        };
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
#[expect(
    clippy::large_enum_variant,
    reason = "bounded inline source event retains all charged owners"
)]
#[derive(Debug)]
pub enum TextStep {
    /// The work budget ran out: step again.
    Yield,
    /// A cue.
    Cue(TextOutput),
    /// The pending packet or document was refused, and is returned with the
    /// reason: its cue is lost, and the bridge takes the next.
    Refused(TextRejection),
    /// Provide the next packet, or `finish`.
    NeedPacket,
    /// After `finish`, every cue was returned.
    Finished,
}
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

#[expect(
    clippy::large_enum_variant,
    reason = "the direct input already owns charged storage"
)]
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
    addition: Option<usize>,
    scan: usize,
    scanned: bool,
}

/// Extracts the cues of one text track's packets in order, one pending packet at a
/// time. A packet the bridge or its extractor refuses is returned as
/// [`TextStep::Refused`], and later packets are read as if it had not been sent.
#[derive(Debug)]
pub struct TextBridge {
    extractor: Extractor,
    pool: Budget,
    source: SourceId,
    track: u64,
    generation: u64,
    limits: text::Limits,
    pending: Option<TextSource>,
    copy: Option<CopyStage>,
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
            extractor: Extractor::tx3g_iso_boxes(pool, limits, generation),
            pool: pool.clone(),
            source,
            track,
            generation,
            limits,
            pending: None,
            copy: None,
            configuration: None,
            sequence: 0,
            finishing: false,
        }
    }
    /// Starts over in `generation`, dropping a pending packet.
    pub fn reset(&mut self, generation: u64) {
        self.extractor.reset(generation);
        self.generation = generation;
        self.pending = None;
        self.copy = None;
        self.configuration = None;
        self.sequence = 0;
        self.finishing = false;
    }
    /// Marks the end of the track's packets.
    pub fn finish(&mut self) {
        self.finishing = true;
        if self.copy.is_none() {
            self.extractor.finish_input();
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
    #[expect(
        clippy::result_large_err,
        reason = "rejection returns exact source owner inline"
    )]
    pub fn provide(&mut self, source: TextSource) -> std::result::Result<(), TextRejection> {
        if self.pending.is_some() || self.finishing {
            return Err(TextRejection {
                source,
                error: Error::Invalid("text packet pending or finished"),
            });
        }
        match self.admit(&source) {
            Ok(Admission::Direct(input)) => {
                if let Err(rejected) = self.extractor.provide(input) {
                    return Err(TextRejection {
                        source,
                        error: rejected.error,
                    });
                }
            }
            Ok(Admission::Matroska(mapping)) => {
                self.copy = Some(CopyStage {
                    mapping,
                    buffer: BudgetVec::new(&self.pool),
                    payload: None,
                    addition: None,
                    scan: 0,
                    scanned: false,
                });
            }
            Err(error) => return Err(TextRejection { source, error }),
        }
        self.pending = Some(source);
        Ok(())
    }
    // Without this boundary and the inline span gather, span copies cost 0.0046% more than byte copies in subtitle views.
    #[inline(never)]
    fn copy_step(&mut self, work: &mut WorkBudget) -> Result<()> {
        let source = self
            .pending
            .as_ref()
            .ok_or(Error::Invalid("text copy source"))?;
        let Record::Matroska(packet) = &source.record else {
            return Err(Error::Invalid("text copy kind"));
        };
        let stage = self
            .copy
            .as_mut()
            .ok_or(Error::Invalid("text copy stage"))?;
        if !stage.scanned {
            if !work.try_charge(1) {
                return Ok(());
            }
            if let Some(group) = packet.group.as_ref()
                && let Some(addition) = group.additions().nth(stage.scan)
            {
                if addition.id() == 1 && stage.addition.replace(stage.scan).is_some() {
                    return Err(Error::Invalid("duplicate source text BlockAdditional1"));
                }
                stage.scan += 1;
                return Ok(());
            }
            stage.scanned = true;
            return Ok(());
        }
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
            cached.configuration.revision() != revision
                || !std::ptr::eq(cached.configuration.tracks(), packet.configuration.tracks())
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
        let addition = if let Some(index) = stage.addition {
            let data = packet
                .group
                .as_ref()
                .and_then(|group| group.additions().nth(index))
                .ok_or(Error::Invalid("text addition"))?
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
            .ok_or(Error::Invalid("text init"))?;
        let timing = packet.packet.timing.source()?;
        let sequence = self.sequence.checked_add(1).ok_or(Error::Overflow)?;
        let input = Input {
            format: stage.mapping.format,
            encoding: stage.mapping.encoding,
            payload: stage.payload.take().ok_or(Error::Invalid("text payload"))?,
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
        self.extractor
            .provide(input)
            .map_err(|failure| failure.error)?;
        self.sequence = sequence;
        self.copy = None;
        if self.finishing {
            self.extractor.finish_input();
        }
        Ok(())
    }
    /// Extracts within `w`. A packet whose bytes break the format or exceed a limit
    /// is [`TextStep::Refused`]; running out of memory or being cancelled keeps it
    /// pending, and a feature the bridge does not read ([`Error::Unsupported`]) ends
    /// the track.
    pub fn step(&mut self, w: &mut WorkBudget, c: &AtomicBool) -> Result<TextStep> {
        if c.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if w.remaining() == 0 {
            return Ok(TextStep::Yield);
        }
        if self.copy.is_some() {
            if let Err(error) = self.copy_step(w) {
                return self.refuse(error);
            }
            return Ok(TextStep::Yield);
        }
        let status = match self.extractor.step(w, c) {
            Ok(status) => status,
            Err(error) => return self.refuse(error),
        };
        Ok(match status {
            text::Status::Yield | text::Status::NeedOutput => TextStep::Yield,
            text::Status::NeedInput => {
                self.pending = None;
                TextStep::NeedPacket
            }
            text::Status::End => {
                self.pending = None;
                TextStep::Finished
            }
            text::Status::Ready(cue) => TextStep::Cue(TextOutput {
                source: self
                    .pending
                    .as_ref()
                    .ok_or(Error::Invalid("text event without source"))?
                    .clone(),
                cue,
            }),
        })
    }

    /// Drops the pending packet for `error` when the packet itself is at fault (its
    /// bytes break the format or exceed a limit), and the extractor's hold on it.
    /// Any other error stands: one that leaves the packet pending (cancellation,
    /// memory), a feature the bridge does not read, or one with no packet pending.
    #[cold]
    #[inline(never)]
    fn refuse(&mut self, error: Error) -> Result<TextStep> {
        let invariant = matches!(
            error,
            Error::Invalid(
                "text copy source"
                    | "text copy kind"
                    | "text copy stage"
                    | "text init"
                    | "text addition"
                    | "text payload"
            )
        );
        let fault = !invariant
            && matches!(
                error,
                Error::Invalid(_)
                    | Error::Truncated
                    | Error::Overflow
                    | Error::Limit { .. }
                    | Error::Policy(_)
            );
        let Some(source) = self.pending.take_if(|_| fault) else {
            return Err(error);
        };
        self.copy = None;
        self.extractor.reset(self.generation);
        if self.finishing {
            self.extractor.finish_input();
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
