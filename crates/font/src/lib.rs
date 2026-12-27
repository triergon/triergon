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
mod kern;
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
pub use metrics::{FsSelection, MacStyle, Os2};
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
use fixed::{Scale, div_fix, mul_fix};
use glyf::Glyf;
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

/// What loading a glyph reports besides its outline, at the scale it loads
/// at. A TrueType composite takes the metrics of its last `USE_MY_METRICS`
/// component; a CFF FontMatrix scales and offsets the advances.
///
/// Loaded unhinted ([`Font::outline_into`] in font units, [`SizedFont::outline_into`]
/// or [`SizedFont::load`] with [`Load::Unhinted`] at a size), the advances
/// are scaled and the box is the outline's exact control box. With
/// [`Load::Default`], the advances are rounded to whole pixels and the box
/// is fitted outwards to the pixel grid, unless the size has zero pixels per
/// em, which loads as unhinted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlyphMetrics {
    /// The horizontal advance.
    pub advance: i32,
    /// The vertical advance: the `vmtx` advance height where the face has
    /// vertical metrics ([`Font::has_vertical_metrics`]), else the
    /// typographic ascender minus descender. A TrueType glyph measures it
    /// between its scaled phantom points, from its header's `yMax` plus the
    /// top side bearing down by the advance height, and reads the distance
    /// back in font units as a 16-bit value before scaling it again.
    pub vertical_advance: i32,
    /// The vertical advance in font units, scaled to 16.16 pixels by the
    /// size's y scale for a glyph loaded at a size, by either load. The
    /// scaled result wraps to a signed 32-bit value.
    pub linear_vertical_advance: i32,
    /// From the origin to the left of the outline's control box (every
    /// point, off-curve ones too; zero for an outline without points).
    pub bearing_x: i32,
    /// From the origin up to the top of the control box.
    pub bearing_y: i32,
    /// The control box's width.
    pub width: i32,
    /// The control box's height, positive.
    pub height: i32,
}

impl GlyphMetrics {
    /// The metrics of `advances` and of the control box of `outline`.
    fn of(advances: Advances, outline: &Outline) -> Result<Self> {
        let [x_min, y_min, x_max, y_max] = control_box(outline);
        Ok(Self {
            advance: glyf::narrow(advances.horizontal)?,
            vertical_advance: glyf::narrow(advances.vertical)?,
            linear_vertical_advance: advances.vertical_units,
            bearing_x: x_min,
            bearing_y: y_max,
            width: x_max.wrapping_sub(x_min),
            height: y_max.wrapping_sub(y_min),
        })
    }
}

/// The box of every point of `outline`, control points included, as `[x_min,
/// y_min, x_max, y_max]`; zero for an outline without points.
fn control_box(outline: &Outline) -> [i32; 4] {
    let mut points = outline.points().iter().map(|p| p.point);
    let Some(first) = points.next() else {
        return [0; 4];
    };
    points.fold([first.x, first.y, first.x, first.y], |[a, b, c, d], p| {
        [a.min(p.x), b.min(p.y), c.max(p.x), d.max(p.y)]
    })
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

/// A glyph's advances at a scale, before any grid fitting: horizontal and
/// vertical, and the vertical one in font units.
#[derive(Clone, Copy, Debug)]
struct Advances {
    horizontal: i64,
    vertical: i64,
    vertical_units: i32,
}

/// A box in font units as a table stores it: the `head` box of all glyphs, or
/// one glyph's `glyf` header box.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bounds {
    /// The left edge.
    pub x_min: i16,
    /// The bottom edge.
    pub y_min: i16,
    /// The right edge.
    pub x_max: i16,
    /// The top edge.
    pub y_max: i16,
}

impl Bounds {
    /// Reads a box as the tables store it: `xMin`, `yMin`, `xMax`, `yMax`.
    fn read(r: &mut read::Reader<'_>) -> Result<Self> {
        Ok(Self {
            x_min: r.i16()?,
            y_min: r.i16()?,
            x_max: r.i16()?,
            y_max: r.i16()?,
        })
    }
}

/// A glyph's control box before scaling, as its outline format records or draws
/// it: [`Font::control_box`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlBox {
    /// The glyph has no points: a `glyf` entry without data or contours, or a
    /// charstring that draws nothing.
    Empty,
    /// A TrueType glyph's `glyf` header box, as stored: minimum and maximum are
    /// not reordered, and a composite's box is its own header's.
    Glyf(Bounds),
    /// The box of every point a charstring draws, control points included, in
    /// unrounded 16.16 font units before the FontMatrix. A subpath's start counts
    /// once it draws.
    Charstring(CharstringBounds),
}

/// The `hhea` line metrics, in font units.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HorizontalHeader {
    /// `ascender`.
    pub ascender: i16,
    /// `descender`.
    pub descender: i16,
    /// `lineGap`.
    pub line_gap: i16,
    /// `advanceWidthMax`.
    pub advance_max: u16,
}

