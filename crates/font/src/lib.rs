#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![warn(
    missing_docs,
    missing_debug_implementations,
    unreachable_pub,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used
)]

pub mod compat;
mod read;
pub mod type2;

/// What only a comparison of this crate with a reference build needs: which
/// charstring operators the glyphs of a corpus execute.
#[cfg(feature = "reference-trace")]
pub mod reference_trace {
    pub use crate::cff::OperatorSet;
}

mod autofit;
mod bytecode;
mod cff;
mod cmap;
mod fixed;
mod fixed_list;
mod glyf;
mod hinting;
mod kern;
mod load;
mod metrics;
mod name;
mod outline;
mod postscript;
mod sfnt;
mod sized;
mod store;
mod synthesis;
mod work;

pub use cff::{CharstringBounds, Index as CffIndex};
pub use cmap::{
    CharEncoding, Charmap, CharmapKind, CmapFormat, Mappings, Variant, VariationSequences,
};
pub use load::{ControlBox, GlyphMetrics};
pub use metrics::{Bounds, FsSelection, HorizontalHeader, MacStyle, Os2};
pub use name::{Language, NameChars, NameId, NameRecord, Platform};
pub use outline::{Outline, OutlinePoint, Point, PointKind, Segment};
pub use sized::{Load, SizeMetrics, SizedFont};
pub use store::{Built, Store, StoreKey};
pub use synthesis::Orientation;

/// The CFF Standard Encoding (Adobe Technical Note 5176, Appendix B): the
/// string ID of the glyph each code names, 0 for a code it leaves out. A
/// CFF `seac` names its base and accent characters by these codes.
pub static CFF_STANDARD_ENCODING: &[u16; 256] = &postscript::STANDARD_ENCODING;

use cff::{Cff, Version};
use glyf::Glyf;
use hinting::TrueTypeHinting;
use kern::Kern;
use metrics::{Head, Hhea, LongMetrics};
use name::Names;
use sfnt::{Flavor, Tables};
use triergon_core::{Budget, BudgetVec, Bytes, Error, Result, WorkBudget};

/// A glyph index within one face.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GlyphId(pub u16);

/// Format-policy limits. Allocation is bounded separately by the [`Budget`] a face
/// and its outlines are charged to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Work units of one parse or one outline: table records, cmap and kerning
    /// entries, charstring operators, glyph points.
    pub work: u64,
    /// Nested composite glyphs and charstring subroutine calls. The formats'
    /// own ceilings apply as well.
    pub depth: u32,
    /// Points of one outline.
    pub points: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            work: 1 << 24,
            depth: 16,
            points: 1 << 18,
        }
    }
}

/// The outline technology of a face.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutlineFormat {
    /// Quadratic contours in `glyf`.
    TrueType,
    /// Type 2 charstrings in `CFF `.
    Cff,
    /// CFF2 charstrings, read at the default instance.
    Cff2,
}

/// A face's style flags, from `OS/2.fsSelection` or, without `OS/2`, from
/// `head.macStyle`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    /// `fsSelection` bit 5, or `macStyle` bit 0.
    pub bold: bool,
    /// `fsSelection` bit 0 (italic) or 9 (oblique), or `macStyle` bit 1.
    pub italic: bool,
}

/// Face-wide vertical metrics in font units: typographic metrics when `OS/2`
/// sets USE_TYPO_METRICS, else `hhea`, else when both `hhea` values are zero
/// the typographic and then the Windows metrics. Values are kept to 16 bits,
/// and a negative height is negated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerticalMetrics {
    /// From the baseline up to the top of a line.
    pub ascender: i32,
    /// From the baseline to the bottom of a line, negative below it.
    pub descender: i32,
    /// Baseline to baseline.
    pub height: i32,
}

/// The name IDs a family name is read from, the WWS family first.
const FAMILY_NAMES: [NameId; 3] = [NameId::WwsFamily, NameId::TypographicFamily, NameId::Family];

/// The preferred record of the first of `ids` that has one, skipping the
/// first (the WWS name) when `fsSelection` sets the WWS bit.
fn first_name<'d>(
    names: Names,
    data: &'d [u8],
    os2: Option<Os2>,
    ids: &[NameId; 3],
) -> Option<NameRecord<'d>> {
    let wws_only = os2.is_some_and(|o| o.selection.wws());
    let ids = if wws_only { &ids[1..] } else { &ids[..] };
    ids.iter().find_map(|&id| names.preferred(data, id))
}

