//! The records of one glyph: the working one the shaping steps read and write,
//! with the properties it packs, and the glyph and position shaping gives.
//! Translated from HarfBuzz 14.6.0 (see `docs/provenance.md`).

use crate::shapers::{ArabicAction, Jamo};
use crate::unicode::{GeneralCategory, IndicCategory, IndicPosition, UseCategory};
use triergon_font::GlyphId;

/// One shaped glyph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Glyph {
    /// The glyph's index in the face.
    pub id: GlyphId,
    /// The index in the text of the first character the glyph belongs to.
    pub cluster: u32,
}

/// Where a glyph goes, in the units of the face's scale (font units by default).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Position {
    /// How far the pen moves horizontally after the glyph.
    pub x_advance: i32,
    /// How far the pen moves vertically after the glyph (zero in horizontal
    /// text).
    pub y_advance: i32,
    /// How far the glyph is drawn to the right of the pen.
    pub x_offset: i32,
    /// How far the glyph is drawn above the pen.
    pub y_offset: i32,
}

impl Position {
    /// Takes the advance of a mark away. With `adjust_offsets` the mark is
    /// drawn that much further back, for a pen that has passed its base.
    pub(crate) fn drop_advance(&mut self, adjust_offsets: bool) {
        if adjust_offsets {
            self.x_offset = self.x_offset.saturating_sub(self.x_advance);
            self.y_offset = self.y_offset.saturating_sub(self.y_advance);
        }
        self.x_advance = 0;
        self.y_advance = 0;
    }
}

/// What a glyph is attached to during positioning.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Attachment {
    #[default]
    None,
    /// A mark attached to a base, ligature or mark this many glyphs away.
    Mark(i16),
    /// A cursive attachment to the glyph this many glyphs away.
    Cursive(i16),
}

impl Attachment {
    pub(crate) const fn chain(self) -> i16 {
        match self {
            Self::None => 0,
            Self::Mark(d) | Self::Cursive(d) => d,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pos {
    pub(crate) position: Position,
    pub(crate) attachment: Attachment,
}

/// What a glyph's character is beyond its general category.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub(crate) enum CharFlag {
    /// A default ignorable, hidden unless a lookup substitutes it.
    Ignorable = 0x20,
    /// An ignorable that is removed rather than shown as a space.
    Hidden = 0x40,
    /// A mark or other character that continues the grapheme before it.
    Continuation = 0x80,
    /// ZERO WIDTH JOINER.
    Zwj = 0x100,
    /// ZERO WIDTH NON-JOINER.
    Zwnj = 0x200,
    /// A variation selector the font could not combine with its base.
    VariationSelector = 0x400,
}

/// Character properties a glyph keeps from its character, in HarfBuzz's two
/// bytes: the general category and [`CharFlag`]s, and the modified combining
/// class of a mark (or the fallback type of a space) in the high byte.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct UnicodeProps(u16);

impl UnicodeProps {
    const CATEGORY: u16 = 0x1f;

    /// The properties of a character of `category` without flags.
    pub(crate) const fn new(category: GeneralCategory) -> Self {
        Self(category as u16)
    }

    pub(crate) fn category(self) -> GeneralCategory {
        GeneralCategory::from_index(u8::try_from(self.0 & Self::CATEGORY).unwrap_or(0))
    }

    pub(crate) fn set_category(&mut self, category: GeneralCategory) {
        self.0 = (self.0 & !Self::CATEGORY) | u16::from(category as u8);
    }

    pub(crate) const fn has(self, flag: CharFlag) -> bool {
        self.0 & flag as u16 != 0
    }

    pub(crate) fn set(&mut self, flag: CharFlag, on: bool) {
        if on {
            self.0 |= flag as u16;
        } else {
            self.0 &= !(flag as u16);
        }
    }

    /// The high byte: a mark's modified combining class or a space's fallback type.
    pub(crate) const fn high(self) -> u8 {
        (self.0 >> 8) as u8
    }

    pub(crate) fn set_high(&mut self, value: u8) {
        self.0 = (u16::from(value) << 8) | (self.0 & 0xff);
    }
}

/// A glyph's class, from GDEF or guessed when the font has no classes. Each
/// class's discriminant is the lookup flag bit that skips it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum GlyphClass {
    /// No class, or GDEF's component class, which no lookup flag skips.
    #[default]
    Unclassified = 0,
    Base = 0x02,
    Ligature = 0x04,
    Mark = 0x08,
}

/// How a substitution produced a glyph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Substitution {
    /// One glyph for another.
    Single,
    /// A ligature of several glyphs.
    Ligature,
    /// One of the glyphs a multiple substitution produced.
    Component,
}