/// A face's glyph outlines: `glyf`, with how the default load hints it, or
/// CFF and CFF2 charstrings.
#[derive(Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "one per face, read in place by every load"
)]
enum Outlines {
    Glyf(Glyf, sized::TrueTypeHinting),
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
            sized::TrueTypeHinting::new(program(tables.fpgm), program(tables.prep), family, budget);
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

    /// The preferred record for `name_id`: the last English Windows record
    /// (Unicode or Symbol encoding), else the first Windows one, unless a
    /// Macintosh record exists and the Windows one is not English; then the
    /// last English (or Roman) Macintosh record; then the last
    /// Unicode-platform record.
    pub fn preferred_name(&self, name_id: NameId) -> Option<NameRecord<'_>> {
        self.names.preferred(self.data.as_ref(), name_id)
    }

    /// The family name: the WWS family (ID 21), then the
    /// typographic family (16), then the family (1); a face that sets the
    /// `fsSelection` WWS bit skips ID 21. Each ID's record is chosen as
    /// [`Self::preferred_name`] does.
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
        let (priority, charmap) = self
            .charmaps()
            .map(|charmap| (charmap.unicode_priority(), charmap))
            .max_by_key(|&(priority, _)| priority)?;
        (priority != 0).then_some(charmap)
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

    /// The vertical advance of a face without vertical metrics: the
    /// typographic ascender minus descender of `OS/2`, else those of `hhea`,
    /// in font units.
    fn made_up_vertical_advance(&self) -> i32 {
        match self.os2 {
            Some(os2) => i32::from(os2.typo_ascender) - i32::from(os2.typo_descender),
            None => i32::from(self.hhea.ascender) - i32::from(self.hhea.descender),
        }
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

    /// Loads `glyph` into `outline`, replacing its contents, and returns its
    /// metrics. Points are in font units, unhinted, at the default instance of a
    /// variable font.
    ///
    /// A TrueType outline is shifted horizontally so that its left side bearing is
    /// the `hmtx` value, by `lsb - xMin` of the glyph whose metrics apply. CFF
    /// outlines are unshifted and built in whole font units (rounded down), then
    /// put through the FontMatrix in fixed point. [`Font::at_height`] loads
    /// outlines scaled to pixels.
    ///
    /// # Errors
    ///
    /// `Invalid` for a glyph outside the face or malformed glyph data, `Policy` for
    /// [`Limits`] and the outline budget's errors. On error the outline holds
    /// whatever was loaded before the failure.
    pub fn outline_into(&self, glyph: GlyphId, outline: &mut Outline) -> Result<GlyphMetrics> {
        let mut work = WorkBudget::new(self.limits.work);
        self.load(glyph, Scale::UNITS, outline, &mut work)
    }

    /// Loads `glyph` without hinting, at the 16.16 `scale` (one for font
    /// units), and returns its metrics at that scale.
    pub(crate) fn load(
        &self,
        glyph: GlyphId,
        scale: Scale,
        outline: &mut Outline,
        work: &mut WorkBudget,
    ) -> Result<GlyphMetrics> {
        let index = self.check(glyph)?;
        let data = self.data.as_ref();
        let advances = match &self.outlines {
            Outlines::Glyf(table, _) => {
                outline.begin(self.limits.points);
                let m = table.outline(
                    &self.glyf_context(),
                    glyph,
                    scale,
                    outline,
                    work,
                    &mut glyf::Unhinted,
                )?;
                let (origin, advances) = self.glyf_advances(m, scale);
                if origin != 0 {
                    glyf::translate(outline.points_mut(), (-origin, 0))?;
                }
                advances
            }
            Outlines::Cff(cff) => {
                cff.load(data, glyph, scale, outline, &self.limits, work)?;
                self.cff_advances(cff, glyph, index, scale)?
            }
        };
        GlyphMetrics::of(advances, outline)
    }

    /// The advances of `glyph` in font units, as an unscaled load reports
    /// them, read without its points.
    fn unscaled_advances(&self, glyph: GlyphId, work: &mut WorkBudget) -> Result<Advances> {
        let index = self.check(glyph)?;
        match &self.outlines {
            Outlines::Glyf(table, _) => {
                let m = table.walk(&self.glyf_context(), index, work, &mut |_| Ok(()))?;
                Ok(self.glyf_advances(m, Scale::UNITS).1)
            }
            Outlines::Cff(cff) => self.cff_advances(cff, glyph, index, Scale::UNITS),
        }
    }

    /// The advances of a TrueType glyph whose metrics are `m`, between its
    /// phantom points scaled by `scale`, and the scaled origin the outline is
    /// moved by.
    fn glyf_advances(&self, m: glyf::Metrics, scale: Scale) -> (i64, Advances) {
        let data = self.data.as_ref();
        // The horizontal phantom points: the origin and the advance.
        let origin = i64::from(m.x_min) - i64::from(self.bearing(m.glyph));
        let advance = i64::from(self.hmtx.advance(data, m.glyph));
        let pp1 = mul_fix(origin, scale.x);
        let pp2 = mul_fix(origin + advance, scale.x);
        let vertical_units = match self.vmtx {
            Some(vmtx) => {
                // The vertical ones, scaled; their distance back in font
                // units, as a 16-bit advance height.
                let top = i64::from(m.y_max) + i64::from(vmtx.bearing(data, m.glyph));
                let bottom = top - i64::from(vmtx.advance(data, m.glyph));
                let (top, bottom) = (mul_fix(top, scale.y), mul_fix(bottom, scale.y));
                if top <= bottom {
                    0
                } else {
                    i32::from(div_fix(top - bottom, scale.y) as u16)
                }
            }
            None => self.made_up_vertical_advance(),
        };
        let advances = Advances {
            horizontal: pp2 - pp1,
            vertical: mul_fix(i64::from(vertical_units), scale.y),
            vertical_units,
        };
        (pp1, advances)
    }

    /// The four phantom points of a TrueType glyph whose metrics are `m`,
    /// in font units: its origin and advance on the baseline, then its top
    /// origin and the end of its vertical advance.
    fn phantom_points(&self, m: glyf::Metrics) -> [Point; 4] {
        let data = self.data.as_ref();
        let origin = i32::from(m.x_min) - self.bearing(m.glyph);
        let advance = i32::from(self.hmtx.advance(data, m.glyph));
        let (top, height) = if let Some(vmtx) = self.vmtx {
            (
                i32::from(m.y_max) + i32::from(vmtx.bearing(data, m.glyph)),
                i32::from(vmtx.advance(data, m.glyph)),
            )
        } else {
            let ascender = self.os2.map_or(self.hhea.ascender, |o| o.typo_ascender);
            (i32::from(ascender), self.made_up_vertical_advance())
        };
        [
            Point::new(origin, 0),
            Point::new(origin + advance, 0),
            Point::new(origin, top),
            Point::new(origin, top - height),
        ]
    }

    /// The advances of a CFF glyph at `scale`, through the FontMatrix.
    fn cff_advances(
        &self,
        cff: &Cff,
        glyph: GlyphId,
        index: u16,
        scale: Scale,
    ) -> Result<Advances> {
        let data = self.data.as_ref();
        let vertical_units = match self.vmtx {
            Some(vmtx) => i32::from(vmtx.advance(data, index)),
            None => self.made_up_vertical_advance(),
        };
        let (horizontal, vertical) = cff.advances(
            data,
            glyph,
            self.hmtx.advance(data, index),
            vertical_units,
            scale,
        )?;
        Ok(Advances {
            horizontal,
            vertical,
            vertical_units,
        })
    }

    /// The charstring operators `glyph`'s program executes, with its subroutines
    /// and `seac` components; empty for TrueType outlines. It shows which
    /// operators the glyphs of a corpus exercise.
    ///
    /// # Errors
    ///
    /// Those of [`Self::outline_into`], which it runs into `scratch`.
    #[cfg(feature = "reference-trace")]
    pub fn charstring_operators(
        &self,
        glyph: GlyphId,
        scratch: &mut Outline,
    ) -> Result<reference_trace::OperatorSet> {
        self.check(glyph)?;
        match &self.outlines {
            Outlines::Glyf(..) => Ok(reference_trace::OperatorSet::default()),
            Outlines::Cff(cff) => {
                let mut work = WorkBudget::new(self.limits.work);
                cff.operators(self.data.as_ref(), glyph, scratch, &self.limits, &mut work)
            }
        }
    }

    /// The control box of `glyph`, read without building its outline: the
    /// `glyf` header box of a TrueType glyph, the box of every point a CFF or CFF2
    /// charstring draws.
    ///
    /// # Errors
    ///
    /// `Invalid` for a glyph outside the face and malformed glyph data (a `glyf`
    /// header cut short, a charstring that fails); `Policy` when a charstring
    /// exceeds `work` or the [`Limits`] depth. No point limit applies.
    pub fn control_box(&self, glyph: GlyphId, work: &mut WorkBudget) -> Result<ControlBox> {
        self.check(glyph)?;
        let data = self.data.as_ref();
        match &self.outlines {
            Outlines::Glyf(table, _) => Ok(table
                .header(data, glyph.0)?
                .map_or(ControlBox::Empty, |header| ControlBox::Glyf(header.bounds))),
            Outlines::Cff(cff) => {
                let bounds = cff.bounds(data, glyph, &self.limits, work)?;
                Ok(bounds.map_or(ControlBox::Empty, ControlBox::Charstring))
            }
        }
    }

    fn glyf_context(&self) -> glyf::Context<'_> {
        glyf::Context {
            data: self.data.as_ref(),
            glyph_count: self.glyph_count,
            limits: &self.limits,
        }
    }

    /// The `hmtx` left side bearing of a glyph known to be in the face.
    fn bearing(&self, glyph: u16) -> i32 {
        i32::from(self.hmtx.bearing(self.data.as_ref(), glyph))
    }

    /// Whether the face is CID-keyed CFF.
    pub fn is_cid_keyed(&self) -> bool {
        matches!(&self.outlines, Outlines::Cff(cff) if cff.is_cid_keyed())
    }
}