/// A face's glyph outlines: `glyf`, with how the default load hints it, or
/// CFF and CFF2 charstrings.
#[derive(Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "one per face, read in place by every load"
)]
enum Outlines {
    Glyf(Glyf, TrueTypeHinting),
    Cff(Box<Cff>),
}

/// A required table of the directory.
fn required(table: Option<sfnt::Table>) -> Result<sfnt::Table> {
    table.ok_or(Error::Invalid("missing required table"))
}

impl Outlines {
    /// The `glyf` outlines of a TrueType face and its glyph count, with the
    /// hinting its default load uses, which `family` names a tricky font
    /// for.
    fn truetype(
        bytes: &[u8],
        tables: &Tables,
        head: &Head,
        maxp_glyphs: u16,
        family: Option<NameRecord<'_>>,
        budget: &Budget,
    ) -> Result<(Self, u16)> {
        let (glyf, count) = Glyf::new(
            required(tables.glyf)?,
            required(tables.loca)?,
            head.long_offsets,
            maxp_glyphs,
            tables.loca_room,
        )?;
        let program = |t: Option<sfnt::Table>| t.map(|t| t.bytes(bytes));
        let hinting =
            TrueTypeHinting::new(program(tables.fpgm), program(tables.prep), family, budget);
        Ok((Self::Glyf(glyf, hinting), count))
    }

    /// The `CFF ` or, without it, `CFF2` charstrings of a face, its glyph
    /// count and the charset of a `CFF ` table.
    fn cff<'a>(
        bytes: &'a [u8],
        tables: &Tables,
        units_per_em: u16,
        budget: &Budget,
        work: &mut WorkBudget,
    ) -> Result<(Self, u16, Option<cff::Charset<'a>>)> {
        let (table, version) = match (tables.cff, tables.cff2) {
            (Some(t), _) => (t, Version::Cff1),
            (None, Some(t)) => (t, Version::Cff2),
            (None, None) => return Err(Error::Invalid("missing CFF table")),
        };
        let axes = sfnt::fvar_axes(bytes, tables.fvar);
        let (cff, charset) = Cff::parse(bytes, table, version, units_per_em, axes, budget, work)?;
        let count = cff.glyph_count();
        Ok((Self::Cff(Box::new(cff)), count, charset))
    }
}

/// One parsed face of an OpenType or TrueType font file or collection.
///
/// Parsing reads the table directory and the fixed headers and checks every
/// structure lookups depend on. Glyph data, cmap entries, names and kerning pairs
/// are read from the font bytes when asked for, so a face holds little beyond
/// the shared [`Bytes`].
#[derive(Debug)]
pub struct Font {
    data: Bytes,
    index: u32,
    tables: Tables,
    head: Head,
    hhea: Hhea,
    os2: Option<Os2>,
    glyph_count: u16,
    hmtx: LongMetrics,
    /// `vmtx`, where the face has vertical metrics: `vhea` and `vmtx` both
    /// load and `vhea` lists at least one record.
    vmtx: Option<LongMetrics>,
    names: Names,
    /// The `cmap` subtables that are selectable charmaps.
    subtables: BudgetVec<cmap::Subtable>,
    /// The Unicode charmap built from a CFF face's glyph names.
    name_map: Option<postscript::UnicodeMap>,
    /// The subtable variation sequences are read from.
    variation_sequences: Option<cmap::Variations>,
    outlines: Outlines,
    kern: Kern,
    /// `post` underline position and thickness.
    underline: (i16, i16),
    limits: Limits,
}

impl Font {
    /// The number of faces in a font file: one, or a collection's count.
    ///
    /// # Errors
    ///
    /// A collection with no faces or a truncated offset array returns
    /// `Invalid`. An unrecognised container returns `Unsupported`.
    pub fn face_count(data: &[u8]) -> Result<u32> {
        sfnt::face_count(data)
    }

