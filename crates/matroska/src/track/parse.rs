//! Raw Tracks transaction. Text, Colour, encodings, private restoration and
//! duplicate checks advance under the caller's work budget before publication.
use super::{Track, static_metadata_text};
use crate::colour::parse::ColourJob;
use crate::configuration::{Additions, Configuration, ConfigurationJob};
use crate::content_encoding::{Encodings, parse::EncodingsJob};
use crate::ebml::{ChildCursor, ChildStep, Occurrences};
use crate::ids::{
    AUDIO, BLOCK_ADDITION_MAPPING, CHANNELS, CODEC_DELAY, CODEC_ID, CODEC_PRIVATE,
    CONTENT_ENCODINGS, DEFAULT_DURATION, FLAG_COMMENTARY, FLAG_DEFAULT, FLAG_ENABLED, FLAG_FORCED,
    FLAG_HEARING_IMPAIRED, FLAG_LACING, FLAG_ORIGINAL, FLAG_TEXT_DESCRIPTIONS,
    FLAG_VISUAL_IMPAIRED, LANGUAGE, LANGUAGE_BCP_47, MAX_BLOCK_ADDITION_ID, PIXEL_HEIGHT,
    PIXEL_WIDTH, SAMPLING_FREQUENCY, SEEK_PRE_ROLL, TRACK_ENTRY, TRACK_NAME, TRACK_NUMBER,
    TRACK_TIMESTAMP_SCALE, TRACK_TYPE, TRACK_UID,
};
use crate::step::check;
use crate::zlib::restore::{RestoreJob, RestorePlan};
use crate::{
    Error, Limits, Result, ebml,
    step::ParseStep,
    storage::{SharedBytes, SharedText, text::TextJob},
};
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, BudgetVec, WorkBudget};

pub(crate) use crate::ids::VIDEO;

const NUMBER_SEEN: u16 = 1;
const UID_SEEN: u16 = 1 << 1;
const TYPE_SEEN: u16 = 1 << 2;
const PRIVATE_SEEN: u16 = 1 << 3;
const CODEC_SEEN: u16 = 1 << 4;
const NAME_SEEN: u16 = 1 << 5;
const DURATION_SEEN: u16 = 1 << 6;
const DELAY_SEEN: u16 = 1 << 7;
const PREROLL_SEEN: u16 = 1 << 8;
const SCALE_SEEN: u16 = 1 << 9;
const VIDEO_SEEN: u16 = 1 << 10;
const AUDIO_SEEN: u16 = 1 << 11;
const WIDTH_SEEN: u16 = 1 << 12;
const HEIGHT_SEEN: u16 = 1 << 13;
const CHANNELS_SEEN: u16 = 1 << 14;
const RATE_SEEN: u16 = 1 << 15;

// The second set of occurrences, `options_seen`.
const ENABLED_SEEN: u16 = 1;
const LACING_SEEN: u16 = 1 << 1;
const DEFAULT_SEEN: u16 = 1 << 2;
const FORCED_SEEN: u16 = 1 << 3;
const HEARING_IMPAIRED_SEEN: u16 = 1 << 4;
const VISUAL_IMPAIRED_SEEN: u16 = 1 << 5;
const TEXT_DESCRIPTIONS_SEEN: u16 = 1 << 6;
const ORIGINAL_SEEN: u16 = 1 << 7;
const COMMENTARY_SEEN: u16 = 1 << 8;
const LANGUAGE_SEEN: u16 = 1 << 9;
const LANGUAGE_BCP_47_SEEN: u16 = 1 << 10;
const CONTENT_ENCODINGS_SEEN: u16 = 1 << 11;

/// Bytes of a repeated TrackEntry compared between cancellation checks.
const COPY_CHUNK_BYTES: usize = 4096;

