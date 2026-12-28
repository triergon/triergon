//! tx3g sample modifiers resolved into style runs and effect intents for a
//! renderer, following ETSI TS 126 245. Nothing is rendered and no ASS is
//! written; the source sample stays attached, and the requested style is kept
//! apart from effects whose presentation the renderer chooses. The rules are in
//! `src/text/TX3G-SEMANTICS.md`.
use super::{
    Cue, Limits,
    tx3g_config::{ConfigLimits, Configuration},
};
use triergon_core::{Backpressure, BudgetVec};

mod fonts;
mod job;
mod model;
mod parse;
mod query;
mod records;
mod runs;
use fonts::FontIndex;
pub use job::SemanticJob;
pub use model::{
    CharacterSpan, DerivedValue, DisplayIntent, GlobalEffects, Hyperlink, KaraokeEvent,
    KaraokeHeader, PaintIntent, PointStyle, RecordSource, ResolvedRun, SampleValue,
    ScrollDirection, SemanticFont, SpanEffect, StyleOrigin, StyleSpan, TextStyle, Truth,
    ValidationContext, ValueOrigin, WrapMode,
};
pub use query::PointQuery;

/// Resource bounds of one [`SemanticJob`].
#[derive(Clone, Copy, Debug)]
pub struct SemanticLimits {
    /// Bounds of the tx3g sample extraction.
    pub text: Limits,
    /// Bounds of the sample description parse.
    pub config: ConfigLimits,
    /// Records read from the sample's modifier boxes, each `krok` header
    /// counting as one; more is `Error::Policy`. Default 65536.
    pub max_records: usize,
    /// Resolved runs; more is `Error::Policy`. Default 65536.
    pub max_runs: usize,
}
impl Default for SemanticLimits {
    fn default() -> Self {
        Self {
            text: Limits::default(),
            config: ConfigLimits::default(),
            max_records: 65536,
            max_runs: 65536,
        }
    }
}
/// What a [`SemanticJob::poll`] reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SemanticStatus {
    /// The work budget ran out; poll again.
    Yield,
    /// The memory budget could not hold the next allocation; poll again once
    /// memory is free.
    Backpressure(Backpressure),
    /// The semantics are complete; take them with
    /// [`SemanticJob::take_output`].
    Ready,
}
/// A resolved tx3g sample: its source cue and description, and the records,
/// effects and runs derived from them. Storage stays charged to the job's
/// budget.
#[derive(Debug)]
pub struct Semantics {
    source: Cue,
    description: Option<Configuration>,
    fonts: BudgetVec<SemanticFont>,
    styles: BudgetVec<StyleSpan>,
    highlights: BudgetVec<SpanEffect>,
    hyperlinks: BudgetVec<Hyperlink>,
    blink: BudgetVec<SpanEffect>,
    karaoke_header: Option<KaraokeHeader>,
    karaoke: BudgetVec<KaraokeEvent>,
    /// Maximum end of a positive-duration event, built only while
    /// committing validated records. This is a possible continuous prefix.
    possible_karaoke_end: Option<usize>,
    globals: GlobalEffects,
    runs: BudgetVec<ResolvedRun>,
    characters: usize,
    font_index: FontIndex,
    context: ValidationContext,
}
impl Semantics {
    /// The sample as the tx3g extractor read it, with its input and modifier
    /// boxes.
    pub fn source(&self) -> &Cue {
        &self.source
    }
    /// The parsed sample description; `None` when the job had no layout.
    pub fn description(&self) -> Option<&Configuration> {
        self.description.as_ref()
    }
    /// The description's fonts in `ftab` order.
    pub fn fonts(&self) -> &[SemanticFont] {
        self.fonts.as_slice()
    }
    /// The font with identifier `id`; `None` when no description font has it.
    pub fn font(&self, id: u16) -> Option<&SemanticFont> {
        self.font_index
            .get(id)
            .and_then(|i| self.fonts.as_slice().get(i))
    }
    /// `styl` records, ordered and not overlapping.
    pub fn styles(&self) -> &[StyleSpan] {
        self.styles.as_slice()
    }
    /// `hlit` records, ordered and not overlapping.
    pub fn highlights(&self) -> &[SpanEffect] {
        self.highlights.as_slice()
    }
    /// `href` records, ordered and not overlapping.
    pub fn hyperlinks(&self) -> &[Hyperlink] {
        self.hyperlinks.as_slice()
    }
    /// `blnk` records, ordered and not overlapping.
    pub fn blink(&self) -> &[SpanEffect] {
        self.blink.as_slice()
    }
    /// The `krok` header; `None` without `krok`.
    pub fn karaoke_header(&self) -> Option<&KaraokeHeader> {
        self.karaoke_header.as_ref()
    }
    /// `krok` entries, ordered by character range and time.
    pub fn karaoke(&self) -> &[KaraokeEvent] {
        self.karaoke.as_slice()
    }
    /// Sample-wide effects.
    pub fn globals(&self) -> &GlobalEffects {
        &self.globals
    }
    /// Runs covering every character once, in order.
    pub fn runs(&self) -> &[ResolvedRun] {
        self.runs.as_slice()
    }
    /// Characters in the text: Unicode scalars, line breaks included and the
    /// UTF-16 BOM excluded.
    pub fn character_count(&self) -> usize {
        self.characters
    }
    /// What the job could check with the inputs it had.
    pub fn validation_context(&self) -> ValidationContext {
        self.context
    }
}