    /// Parses face `index` of `data`. Retained structures are charged to `budget`.
    ///
    /// # Errors
    ///
    /// `Unsupported` for files that are not sfnt fonts or collections (WOFF, Type 1,
    /// bare CFF) and for CFF features outside this reader; `Invalid` for malformed
    /// required tables; `Policy` when either the directory scan or subsequent
    /// table parsing uses more than `limits.work` units; and the budget's errors.
    pub fn new(data: Bytes, index: u32, budget: &Budget, limits: Limits) -> Result<Self> {
        let mut work = WorkBudget::new(limits.work);
        let bytes = data.as_ref();
        let (flavor, tables) = sfnt::directory(bytes, index, &mut work)?;
        let head = metrics::head(required(tables.head)?.bytes(bytes))?;
        // A face needs horizontal metrics, and has vertical ones where both
        // tables load.
        let (hhea, hmtx) = metrics::header_and_records(
            bytes,
            [tables.hhea, tables.extended_hhea],
            [tables.hmtx, tables.extended_hmtx],
        )?
        .ok_or(Error::Invalid("missing horizontal metrics"))?;
        let vertical = metrics::header_and_records(
            bytes,
            [tables.vhea, tables.extended_vhea],
            [tables.vmtx, tables.extended_vmtx],
        )?;
        let maxp_glyphs = metrics::glyph_count(required(tables.maxp)?.bytes(bytes))?;
        let os2 = tables.os2.and_then(|t| metrics::os2(t.bytes(bytes)));
        // A broken `name` table counts as a missing one.
        let names = tables
            .name
            .and_then(|t| Names::new(bytes, t.offset, t.len).ok())
            .unwrap_or_default();
        // Directory scanning and parsing use separate work budgets.
        let mut work = WorkBudget::new(limits.work);
        let cmap = match tables.cmap {
            Some(t) => cmap::parse(bytes, t, budget, &mut work)?,
            None => cmap::Subtables::empty(budget),
        };
        let (outlines, glyph_count, charset) = match flavor {
            Flavor::TrueType => {
                let family = first_name(names, bytes, os2, &FAMILY_NAMES);
                let (outlines, count) =
                    Outlines::truetype(bytes, &tables, &head, maxp_glyphs, family, budget)?;
                (outlines, count, None)
            }
            Flavor::Cff => Outlines::cff(bytes, &tables, head.units_per_em, budget, &mut work)?,
        };
        let hmtx = LongMetrics::new(hmtx, hhea.metrics, glyph_count);
        let vmtx = vertical
            .filter(|(vhea, _)| vhea.metrics > 0)
            .map(|(vhea, table)| LongMetrics::new(table, vhea.metrics, glyph_count));
        let kern = match tables.kern {
            Some(t) => Kern::parse(bytes, t, budget, &mut work)?,
            None => Kern::new(budget),
        };
        let underline = metrics::underline(tables.post.map(|t| t.bytes(bytes)));
        // A CFF face without a Windows BMP or Unicode-platform charmap gets a
        // Unicode charmap built from its glyph names.
        let name_map = match &charset {
            Some(charset) if !cmap.has_unicode() => {
                postscript::UnicodeMap::new(charset.names(), budget)?
            }
            _ => None,
        };
        Ok(Self {
            data,
            index,
            tables,
            head,
            hhea,
            os2,
            glyph_count,
            hmtx,
            vmtx,
            names,
            subtables: cmap.list,
            name_map,
            variation_sequences: cmap.variation_sequences,
            outlines,
            kern,
            underline,
            limits,
        })
    }

    /// The font bytes.
    pub fn data(&self) -> &Bytes {
        &self.data
    }

    /// The limits the face was opened with.
    pub const fn limits(&self) -> Limits {
        self.limits
    }

    /// The bytes of table `tag`: the first nonempty directory record with
    /// that tag whose range lies inside the file. Tables this crate does not
    /// read, such as `GDEF`, `GSUB` and `GPOS`, are found the same way.
    pub fn table(&self, tag: [u8; 4]) -> Option<&[u8]> {
        let data = self.data.as_ref();
        sfnt::find(data, self.tables.records, tag).map(|t| t.bytes(data))
    }

    /// The face's index in its file.
    pub const fn index(&self) -> u32 {
        self.index
    }

    /// The number of glyphs: `maxp.numGlyphs`, cut to the glyphs `loca`
    /// covers, or the CFF CharStrings count.
    pub const fn glyph_count(&self) -> u16 {
        self.glyph_count
    }

    /// Every glyph of the face, in index order.
    pub fn glyphs(&self) -> impl Iterator<Item = GlyphId> + use<> {
        (0..self.glyph_count).map(GlyphId)
    }

    /// `head.unitsPerEm`, 16 to 16384.
    pub const fn units_per_em(&self) -> u16 {
        self.head.units_per_em
    }

    /// The `head` box of all glyphs.
    pub const fn bounds(&self) -> Bounds {
        self.head.bounds
    }

    /// `head.macStyle`.
    pub const fn mac_style(&self) -> MacStyle {
        self.head.mac_style
    }

    /// The outline technology of the face's glyphs.
    pub fn outline_format(&self) -> OutlineFormat {
        match &self.outlines {
            Outlines::Glyf(..) => OutlineFormat::TrueType,
            Outlines::Cff(cff) if cff.version() == Version::Cff1 => OutlineFormat::Cff,
            Outlines::Cff(_) => OutlineFormat::Cff2,
        }
    }