/// Where the reading of one TrackEntry stands. A phase owns no storage, so a
/// phase change never drops one; the jobs it starts run in `TrackJob::side`.
#[derive(Clone, Copy, Debug)]
enum TrackPhase {
    /// The children of the TrackEntry.
    Fields,
    /// The children of its Video or Audio master.
    Video(ChildCursor),
    Audio(ChildCursor),
    /// Starting the restoration of CodecPrivate through the private encodings.
    PrivateStart,
    /// Starting the validation of the block addition mappings.
    ExtensionsStart,
    /// Checking the required fields and the decoded private size.
    Finish,
    /// Comparing the TrackNumber, then the TrackUID, with track `at` of the
    /// configuration read so far.
    Number {
        at: usize,
    },
    Uid {
        at: usize,
    },
    /// Comparing the entry's bytes from `at` on with track `track` of an earlier
    /// Tracks element, which has the same TrackNumber.
    Copy {
        track: usize,
        at: usize,
    },
    /// Adding the track to the configuration.
    Store,
    Done,
}
/// The track field a text child fills.
#[derive(Clone, Copy, Debug)]
enum TextField {
    Codec,
    Name,
    Language,
    LanguageBcp47,
}
/// A job a TrackEntry phase started, which finishes before the phase goes on.
// An explicit tag byte, as the packet batch's side jobs measured.
#[expect(
    clippy::large_enum_variant,
    reason = "one side job at a time, inline in the entry job; boxing it would allocate per track"
)]
#[derive(Debug)]
#[repr(u8)]
enum TrackSide {
    Idle,
    /// The text of a CodecID, Name, Language or LanguageBCP47 child.
    Text {
        field: TextField,
        job: TextJob,
    },
    Colour(ColourJob),
    Encodings(EncodingsJob),
    Private(RestoreJob),
    Extensions(crate::track::extensions::TrackExtensionsJob),
}
impl TrackSide {
    fn text(&self) -> Option<&TextJob> {
        match self {
            Self::Text { job, .. } => Some(job),
            _ => None,
        }
    }
    fn colour(&self) -> Option<&ColourJob> {
        match self {
            Self::Colour(job) => Some(job),
            _ => None,
        }
    }
    fn encodings(&self) -> Option<&EncodingsJob> {
        match self {
            Self::Encodings(job) => Some(job),
            _ => None,
        }
    }
    fn private(&self) -> Option<&RestoreJob> {
        match self {
            Self::Private(job) => Some(job),
            _ => None,
        }
    }
    fn extensions(&self) -> Option<&crate::track::extensions::TrackExtensionsJob> {
        match self {
            Self::Extensions(job) => Some(job),
            _ => None,
        }
    }
}
/// A track as TrackJob starts it: every field at its default.
fn new_track(source_metadata: SharedBytes) -> Track {
    Track {
        packet_prefix: SharedBytes::default(),
        packet_decoder: None,
        source_metadata,
        number: 0,
        uid: 0,
        kind: 0,
        codec: SharedText::constant(""),
        codec_private: SharedBytes::default(),
        codec_private_present: false,
        audio_settings_present: false,
        max_block_addition_id: 0,
        block_additions_declared: false,
        name: SharedText::constant(""),
        language: SharedText::constant("eng"),
        language_bcp47: None,
        enabled: true,
        lacing: true,
        hearing_impaired: None,
        visual_impaired: None,
        text_descriptions: None,
        original: None,
        commentary: None,
        default: true,
        forced: false,
        default_duration_ns: None,
        codec_delay_ns: 0,
        seek_preroll_ns: 0,
        width: 0,
        height: 0,
        sample_rate: 8000.,
        channels: 1,
        colour: None,
    }
}
/// One TrackEntry: its fields, encodings, private data and mappings, checked
/// against the tracks read before it and added to them.
#[derive(Debug)]
struct TrackJob {
    source: SharedBytes,
    pool: Budget,
    limits: Limits,
    private_budget: usize,
    out: Track,
    root: ChildCursor,
    phase: TrackPhase,
    side: TrackSide,
    codec_nonempty: bool,
    prefixes: Encodings,
    options_seen: Occurrences,
    // The single-occurrence children read so far, one bit each.
    seen: Occurrences,
    // A content encoding applies to CodecPrivate, whose decoded copy is charged to
    // the metadata allowance.
    private_restored: bool,
    has_extensions: bool,
    private_bytes: usize,
    // Tracks an earlier Tracks element declared, which this entry may repeat.
    earlier: usize,
    failed: bool,
}
impl TrackJob {
    #[inline(always)]
    fn new(
        source: SharedBytes,
        limits: Limits,
        private_budget: usize,
        earlier: usize,
        pool: &Budget,
    ) -> Result<Self> {
        if !source.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        let end = source.len();
        let out = new_track(source.clone());
        Ok(Self {
            source,
            pool: pool.clone(),
            limits,
            private_budget,
            out,
            root: ChildCursor::new(0..end),
            phase: TrackPhase::Fields,
            side: TrackSide::Idle,
            codec_nonempty: false,
            prefixes: Encodings::default(),
            options_seen: Occurrences::default(),
            seen: Occurrences::default(),
            private_restored: false,
            has_extensions: false,
            private_bytes: 0,
            earlier,
            failed: false,
        })
    }
    /// Reads the TrackEntry and adds its track to `tracks`, unless an earlier Tracks
    /// element holds the same entry. The event is the decoded private bytes the
    /// track charges to the metadata allowance.
    fn step(
        &mut self,
        tracks: &mut BudgetVec<Track>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<usize>> {
        crate::step::finish_job_step!(self, ParseStep, self.advance(tracks, work, cancel))
    }
    // Extracting inline TrackEntry and media-field handlers costs up to 0.822% more instructions.
    fn advance(
        &mut self,
        tracks: &mut BudgetVec<Track>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<usize>> {
        'entry: loop {
            if !matches!(self.side, TrackSide::Idle) {
                check(cancel)?;
                match &mut self.side {
                    TrackSide::Idle => {}
                    TrackSide::Text { field, job } => match job.step(work, cancel)? {
                        ParseStep::Event(value) => {
                            let t = &mut self.out;
                            match field {
                                TextField::Codec => {
                                    self.codec_nonempty = !value.range.is_empty();
                                    t.codec = value.text;
                                }
                                TextField::Name => t.name = value.text,
                                TextField::Language => t.language = value.text,
                                TextField::LanguageBcp47 => t.language_bcp47 = Some(value.text),
                            }
                            self.side = TrackSide::Idle;
                        }
                        other => return crate::step::pending(other),
                    },
                    TrackSide::Colour(job) => match job.step(work, cancel)? {
                        ParseStep::Event(value) => {
                            self.out.colour = Some(value);
                            self.side = TrackSide::Idle;
                        }
                        other => return crate::step::pending(other),
                    },
                    TrackSide::Encodings(job) => match job.step(work, cancel)? {
                        ParseStep::Event(value) => {
                            self.prefixes = value;
                            self.side = TrackSide::Idle;
                        }
                        other => return crate::step::pending(other),
                    },
                    TrackSide::Private(job) => match job.step(work, cancel)? {
                        ParseStep::Event(value) => {
                            self.out.codec_private = value;
                            self.side = TrackSide::Idle;
                        }
                        other => return crate::step::pending(other),
                    },
                    TrackSide::Extensions(job) => match job.step_job(work, cancel)? {
                        ParseStep::Event(extensions) => {
                            self.out.max_block_addition_id = extensions.max_block_addition_id();
                            self.out.block_additions_declared =
                                extensions.has_addition_declarations();
                            self.side = TrackSide::Idle;
                        }
                        other => return crate::step::pending(other),
                    },
                }
            }
            loop {
                check(cancel)?;
                match &mut self.phase {
                    TrackPhase::Fields => match self.root.step(&self.source, work, cancel)? {
                        ChildStep::Yield => return Ok(ParseStep::Yield),
                        ChildStep::End => self.phase = TrackPhase::PrivateStart,
                        ChildStep::Child(child) => {
                            let t = &mut self.out;
                            let bytes = &self.source[child.payload.clone()];
                            match child.id {
                                TRACK_NUMBER if self.seen.first(NUMBER_SEEN) => {
                                    t.number = ebml::uint(bytes)?;
                                }
                                TRACK_UID if self.seen.first(UID_SEEN) => {
                                    t.uid = ebml::uint(bytes)?;
                                }
                                TRACK_TYPE if self.seen.first(TYPE_SEEN) => {
                                    t.kind = ebml::uint(bytes)?;
                                }
                                CODEC_PRIVATE if self.seen.first(PRIVATE_SEEN) => {
                                    t.codec_private = self.source.slice(child.payload)?;
                                    t.codec_private_present = true;
                                }
                                MAX_BLOCK_ADDITION_ID | BLOCK_ADDITION_MAPPING => {
                                    self.has_extensions = true;
                                }
                                CODEC_ID | TRACK_NAME | LANGUAGE | LANGUAGE_BCP_47 => {
                                    if matches!(child.id, CODEC_ID | TRACK_NAME)
                                        && !self.seen.first(if child.id == CODEC_ID {
                                            CODEC_SEEN
                                        } else {
                                            NAME_SEEN
                                        })
                                    {
                                        continue;
                                    }
                                    if matches!(child.id, LANGUAGE | LANGUAGE_BCP_47) {
                                        let seen = if child.id == LANGUAGE {
                                            LANGUAGE_SEEN
                                        } else {
                                            LANGUAGE_BCP_47_SEEN
                                        };
                                        if !self.options_seen.first(seen) {
                                            continue;
                                        }
                                        if child.id == LANGUAGE && bytes.is_empty() {
                                            t.language = SharedText::constant("eng");
                                            continue;
                                        }
                                    }
                                    if matches!(child.id, CODEC_ID | LANGUAGE)
                                        && let Some(value) = static_metadata_text(bytes)
                                    {
                                        if child.id == CODEC_ID {
                                            t.codec = SharedText::constant(value);
                                            self.codec_nonempty = true;
                                        } else {
                                            t.language = SharedText::constant(value);
                                        }
                                        continue;
                                    }
                                    let field = match child.id {
                                        CODEC_ID => TextField::Codec,
                                        TRACK_NAME => TextField::Name,
                                        LANGUAGE => TextField::Language,
                                        _ => TextField::LanguageBcp47,
                                    };
                                    self.side = TrackSide::Text {
                                        field,
                                        job: TextJob::new(
                                            self.source.clone(),
                                            child.payload,
                                            false,
                                        )?,
                                    };
                                    continue 'entry;
                                }
                                FLAG_ENABLED
                                | FLAG_LACING
                                | FLAG_DEFAULT
                                | FLAG_FORCED
                                | FLAG_HEARING_IMPAIRED
                                | FLAG_VISUAL_IMPAIRED
                                | FLAG_TEXT_DESCRIPTIONS
                                | FLAG_ORIGINAL
                                | FLAG_COMMENTARY => {
                                    let seen = match child.id {
                                        FLAG_ENABLED => ENABLED_SEEN,
                                        FLAG_LACING => LACING_SEEN,
                                        FLAG_DEFAULT => DEFAULT_SEEN,
                                        FLAG_FORCED => FORCED_SEEN,
                                        FLAG_HEARING_IMPAIRED => HEARING_IMPAIRED_SEEN,
                                        FLAG_VISUAL_IMPAIRED => VISUAL_IMPAIRED_SEEN,
                                        FLAG_TEXT_DESCRIPTIONS => TEXT_DESCRIPTIONS_SEEN,
                                        FLAG_ORIGINAL => ORIGINAL_SEEN,
                                        _ => COMMENTARY_SEEN,
                                    };
                                    if !self.options_seen.first(seen) {
                                        continue;
                                    }
                                    let value = if bytes.is_empty()
                                        && matches!(
                                            child.id,
                                            FLAG_ENABLED | FLAG_LACING | FLAG_DEFAULT
                                        ) {
                                        1
                                    } else {
                                        ebml::uint(bytes)?
                                    };
                                    if value > 1 {
                                        return Err(Error::Invalid("track flag range"));
                                    }
                                    let value = value != 0;
                                    match child.id {
                                        FLAG_ENABLED => t.enabled = value,
                                        FLAG_LACING => t.lacing = value,
                                        FLAG_DEFAULT => t.default = value,
                                        FLAG_FORCED => t.forced = value,
                                        FLAG_HEARING_IMPAIRED => t.hearing_impaired = Some(value),
                                        FLAG_VISUAL_IMPAIRED => t.visual_impaired = Some(value),
                                        FLAG_TEXT_DESCRIPTIONS => t.text_descriptions = Some(value),
                                        FLAG_ORIGINAL => t.original = Some(value),
                                        _ => t.commentary = Some(value),
                                    }
                                }
                                DEFAULT_DURATION if self.seen.first(DURATION_SEEN) => {
                                    t.default_duration_ns = Some(ebml::uint(bytes)?);
                                }
                                CODEC_DELAY if self.seen.first(DELAY_SEEN) => {
                                    t.codec_delay_ns = ebml::uint(bytes)?;
                                }
                                SEEK_PRE_ROLL if self.seen.first(PREROLL_SEEN) => {
                                    t.seek_preroll_ns = ebml::uint(bytes)?;
                                }
                                TRACK_TIMESTAMP_SCALE
                                    if self.seen.first(SCALE_SEEN)
                                        && !ebml::float(bytes, 1.0, "TrackTimestampScale")
                                            .is_ok_and(|scale| {
                                                scale.to_bits() == 1_f64.to_bits()
                                            }) =>
                                {
                                    return Err(Error::Unsupported("TrackTimestampScale"));
                                }
                                CONTENT_ENCODINGS
                                    if self.options_seen.first(CONTENT_ENCODINGS_SEEN) =>
                                {
                                    self.side = TrackSide::Encodings(EncodingsJob::new(
                                        self.source.clone(),
                                        child.payload,
                                        self.limits.metadata_bytes,
                                        &self.pool,
                                    )?);
                                    continue 'entry;
                                }
                                VIDEO | AUDIO
                                    if self.seen.first(if child.id == VIDEO {
                                        VIDEO_SEEN
                                    } else {
                                        AUDIO_SEEN
                                    }) =>
                                {
                                    let cursor = ChildCursor::new(child.payload);
                                    self.phase = if child.id == VIDEO {
                                        TrackPhase::Video(cursor)
                                    } else {
                                        t.audio_settings_present = true;
                                        TrackPhase::Audio(cursor)
                                    };
                                }
                                _ => (),
                            }
                        }
                    },
                    TrackPhase::Video(inner) | TrackPhase::Audio(inner) => {
                        let step = inner.step(&self.source, work, cancel)?;
                        let video = matches!(self.phase, TrackPhase::Video(_));
                        match step {
                            ChildStep::Yield => return Ok(ParseStep::Yield),
                            ChildStep::End => self.phase = TrackPhase::Fields,
                            ChildStep::Child(child) => {
                                let t = &mut self.out;
                                let bytes = &self.source[child.payload.clone()];
                                if video {
                                    match child.id {
                                        PIXEL_WIDTH if self.seen.first(WIDTH_SEEN) => {
                                            t.width = ebml::uint(bytes)?;
                                        }
                                        PIXEL_HEIGHT if self.seen.first(HEIGHT_SEEN) => {
                                            t.height = ebml::uint(bytes)?;
                                        }
                                        // A repeated Colour is ignored (RFC 8794 §12).
                                        crate::colour::COLOUR if t.colour.is_none() => {
                                            self.side = TrackSide::Colour(ColourJob::new(
                                                self.source.clone(),
                                                child.payload,
                                            ));
                                            continue 'entry;
                                        }
                                        _ => (),
                                    }
                                } else {
                                    match child.id {
                                        CHANNELS if self.seen.first(CHANNELS_SEEN) => {
                                            t.channels = if bytes.is_empty() {
                                                1
                                            } else {
                                                ebml::uint(bytes)?
                                            };
                                        }
                                        SAMPLING_FREQUENCY if self.seen.first(RATE_SEEN) => {
                                            t.sample_rate = ebml::float(
                                                bytes,
                                                8000.,
                                                "sampling frequency width",
                                            )?;
                                            if !t.sample_rate.is_finite() || t.sample_rate <= 0. {
                                                return Err(Error::Invalid("sampling frequency"));
                                            }
                                        }
                                        _ => (),
                                    }
                                }
                            }
                        }
                    }
                    TrackPhase::PrivateStart => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        self.private_restored = self.prefixes.private.is_some();
                        let t = &mut self.out;
                        t.packet_prefix = self.prefixes.frame_prefix.clone();
                        t.packet_decoder.clone_from(&self.prefixes.frame);
                        self.phase = if self.has_extensions {
                            TrackPhase::ExtensionsStart
                        } else {
                            TrackPhase::Finish
                        };
                        if let Some(decoder) = &self.prefixes.private {
                            self.side = TrackSide::Private(RestoreJob::new(
                                t.codec_private.clone(),
                                RestorePlan::from_decoder(decoder),
                                self.limits,
                                self.limits.metadata_bytes.min(self.private_budget),
                                &self.pool,
                            )?);
                            continue 'entry;
                        }
                    }
                    TrackPhase::ExtensionsStart => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        self.side = TrackSide::Extensions(
                            crate::track::extensions::TrackExtensionsJob::new(
                                self.source.clone(),
                                self.limits,
                                &self.pool,
                            )?,
                        );
                        self.phase = TrackPhase::Finish;
                        continue 'entry;
                    }
                    TrackPhase::Finish => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        let t = &self.out;
                        if t.number == 0 || t.uid == 0 || t.kind == 0 || !self.codec_nonempty {
                            return Err(Error::Invalid("missing track fields"));
                        }
                        self.private_bytes = if self.private_restored {
                            t.codec_private.retained_capacity()
                        } else {
                            0
                        };
                        crate::step::check_byte_limit(self.private_bytes, self.private_budget)?;
                        self.phase = TrackPhase::Number { at: 0 };
                    }
                    TrackPhase::Number { at } | TrackPhase::Uid { at } => {
                        let at = *at;
                        let number = matches!(self.phase, TrackPhase::Number { .. });
                        if at == tracks.len() {
                            self.phase = if number {
                                TrackPhase::Uid { at: 0 }
                            } else {
                                TrackPhase::Store
                            };
                            continue;
                        }
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        let old = &tracks.as_slice()[at];
                        self.phase = if number {
                            if self.out.number != old.number {
                                TrackPhase::Number { at: at + 1 }
                            } else if at < self.earlier
                                && self.source.len() == old.source_metadata.len()
                            {
                                TrackPhase::Copy { track: at, at: 0 }
                            } else {
                                return Err(Error::Invalid("duplicate track number"));
                            }
                        } else {
                            if self.out.uid == old.uid {
                                return Err(Error::Invalid("duplicate track UID"));
                            }
                            TrackPhase::Uid { at: at + 1 }
                        };
                    }
                    TrackPhase::Copy { track, at } => {
                        if *at == self.source.len() {
                            self.phase = TrackPhase::Done;
                            return Ok(ParseStep::Event(0));
                        }
                        let left = (self.source.len() - *at).min(COPY_CHUNK_BYTES);
                        let count = work.take(left as u64) as usize;
                        if count == 0 {
                            return Ok(ParseStep::Yield);
                        }
                        let range = *at..*at + count;
                        if self.source[range.clone()]
                            != tracks.as_slice()[*track].source_metadata[range]
                        {
                            return Err(Error::Invalid("duplicate track number"));
                        }
                        *at += count;
                    }
                    TrackPhase::Store => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        let track =
                            std::mem::replace(&mut self.out, new_track(SharedBytes::default()));
                        if let Err(error) = tracks.try_push(track) {
                            self.out = error.value;
                            return Err(error.error);
                        }
                        self.phase = TrackPhase::Done;
                        return Ok(ParseStep::Event(self.private_bytes));
                    }
                    TrackPhase::Done => return Ok(ParseStep::Finished),
                }
            }
        }
    }
}