/// A glyph's class, a mark's attachment class and what substitutions made the
/// glyph: HarfBuzz's glyph props, kept in its two bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GlyphProps(u16);

impl GlyphProps {
    const CLASS: u16 = 0x0e;
    const SUBSTITUTED: u16 = 0x10;
    const LIGATED: u16 = 0x20;
    const MULTIPLIED: u16 = 0x40;
    const HISTORY: u16 = Self::SUBSTITUTED | Self::LIGATED | Self::MULTIPLIED;

    /// A glyph of `class` that no substitution has touched; marks carry their
    /// attachment class.
    pub(crate) const fn new(class: GlyphClass, mark_attachment_class: u8) -> Self {
        let attachment = match class {
            GlyphClass::Mark => (mark_attachment_class as u16) << 8,
            _ => 0,
        };
        Self(class as u16 | attachment)
    }

    pub(crate) const fn class(self) -> GlyphClass {
        match self.0 & Self::CLASS {
            0x02 => GlyphClass::Base,
            0x04 => GlyphClass::Ligature,
            0x08 => GlyphClass::Mark,
            _ => GlyphClass::Unclassified,
        }
    }

    /// A mark's attachment class (GDEF's MarkAttachClassDef), zero otherwise.
    pub(crate) const fn mark_attachment_class(self) -> u8 {
        (self.0 >> 8) as u8
    }

    pub(crate) const fn substituted(self) -> bool {
        self.0 & Self::SUBSTITUTED != 0
    }

    pub(crate) const fn ligated(self) -> bool {
        self.0 & Self::LIGATED != 0
    }

    pub(crate) const fn multiplied(self) -> bool {
        self.0 & Self::MULTIPLIED != 0
    }

    /// The props of what `how` makes of this glyph: its history extended,
    /// with the class of `class` if given and its own otherwise.
    #[must_use]
    pub(crate) const fn substituted_by(self, how: Substitution, class: Option<Self>) -> Self {
        let mut history = self.0 | Self::SUBSTITUTED;
        match how {
            Substitution::Single => {}
            Substitution::Ligature => history = (history | Self::LIGATED) & !Self::MULTIPLIED,
            Substitution::Component => history |= Self::MULTIPLIED,
        }
        match class {
            Some(class) => Self((history & Self::HISTORY) | class.0),
            None => Self(history),
        }
    }

    /// The props without the record of any substitution.
    #[must_use]
    pub(crate) const fn without_substitution(self) -> Self {
        Self(self.0 & !Self::SUBSTITUTED)
    }

    /// The props without the record of ligation and multiplication.
    #[must_use]
    pub(crate) const fn without_ligation(self) -> Self {
        Self(self.0 & !(Self::LIGATED | Self::MULTIPLIED))
    }
}

/// Ligature identity of a glyph: a ligature's id and component count, or for a
/// mark or component the ligature id and which component it belongs to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LigProps(u8);

impl LigProps {
    const IS_BASE: u8 = 0x10;
    const COUNT: u8 = 0x0f;

    pub(crate) const fn ligature(id: u8, components: u8) -> Self {
        Self((id << 5) | Self::IS_BASE | (components & Self::COUNT))
    }

    pub(crate) const fn mark(id: u8, component: u8) -> Self {
        Self((id << 5) | (component & Self::COUNT))
    }

    pub(crate) const fn id(self) -> u8 {
        self.0 >> 5
    }

    const fn is_ligature_base(self) -> bool {
        self.0 & Self::IS_BASE != 0
    }

    /// The component a mark or component glyph belongs to; zero for a ligature.
    pub(crate) const fn component(self) -> u8 {
        if self.is_ligature_base() {
            0
        } else {
            self.0 & Self::COUNT
        }
    }