    /// The `OS/2` table, when present and at least 78 bytes long.
    pub const fn os2(&self) -> Option<Os2> {
        self.os2
    }

    /// The `hhea` line metrics.
    pub const fn horizontal_header(&self) -> HorizontalHeader {
        HorizontalHeader {
            ascender: self.hhea.ascender,
            descender: self.hhea.descender,
            line_gap: self.hhea.line_gap,
            advance_max: self.hhea.advance_max,
        }
    }

    /// The face's line metrics (see [`VerticalMetrics`] for the choice of
    /// table).
    pub fn vertical_metrics(&self) -> VerticalMetrics {
        let HorizontalHeader {
            ascender: a,
            descender: d,
            line_gap: g,
            ..
        } = self.horizontal_header();
        let short = |v: i32| i32::from(v as i16);
        let metrics = |ascender: i32, descender: i32, gap: i32| {
            let (ascender, descender) = (short(ascender), short(descender));
            // A negative height is made positive.
            let height = short(ascender - descender + gap);
            VerticalMetrics {
                ascender,
                descender,
                height: if height < 0 { short(-height) } else { height },
            }
        };
        let typo = |o: &Os2| {
            metrics(
                i32::from(o.typo_ascender),
                i32::from(o.typo_descender),
                i32::from(o.typo_line_gap),
            )
        };
        match self.os2 {
            Some(os2) if os2.selection.use_typo_metrics() => typo(&os2),
            Some(os2) if a == 0 && d == 0 => {
                if os2.typo_ascender != 0 || os2.typo_descender != 0 {
                    typo(&os2)
                } else {
                    // The unsigned Windows values read as 16-bit signed.
                    metrics(
                        i32::from(os2.win_ascent.cast_signed()),
                        -i32::from(os2.win_descent.cast_signed()),
                        0,
                    )
                }
            }
            _ => metrics(i32::from(a), i32::from(d), i32::from(g)),
        }
    }

    /// The face's style flags.
    pub fn style(&self) -> Style {
        match self.os2 {
            Some(os2) => Style {
                bold: os2.selection.bold(),
                italic: os2.selection.italic() || os2.selection.oblique(),
            },
            None => Style {
                bold: self.head.mac_style.bold(),
                italic: self.head.mac_style.italic(),
            },
        }
    }

    /// The usable naming-table records in table order. Empty records and records
    /// outside the string storage are skipped.
    pub fn names(&self) -> impl Iterator<Item = NameRecord<'_>> + '_ {
        self.names.records(self.data.as_ref())
    }