/// Where the reading of Tracks stands; the TrackEntry and seal jobs run in
/// `TracksJob::side`.
#[derive(Clone, Copy, Debug)]
enum Phase {
    Count,
    Reserve,
    CopyPrevious,
    Root,
    Done,
}
/// A job a Tracks phase started, which finishes before the phase goes on.
#[expect(
    clippy::large_enum_variant,
    reason = "one side job at a time, inline in the Tracks job; boxing it would allocate per track"
)]
#[derive(Debug)]
#[repr(u8)]
enum TracksSide {
    Idle,
    Entry(TrackJob),
    Seal(ConfigurationJob),
}
impl TracksSide {
    fn entry(&self) -> Option<&TrackJob> {
        match self {
            Self::Entry(job) => Some(job),
            _ => None,
        }
    }
    fn seal(&self) -> Option<&ConfigurationJob> {
        match self {
            Self::Seal(job) => Some(job),
            _ => None,
        }
    }
}
#[derive(Debug)]
pub(crate) struct TracksJob {
    source: SharedBytes,
    pool: Budget,
    previous: Option<Configuration>,
    limits: Limits,
    metadata_left: usize,
    generation: u64,
    revision: u64,
    phase: Phase,
    side: TracksSide,
    count: usize,
    counter: ChildCursor,
    cursor: ChildCursor,
    tracks: BudgetVec<Track>,
    old: usize,
    private_bytes: usize,
    failed: bool,
    additions: Additions,
}
impl TracksJob {
    pub(crate) fn metadata_bytes(&self) -> Result<usize> {
        self.source
            .len()
            .checked_add(self.private_bytes)
            .ok_or(Error::Overflow)
    }
    #[inline(always)]
    pub(crate) fn new(
        source: SharedBytes,
        previous: Option<Configuration>,
        limits: Limits,
        metadata_left: usize,
        pool: &Budget,
        generation: u64,
        revision: u64,
    ) -> Result<Self> {
        if !source.belongs_to(pool) || previous.as_ref().is_some_and(|old| !old.belongs_to(pool)) {
            return Err(Error::ForeignPool);
        }
        crate::step::check_byte_limit(source.len(), limits.metadata_bytes)?;
        let end = source.len();
        Ok(Self {
            source,
            pool: pool.clone(),
            previous,
            limits,
            metadata_left,
            generation,
            revision,
            phase: Phase::Count,
            side: TracksSide::Idle,
            count: 0,
            counter: ChildCursor::new(0..end),
            cursor: ChildCursor::new(0..end),
            tracks: BudgetVec::new(pool),
            old: 0,
            private_bytes: 0,
            failed: false,
            additions: Additions::DECLARED,
        })
    }
    pub(crate) fn with_additions(mut self, additions: Additions) -> Self {
        self.additions = additions;
        self
    }
    /// Reads the Tracks element. The event is the configuration with its tracks
    /// added, or `None` when every entry repeats one of an earlier Tracks element
    /// (RFC 9559 §5.1.4 lets the element recur).
    pub(crate) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<Option<Configuration>>> {
        crate::step::finish_job_step!(self, ParseStep, self.advance(work, cancel))
    }
    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<Option<Configuration>>> {
        'tracks: loop {
            match &mut self.side {
                TracksSide::Idle => {}
                TracksSide::Entry(job) => {
                    check(cancel)?;
                    match job.step(&mut self.tracks, work, cancel)? {
                        ParseStep::Event(bytes) => {
                            self.private_bytes = self
                                .private_bytes
                                .checked_add(bytes)
                                .ok_or(Error::Overflow)?;
                            self.side = TracksSide::Idle;
                        }
                        other => return crate::step::pending(other),
                    }
                }
                TracksSide::Seal(job) => {
                    check(cancel)?;
                    match job.step(work, cancel)? {
                        ParseStep::Event(configuration) => {
                            self.side = TracksSide::Idle;
                            self.phase = Phase::Done;
                            return Ok(ParseStep::Event(Some(configuration)));
                        }
                        other => return crate::step::pending(other),
                    }
                }
            }
            loop {
                check(cancel)?;
                match self.phase {
                    Phase::Count => match self.counter.step(&self.source, work, cancel) {
                        Ok(ChildStep::Yield) => return Ok(ParseStep::Yield),
                        Ok(ChildStep::Child(child)) => {
                            if child.id == TRACK_ENTRY {
                                self.count = self.count.checked_add(1).ok_or(Error::Overflow)?;
                            }
                        }
                        Ok(ChildStep::End) => self.phase = Phase::Reserve,
                        // Admission scanning does not publish a later syntax error
                        // before an earlier TrackEntry semantic error. The real
                        // source-order cursor below will encounter it again.
                        Err(Error::Cancelled) => return Err(Error::Cancelled),
                        Err(_) => self.phase = Phase::Reserve,
                    },
                    Phase::Reserve => {
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        let old = self.previous.as_ref().map_or(0, |old| old.tracks().len());
                        let needed = old
                            .checked_add(self.count.min(self.limits.tracks.saturating_sub(old)))
                            .ok_or(Error::Overflow)?;
                        self.tracks.try_reserve_exact(needed)?;
                        self.phase = Phase::CopyPrevious;
                    }
                    Phase::CopyPrevious => {
                        let old = self
                            .previous
                            .as_ref()
                            .map_or(&[][..], Configuration::tracks);
                        if self.old == old.len() {
                            self.phase = Phase::Root;
                            continue;
                        }
                        if !work.try_charge(1) {
                            return Ok(ParseStep::Yield);
                        }
                        self.tracks
                            .try_push(old[self.old].clone())
                            .map_err(|error| error.error)?;
                        self.old += 1;
                    }
                    Phase::Root => match self.cursor.step(&self.source, work, cancel)? {
                        ChildStep::Yield => return Ok(ParseStep::Yield),
                        ChildStep::End if self.old != 0 && self.tracks.len() == self.old => {
                            self.phase = Phase::Done;
                            return Ok(ParseStep::Event(None));
                        }
                        ChildStep::End => {
                            let tracks =
                                std::mem::replace(&mut self.tracks, BudgetVec::new(&self.pool));
                            self.side = TracksSide::Seal(
                                ConfigurationJob::from_validated_vec(
                                    tracks,
                                    &self.pool,
                                    self.generation,
                                    self.revision,
                                )
                                .inherit_states(self.previous.as_ref())
                                .with_additions(self.additions),
                            );
                            continue 'tracks;
                        }
                        ChildStep::Child(child) => {
                            if child.id == TRACK_ENTRY {
                                if self.tracks.len() >= self.limits.tracks {
                                    return Err(Error::Policy("track count"));
                                }
                                let available = crate::step::byte_allowance(
                                    self.metadata_left,
                                    self.metadata_bytes()?,
                                )?;
                                self.side = TracksSide::Entry(TrackJob::new(
                                    self.source.slice(child.payload)?,
                                    self.limits,
                                    available,
                                    self.old,
                                    &self.pool,
                                )?);
                                continue 'tracks;
                            }
                        }
                    },
                    Phase::Done => return Ok(ParseStep::Finished),
                }
            }
        }
    }
}

crate::storage::usage::storage!(TrackJob, |s| [
    s.source,
    s.out,
    s.side.text(),
    s.side.colour(),
    s.side.encodings(),
    s.prefixes,
    s.side.private(),
    s.side.extensions()
]);
crate::storage::usage::storage!(TracksJob, |s| [
    s.source,
    s.previous,
    s.tracks,
    crate::storage::usage::Tracks(s.tracks.as_slice()),
    s.side.entry(),
    s.side.seal()
]);

#[cfg(test)]
mod tests;