    /// A ligature's component count, if this is a ligature's identity.
    const fn components(self) -> Option<u8> {
        if self.is_ligature_base() {
            Some(self.0 & Self::COUNT)
        } else {
            None
        }
    }
}

/// A complex shaper's values for a glyph.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ShaperProps {
    #[default]
    None,
    /// The Arabic shaper's joining action, also for the joining scripts of the
    /// Universal Shaping Engine until their categories are set.
    Arabic(ArabicAction),
    Hangul(Jamo),
    /// The Indic, Khmer and Myanmar shapers' category and position.
    Indic(IndicCategory, IndicPosition),
    /// The Universal Shaping Engine's category.
    Use(UseCategory),
}

impl ShaperProps {
    /// The category a syllabic shaper's grammar reads, as its discriminant.
    pub(crate) const fn syllabic_category(self) -> u8 {
        match self {
            Self::Indic(category, _) => category as u8,
            Self::Use(category) => category as u8,
            _ => 0,
        }
    }
}

/// The working record of one glyph.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Info {
    /// The character before mapping and the glyph index after it, sharing
    /// one word to keep each record 24 bytes.
    pub(crate) glyph: u32,
    pub(crate) cluster: u32,
    pub(crate) mask: u32,
    pub(crate) unicode: UnicodeProps,
    pub(crate) glyph_props: GlyphProps,
    pub(crate) lig: LigProps,
    pub(crate) syllable: u8,
    /// The nominal glyph the normaliser found for the character.
    pub(crate) normalized: u32,
    /// A complex shaper's values.
    pub(crate) shaper: ShaperProps,
}

// The record stays as compact as HarfBuzz's, whatever the shapers keep in it.
const _: () = assert!(size_of::<Info>() == 24);

impl Info {
    pub(crate) fn category(&self) -> GeneralCategory {
        self.unicode.category()
    }

    pub(crate) fn is_unicode_mark(&self) -> bool {
        self.category().is_mark()
    }

    /// The modified combining class of a mark, zero otherwise.
    pub(crate) fn combining_class(&self) -> u8 {
        if self.is_unicode_mark() {
            self.unicode.high()
        } else {
            0
        }
    }

    pub(crate) fn set_combining_class(&mut self, class: u8) {
        if self.is_unicode_mark() {
            self.unicode.set_high(class);
        }
    }

    pub(crate) fn is_default_ignorable(&self) -> bool {
        self.unicode.has(CharFlag::Ignorable) && !self.substituted()
    }

    pub(crate) fn is_hidden(&self) -> bool {
        self.unicode.has(CharFlag::Hidden)
    }

    pub(crate) fn is_continuation(&self) -> bool {
        self.unicode.has(CharFlag::Continuation)
    }

    fn is_format(&self) -> bool {
        self.category() == GeneralCategory::Format
    }

    pub(crate) fn is_zwnj(&self) -> bool {
        self.is_format() && self.unicode.has(CharFlag::Zwnj)
    }

    pub(crate) fn is_zwj(&self) -> bool {
        self.is_format() && self.unicode.has(CharFlag::Zwj)
    }

    pub(crate) const fn is_base_glyph(&self) -> bool {
        matches!(self.glyph_props.class(), GlyphClass::Base)
    }

    pub(crate) const fn is_ligature(&self) -> bool {
        matches!(self.glyph_props.class(), GlyphClass::Ligature)
    }

    pub(crate) const fn is_mark(&self) -> bool {
        matches!(self.glyph_props.class(), GlyphClass::Mark)
    }

    pub(crate) const fn substituted(&self) -> bool {
        self.glyph_props.substituted()
    }

    pub(crate) const fn ligated(&self) -> bool {
        self.glyph_props.ligated()
    }

    pub(crate) const fn multiplied(&self) -> bool {
        self.glyph_props.multiplied()
    }

    /// The component count of a ligature glyph, one for anything else.
    pub(crate) const fn lig_components(&self) -> u8 {
        match self.lig.components() {
            Some(components) if self.is_ligature() => components,
            _ => 1,
        }
    }

    /// The components this glyph contributes to a new ligature: none for a
    /// component of a multiple substitution after its first.
    pub(crate) const fn lig_components_in_ligation(&self) -> u8 {
        if self.multiplied() && self.lig.component() != 0 {
            0
        } else {
            self.lig_components()
        }
    }
}