    /// The family name: the WWS family (ID 21), then the
    /// typographic family (16), then the family (1); a face that sets the
    /// `fsSelection` WWS bit skips ID 21. Of an ID's records it takes the last
    /// English Windows one (Unicode or Symbol encoding), else the first
    /// Windows one, unless a Macintosh record exists and the Windows one is
    /// not English; then the last English (or Roman) Macintosh one; then the
    /// last Unicode-platform one.
    pub fn family_name(&self) -> Option<NameRecord<'_>> {
        first_name(self.names, self.data.as_ref(), self.os2, &FAMILY_NAMES)
    }

    /// The style name, by the rule of [`Self::family_name`] over IDs 22, 17
    /// and 2.
    pub fn style_name(&self) -> Option<NameRecord<'_>> {
        let ids = [
            NameId::WwsSubfamily,
            NameId::TypographicSubfamily,
            NameId::Subfamily,
        ];
        first_name(self.names, self.data.as_ref(), self.os2, &ids)
    }

    /// The PostScript name record (ID 6): among Windows records (encoding 0
    /// or 1) the last US English one, else the first; failing that, among
    /// Macintosh Roman records the last English one, else the first. A
    /// PostScript name proper keeps only the record's printable ASCII other
    /// than `[](){}<>/%`.
    pub fn postscript_name(&self) -> Option<NameRecord<'_>> {
        let pick = |platform: Platform, encodings: &[CharEncoding], language: Language| {
            let mut found: Option<NameRecord<'_>> = None;
            for r in self.names().filter(|r| {
                r.name_id == NameId::PostScript
                    && r.platform == platform
                    && encodings.contains(&r.encoding())
            }) {
                if found.is_none() || r.language == language {
                    found = Some(r);
                }
            }
            found
        };
        pick(
            Platform::Windows,
            &[CharEncoding::Symbol, CharEncoding::Unicode],
            Language::WINDOWS_ENGLISH_US,
        )
        .or_else(|| {
            pick(
                Platform::Macintosh,
                &[CharEncoding::MacRoman],
                Language::MACINTOSH_ENGLISH,
            )
        })
    }

    /// The face's charmaps: the `cmap` subtables that pass validation
    /// (formats 0, 2, 4, 6, 8, 10, 12 and 13), in directory order; then, for
    /// a CFF face without a Windows BMP or Unicode-platform charmap (of any
    /// format, 14 and 15 included), the Unicode charmap built from its glyph
    /// names when one maps a code point ([`CharmapKind::GlyphNames`]), a
    /// CID-keyed face's CIDs read as string IDs; then, for a name-keyed CFF
    /// face whose encoding maps a code, the charmap of its encoding
    /// ([`CharmapKind::CffEncoding`]). The variation-sequence subtables of
    /// formats 14 and 15 map no codes on their own and are left out
    /// ([`Self::variation_sequences`]).
    pub fn charmaps(&self) -> impl Iterator<Item = Charmap<'_>> + Clone + '_ {
        let (data, glyphs, work) = (
            self.data.as_ref(),
            u32::from(self.glyph_count),
            self.limits.work,
        );
        let charmap = move |source| Charmap::new(data, glyphs, source, work);
        let encoding = match &self.outlines {
            Outlines::Cff(cff) => cff.encoding(),
            Outlines::Glyf(..) => None,
        };
        self.subtables
            .as_slice()
            .iter()
            .map(move |&subtable| charmap(cmap::Source::Table(subtable)))
            .chain(self.name_map.as_ref().map(cmap::Source::Names).map(charmap))
            .chain(encoding.map(cmap::Source::Encoding).map(charmap))
    }

    /// Charmap `index` of [`Self::charmaps`].
    pub fn charmap(&self, index: usize) -> Option<Charmap<'_>> {
        self.charmaps().nth(index)
    }

    /// The Unicode variation sequences of the face: the first
    /// variation-sequence subtable, of format 14 or 15, that an encoding
    /// record lists for (0, 5) and that passes validation.
    pub fn variation_sequences(&self) -> Option<VariationSequences<'_>> {
        let variations = self.variation_sequences?;
        Some(VariationSequences::new(
            variations.table.bytes(self.data.as_ref()),
            variations.extended,
        ))
    }

    /// The charmap Unicode text is read through: the last full-Unicode
    /// charmap ((3, 10), (0, 4), or (0, 6) in format 13), else the last
    /// Unicode one (any Unicode- or ISO-platform subtable, Windows (3, 1),
    /// or the charmap built from glyph names).
    pub fn unicode_charmap(&self) -> Option<Charmap<'_>> {
        cmap::preferred_unicode(self.charmaps().enumerate()).map(|(_, charmap)| charmap)
    }

    /// Every (left, right) pair the `kern` table lists, in table order, possibly
    /// repeated; [`Self::kerning`] gives each pair's value.
    pub fn kerning_pairs(&self) -> impl Iterator<Item = (GlyphId, GlyphId)> + '_ {
        self.kern.pairs(self.data.as_ref())
    }

    /// The `hmtx` advance of `glyph` in font units.
    pub fn advance(&self, glyph: GlyphId) -> Result<u16> {
        let glyph = self.check(glyph)?;
        Ok(self.hmtx.advance(self.data.as_ref(), glyph))
    }

    /// The `hmtx` left side bearing of `glyph` in font units; zero where the
    /// table is too short to hold it.
    pub fn side_bearing(&self, glyph: GlyphId) -> Result<i16> {
        let glyph = self.check(glyph)?;
        Ok(self.hmtx.bearing(self.data.as_ref(), glyph))
    }

    /// Whether the face has vertical metrics: `vhea` and `vmtx` both load and
    /// `vhea` lists at least one record. Without them, a glyph's vertical
    /// advance is made up from the face's ascender and descender
    /// ([`GlyphMetrics::vertical_advance`]).
    pub const fn has_vertical_metrics(&self) -> bool {
        self.vmtx.is_some()
    }

    /// The `kern` table value for the pair, in font units.
    pub fn kerning(&self, left: GlyphId, right: GlyphId) -> i32 {
        self.kern.pair(self.data.as_ref(), left, right)
    }

    fn check(&self, glyph: GlyphId) -> Result<u16> {
        (glyph.0 < self.glyph_count)
            .then_some(glyph.0)
            .ok_or(Error::Invalid("glyph index outside the face"))
    }

    /// Whether the face is CID-keyed CFF.
    pub fn is_cid_keyed(&self) -> bool {
        matches!(&self.outlines, Outlines::Cff(cff) if cff.is_cid_keyed())
    }
}
