//! CFF and CFF2 outlines in OpenType (Adobe Technical Note 5176; OpenType `CFF2`).
//! Translated from FreeType 2.15.0 (see `docs/provenance.md`).

mod charset;
mod charstring;

pub use charstring::CharstringBounds;
#[cfg(feature = "reference-trace")]
pub use charstring::OperatorSet;
mod dict;
mod hint;
mod index;
mod matrix;
mod number;
mod path;
mod select;
mod variation;

use crate::fixed::wrap32::mul_div;
use crate::fixed::{Scale, div_fix, mul_fix};
use crate::glyf::narrow;
use crate::outline::{Outline, Point};
use crate::read::{Reader, slice};
use crate::sfnt::Table;
use crate::work::charge;
use crate::{GlyphId, Limits};
#[cfg(test)]
pub(crate) use charset::EncodingKind;
use charset::StandardGlyphs;
pub(crate) use charset::{Charset, Encoding};
use dict::{
    CFF_PRIVATE_STACK, CFF_TOP_STACK, CFF2_PRIVATE_STACK, CFF2_TOP_STACK, Entry, Kind, Weights, op,
};
use hint::{Blues, HintDict, HintScale};
pub use index::Index;
use matrix::FontMatrix;
use number::Operand;
use path::Scaling;
use select::FdSelect;
use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};
use variation::{RegionScalar, VariationStore};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Version {
    Cff1,
    Cff2,
}

/// Format ceilings: FDSelect indices are 8-bit in CFF, 16-bit in CFF2.
const MAX_CFF_FONT_DICTS: u32 = 256;
const MAX_CFF2_FONT_DICTS: u32 = 65536;

/// What a glyph's Font DICT provides; a font without Font DICTs has one, from
/// its Top DICT.
#[derive(Clone, Copy, Debug)]
struct FontDict {
    private: Private,
    /// Normalised, and after the Top DICT's for a Font DICT.
    matrix: FontMatrix,
}

#[derive(Clone, Copy, Debug)]
struct Private {
    subrs: Index,
    vsindex: usize,
    /// The values the hinter reads.
    hints: HintDict,
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant, reason = "the encoding table stays inline")]
enum Keying {
    Name {
        standard: StandardGlyphs,
        encoding: Option<Encoding>,
    },
    Cid {
        select: Option<FdSelect>,
    },
    Cff2 {
        select: Option<FdSelect>,
        store: VariationStore,
    },
}

/// A parsed CFF or CFF2 table. Object data stays in the font bytes.
#[derive(Debug)]
pub(crate) struct Cff {
    table: Table,
    charstrings: Index,
    global: Index,
    font_dicts: BudgetVec<FontDict>,
    keying: Keying,
    glyph_count: u16,
    /// The units per em of the Top DICT's normalised FontMatrix; Font DICTs
    /// with other units per em scale their glyphs by the ratio.
    units_per_em: i64,
    /// The face's units per em, from `head`, which bound the hinted scale.
    face_units_per_em: u16,
}

/// The Top DICT of a table, the strings of a `CFF ` one and its global
/// subroutines.
fn open(bytes: &[u8], version: Version) -> Result<(&[u8], Index, Index)> {
    let mut r = Reader::new(bytes);
    let major = r.u8()?;
    r.u8()?; // minor
    let header = usize::from(r.u8()?);
    match (version, major) {
        (Version::Cff1, 1) => {
            r = r.moved_to(header)?;
            let names = Index::parse(&mut r, version)?;
            let tops = Index::parse(&mut r, version)?;
            if names.is_empty() || tops.is_empty() {
                return Err(Error::Invalid("CFF without a font"));
            }
            let strings = Index::parse(&mut r, version)?;
            let global = Index::parse(&mut r, version)?;
            Ok((tops.get(bytes, 0)?, strings, global))
        }
        (Version::Cff2, 2) => {
            let size = usize::from(r.u16()?);
            r = r.moved_to(header)?;
            let top = r.take(size)?;
            Ok((top, Index::default(), Index::parse(&mut r, version)?))
        }
        _ => Err(Error::Invalid("CFF major version")),
    }
}

impl Cff {
    /// The `CFF ` or `CFF2` table at `table`, and the charset of a `CFF `
    /// one. `fvar_axes` is the axis count of the face's `fvar`, zero without
    /// one, which decides the region scalars.
    pub(crate) fn parse<'a>(
        data: &'a [u8],
        table: Table,
        version: Version,
        units_per_em: u16,
        fvar_axes: u16,
        budget: &Budget,
        work: &mut WorkBudget,
    ) -> Result<(Self, Option<Charset<'a>>)> {
        let bytes = slice(data, table.offset, table.len)?;
        let (top, strings, global) = open(bytes, version)?;
        let mut cff = Self {
            table,
            charstrings: Index::default(),
            global,
            font_dicts: BudgetVec::new(budget),
            keying: match version {
                Version::Cff1 => Keying::Name {
                    standard: StandardGlyphs::NONE,
                    encoding: None,
                },
                Version::Cff2 => Keying::Cff2 {
                    select: None,
                    store: VariationStore::new(budget, fvar_axes),
                },
            },
            glyph_count: 0,
            units_per_em: i64::from(units_per_em),
            face_units_per_em: units_per_em,
        };
        let top = cff.font_dict_entries(top, Kind::Top, work)?;
        let mut charstrings = Reader::at(
            bytes,
            top.charstrings
                .ok_or(Error::Invalid("CFF without CharStrings"))?,
        )?;
        cff.charstrings = Index::parse(&mut charstrings, version)?;
        cff.glyph_count = u16::try_from(cff.charstrings.len()).unwrap_or(u16::MAX);
        if cff.glyph_count == 0 {
            return Err(Error::Invalid("CFF without glyphs"));
        }
        if top.charstring_type != 2 {
            return Err(Error::Unsupported("CFF CharstringType other than 2"));
        }
        if top.synthetic {
            return Err(Error::Unsupported("synthetic CFF font"));
        }
        if let Keying::Cff2 { store, .. } = &mut cff.keying
            && let Some(vstore) = top.vstore
        {
            store.read(bytes, vstore, work)?;
        }
        let top_matrix = top
            .matrix
            .unwrap_or(FontMatrix::identity(i64::from(units_per_em)))
            .normalized();
        cff.units_per_em = top_matrix.units_per_em();
        let charset = match version {
            Version::Cff1 => {
                let (count, at) = (cff.glyph_count, top.charset);
                Some(Charset::read(count, bytes, at, strings, budget, work)?)
            }
            Version::Cff2 => None,
        };
        if let Some(charset) = charset.as_ref().filter(|_| !top.ros) {
            cff.keying = Keying::Name {
                standard: charset.standard_glyphs(work)?,
                encoding: Encoding::read(charset, top.encoding, budget)?,
            };
            let private = cff.private_dict(bytes, top.private, work)?;
            cff.font_dicts.try_reserve_exact(1)?;
            cff.font_dicts
                .try_push(FontDict {
                    private,
                    matrix: top_matrix,
                })
                .map_err(|e| e.error)?;
        } else {
            let select = cff.read_font_dicts(bytes, &top, top_matrix, work)?;
            cff.keying = match cff.keying {
                Keying::Cff2 { store, .. } => Keying::Cff2 { select, store },
                Keying::Name { .. } | Keying::Cid { .. } => Keying::Cid { select },
            };
        }
        Ok((cff, charset))
    }

    /// Reads the FDArray of a CID-keyed or CFF2 face, each Font DICT with
    /// its Private DICT and its matrix after the Top DICT's normalised
    /// `top_matrix`, and the FDSelect that chooses among them.
    fn read_font_dicts(
        &mut self,
        bytes: &[u8],
        top: &Top,
        top_matrix: FontMatrix,
        work: &mut WorkBudget,
    ) -> Result<Option<FdSelect>> {
        let version = self.version();
        let mut array = Reader::at(
            bytes,
            top.fd_array.ok_or(Error::Invalid("CFF without FDArray"))?,
        )?;
        let fonts = Index::parse(&mut array, version)?;
        let ceiling = match version {
            Version::Cff1 => MAX_CFF_FONT_DICTS,
            Version::Cff2 => MAX_CFF2_FONT_DICTS,
        };
        if fonts.is_empty() || fonts.len() > ceiling {
            return Err(Error::Invalid("CFF FDArray size"));
        }
        let count = usize::try_from(fonts.len()).map_err(|_| Error::Overflow)?;
        charge(work, count)?;
        self.font_dicts.try_reserve_exact(count)?;
        for i in 0..fonts.len() {
            let font = self.font_dict_entries(fonts.get(bytes, i)?, Kind::Font, work)?;
            // A Font DICT with its own ROS has no Private DICT to FreeType.
            let (location, matrix) = (font.private.filter(|_| !font.ros), font.matrix);
            // FreeType concatenates with the Top DICT's matrix only when the
            // Top DICT has one, and normalises copies of it again.
            let matrix = match (matrix, top.matrix) {
                (Some(own), Some(_)) => own.after(&top_matrix),
                (Some(own), None) => own,
                (None, _) => top_matrix,
            };
            let private = self.private_dict(bytes, location, work)?;
            self.font_dicts
                .try_push(FontDict {
                    private,
                    matrix: matrix.normalized(),
                })
                .map_err(|e| e.error)?;
        }
        match top.fd_select {
            Some(offset) => FdSelect::read(bytes, offset, self.glyph_count, version).map(Some),
            None if fonts.len() == 1 => Ok(None),
            None => Err(Error::Invalid("CFF without FDSelect")),
        }
    }

    pub(crate) const fn glyph_count(&self) -> u16 {
        self.glyph_count
    }

    pub(crate) const fn is_cid_keyed(&self) -> bool {
        matches!(self.keying, Keying::Cid { .. })
    }

    pub(crate) const fn version(&self) -> Version {
        match self.keying {
            Keying::Name { .. } | Keying::Cid { .. } => Version::Cff1,
            Keying::Cff2 { .. } => Version::Cff2,
        }
    }

    /// Parses a DICT of `kind`: entries [`op::min_operands`] does not know
    /// in it are skipped, and one with fewer operands than it asks for fails
    /// the parse. `weights` gives the region scalars a CFF2 Private DICT's
    /// `blend` applies.
    fn dict<'a, 's>(
        &'s self,
        bytes: &'a [u8],
        kind: Kind,
        weights: Option<&dyn Fn(usize) -> Result<Weights<'s>>>,
        work: &mut WorkBudget,
        mut apply: impl FnMut(Entry<'a, '_>) -> Result<()>,
    ) -> Result<()> {
        let version = self.version();
        let checked = |entry: Entry<'a, '_>| match op::min_operands(version, kind, entry.operator) {
            None => Ok(()),
            Some(n) if entry.operands.len() < n => Err(Error::Invalid("CFF DICT operand count")),
            Some(_) => apply(entry),
        };
        match (version, kind) {
            (Version::Cff1, Kind::Private) => {
                dict::parse::<CFF_PRIVATE_STACK>(bytes, work, None, checked)
            }
            (Version::Cff1, _) => dict::parse::<CFF_TOP_STACK>(bytes, work, None, checked),
            (Version::Cff2, Kind::Private) => {
                dict::parse::<CFF2_PRIVATE_STACK>(bytes, work, weights, checked)
            }
            (Version::Cff2, _) => dict::parse::<CFF2_TOP_STACK>(bytes, work, None, checked),
        }
    }

    /// The entries of the Top DICT, or of a Font DICT, which is read as a
    /// Top DICT in CFF.
    fn font_dict_entries(&self, bytes: &[u8], kind: Kind, work: &mut WorkBudget) -> Result<Top> {
        let mut top = Top {
            charstring_type: 2,
            ..Top::default()
        };
        self.dict(bytes, kind, None, work, |Entry { operator, operands }| {
            // FreeType reads the first operand of each, offsets into unsigned
            // fields; `min_operands` checked that there are enough.
            let first = operands[0];
            match operator {
                op::CHAR_STRINGS => top.charstrings = Some(first.unsigned()),
                op::CHARSET => top.charset = first.unsigned(),
                op::ENCODING => top.encoding = first.unsigned(),
                op::PRIVATE => top.private = Some(private_location(operands)?),
                op::FD_ARRAY => top.fd_array = Some(first.unsigned()),
                op::FD_SELECT => top.fd_select = Some(first.unsigned()),
                op::VSTORE => top.vstore = Some(first.unsigned()),
                // A registry of 0xFFFF marks no ROS.
                op::ROS => top.ros = first.integer() as u32 != 0xffff,
                op::SYNTHETIC_BASE => top.synthetic = true,
                op::CHARSTRING_TYPE => top.charstring_type = first.integer(),
                op::MULTIPLE_MASTER if !(2..=16).contains(&first.integer()) => {
                    return Err(Error::Invalid("CFF MultipleMaster design count"));
                }
                op::FONT_MATRIX => top.matrix = Some(FontMatrix::parse(operands)?),
                // `maxstack` sizes the Private DICT's stack, but FreeType clamps
                // it to `CFF2_MAXSTACK` both ways.
                _ => {}
            }
            Ok(())
        })?;
        Ok(top)
    }

    /// The Private DICT at `location` (size, offset): none, or one at offset
    /// or size zero, leaves no local subroutines and zeros for the hinter's
    /// values; else the DICT's entries over the defaults.
    ///
    /// A first parse weighs the deltas of every `blend` zero, and gives the
    /// local subroutines and `vsindex`. In a face with variations and `fvar`
    /// a second parse applies the region scalars of the default instance,
    /// and the hinter takes its values from that one, uncorrected up to the
    /// error should it fail.
    fn private_dict(
        &self,
        table: &[u8],
        location: Option<(usize, usize)>,
        work: &mut WorkBudget,
    ) -> Result<Private> {
        let mut private = Private {
            subrs: Index::default(),
            vsindex: 0,
            hints: HintDict::ABSENT,
        };
        let Some((size, offset)) = location.filter(|&(size, offset)| size > 0 && offset > 0) else {
            return Ok(private);
        };
        let bytes = slice(table, offset, size)?;
        let zero = |i| {
            self.variations()?
                .scalars(i)
                .map(|s| Weights::Zero(s.len()))
        };
        let (opened, parsed) = self.read_private(bytes, &zero, work);
        parsed?;
        private.vsindex = opened.vsindex;
        private.hints = opened.hints;
        if matches!(&self.keying, Keying::Cff2 { store, .. } if store.varies()) {
            let regions = |i| self.blend_scalars(i).map(Weights::Regions);
            private.hints = self.read_private(bytes, &regions, work).0.hints;
        }
        if let Some(relative) = opened.subrs {
            let at = offset.checked_add(relative).ok_or(Error::Overflow)?;
            private.subrs = Index::parse(&mut Reader::at(table, at)?, self.version())?;
        }
        Ok(private)
    }

    /// One parse of a Private DICT's `bytes` with `weights` for its blends:
    /// what it read, and how it ended. The hinter's values are corrected
    /// ([`HintDict::sanitize`]) only when the parse succeeds.
    fn read_private<'s>(
        &'s self,
        bytes: &[u8],
        weights: &dyn Fn(usize) -> Result<Weights<'s>>,
        work: &mut WorkBudget,
    ) -> (PrivateValues, Result<()>) {
        let mut values = PrivateValues {
            subrs: None,
            vsindex: 0,
            hints: HintDict::DEFAULTS,
        };
        let hints = &mut values.hints;
        let parsed = self.dict(bytes, Kind::Private, Some(weights), work, |entry| {
            let (operator, operands) = (entry.operator, entry.operands);
            let fixed = |o: &Operand<'_>| o.fixed(0);
            match operator {
                op::SUBRS => values.subrs = Some(operands[0].unsigned()),
                op::VSINDEX => values.vsindex = operands[0].unsigned(),
                op::BLUE_VALUES => hints.blue_values.set(operands.iter().map(fixed)),
                op::OTHER_BLUES => hints.other_blues.set(operands.iter().map(fixed)),
                op::FAMILY_BLUES => hints.family_blues.set(operands.iter().map(fixed)),
                op::FAMILY_OTHER_BLUES => {
                    hints.family_other_blues.set(operands.iter().map(fixed));
                }
                op::BLUE_SCALE => hints.blue_scale = operands[0].fixed(3),
                op::BLUE_SHIFT => hints.blue_shift = operands[0].integer(),
                op::BLUE_FUZZ => hints.blue_fuzz = operands[0].integer(),
                // LanguageGroup keeps its low 32 bits.
                op::LANGUAGE_GROUP => hints.language_group = operands[0].integer() as i32,
                _ => {}
            }
            Ok(())
        });
        if parsed.is_ok() {
            values.hints.sanitize();
        }
        (values, parsed)
    }

    /// The Font DICT of `glyph`.
    fn font_dict(&self, table: &[u8], glyph: u32) -> Result<&FontDict> {
        let select = match self.keying {
            Keying::Name { .. } => None,
            Keying::Cid { select } | Keying::Cff2 { select, .. } => select,
        };
        let fd = match select {
            None => 0,
            Some(select) => select
                .font_dict(table, glyph)
                .ok_or(Error::Invalid("glyph outside CFF FDSelect"))?,
        };
        self.font_dicts
            .as_slice()
            .get(fd)
            .ok_or(Error::Invalid("CFF FDSelect index outside FDArray"))
    }

    /// The Private DICT values of `glyph`.
    fn private(&self, table: &[u8], glyph: u32) -> Result<&Private> {
        Ok(&self.font_dict(table, glyph)?.private)
    }

    /// The region scalars a `blend` applies under `vsindex`.
    fn blend_scalars(&self, vsindex: usize) -> Result<&[RegionScalar]> {
        self.variations()?.blend_scalars(vsindex)
    }

    fn variations(&self) -> Result<&VariationStore> {
        match &self.keying {
            Keying::Cff2 { store, .. } => Ok(store),
            _ => Err(Error::Invalid("CFF2 vsindex outside the variation store")),
        }
    }

    /// The first glyph of a name-keyed face whose charset SID is `sid`, one of
    /// the Standard encoding's.
    fn standard_glyph(&self, sid: u16) -> Option<u32> {
        match &self.keying {
            Keying::Name { standard, .. } => standard.glyph(sid),
            Keying::Cid { .. } | Keying::Cff2 { .. } => None,
        }
    }

    /// The face's encoding, where it maps a code.
    pub(crate) const fn encoding(&self) -> Option<&Encoding> {
        match &self.keying {
            Keying::Name { encoding, .. } => encoding.as_ref(),
            _ => None,
        }
    }

    /// The operators `glyph`'s program executes; `outline` is scratch storage.
    #[cfg(feature = "reference-trace")]
    pub(crate) fn operators(
        &self,
        data: &[u8],
        glyph: GlyphId,
        outline: &mut Outline,
        limits: &Limits,
        work: &mut WorkBudget,
    ) -> Result<OperatorSet> {
        charstring::operators(
            self,
            self.table.bytes(data),
            u32::from(glyph.0),
            outline,
            limits,
            work,
        )
    }

    /// The bounds of what `glyph`'s program draws, without building it.
    pub(crate) fn bounds(
        &self,
        data: &[u8],
        glyph: GlyphId,
        limits: &Limits,
        work: &mut WorkBudget,
    ) -> Result<Option<CharstringBounds>> {
        charstring::bounds(
            self,
            self.table.bytes(data),
            u32::from(glyph.0),
            limits,
            work,
        )
    }

    /// Loads `glyph` into `outline` as FreeType's CFF loader does without
    /// hinting: built in whole font units, through its Font DICT's FontMatrix,
    /// then multiplied by the 16.16 `scale` ([`Scale::UNITS`] for font units).
    pub(crate) fn load(
        &self,
        data: &[u8],
        glyph: GlyphId,
        scale: Scale,
        outline: &mut Outline,
        limits: &Limits,
        work: &mut WorkBudget,
    ) -> Result<()> {
        let table = self.table.bytes(data);
        let index = u32::from(glyph.0);
        charstring::outline(
            self,
            table,
            index,
            &Scaling::UNHINTED,
            outline,
            limits,
            work,
        )?;
        let (matrix, scale) = self.placement(table, glyph, scale)?;
        if !matrix.is_identity() || scale != Scale::UNITS {
            for p in outline.points_mut() {
                let (x, y) = matrix.point((i64::from(p.point.x), i64::from(p.point.y)));
                p.point = Point::new(narrow(mul_fix(x, scale.x))?, narrow(mul_fix(y, scale.y))?);
            }
        }
        Ok(())
    }

    /// Loads `glyph` into `outline` hinted, as FreeType's default load leaves
    /// it (Adobe's hinter, without stem darkening), before any grid fitting
    /// of its metrics: the charstring is hinted at a 64th of the 16.16
    /// `scale`, rounded, into 26.6 pixels, which then go through its Font
    /// DICT's FontMatrix and are moved by the matrix offset in font units,
    /// unscaled. A Font DICT with other units per em adjusts the scale first,
    /// as [`Self::load`] does.
    ///
    /// The hinter refuses scales beyond 2000 pixels per em, which then load as
    /// [`Self::load`] loads them, as FreeType retries them unhinted; a scale
    /// below 32 fails the glyph (`Error::Invalid`), as it fails FreeType's
    /// load.
    pub(crate) fn load_hinted(
        &self,
        data: &[u8],
        glyph: GlyphId,
        scale: Scale,
        outline: &mut Outline,
        limits: &Limits,
        work: &mut WorkBudget,
    ) -> Result<()> {
        let table = self.table.bytes(data);
        let (matrix, adjusted) = self.placement(table, glyph, scale)?;
        // A 64th of the scale, rounded, in 32 bits.
        let hinted = |s: i64| (s as u32).wrapping_add(32).cast_signed() / 64;
        let (x, y) = (hinted(adjusted.x), hinted(adjusted.y));
        // The hinter needs positive scales.
        if x <= 0 || y <= 0 {
            return Err(Error::Invalid("CFF hinting scale below 1/64"));
        }
        let units = self.face_units_per_em;
        let most = div_fix(2000 << 16, i64::from(units) << 16) as i32;
        if units > 0x7fff || x > most || y > most {
            return self.load(data, glyph, scale, outline, limits, work);
        }
        let index = u32::from(glyph.0);
        let (x, y) = (HintScale(x), HintScale(y));
        let scaling = Scaling {
            x,
            y,
            blues: Some(Blues::new(&self.private(table, index)?.hints, y)),
        };
        charstring::outline(self, table, index, &scaling, outline, limits, work)?;
        if !matrix.is_identity() {
            for p in outline.points_mut() {
                let (x, y) = matrix.point((i64::from(p.point.x), i64::from(p.point.y)));
                p.point = Point::new(narrow(x)?, narrow(y)?);
            }
        }
        Ok(())
    }

    /// The horizontal and vertical advances as reported by [`Self::load`],
    /// through the glyph's FontMatrix and scale.
    pub(crate) fn advances(
        &self,
        data: &[u8],
        glyph: GlyphId,
        horizontal: u16,
        vertical: i32,
        scale: Scale,
    ) -> Result<(i64, i64)> {
        let (matrix, scale) = self.placement(self.table.bytes(data), glyph, scale)?;
        let (x, y) = matrix.advances(i64::from(horizontal), i64::from(vertical));
        Ok((mul_fix(x, scale.x), mul_fix(y, scale.y)))
    }

    /// The FontMatrix of `glyph` and `scale` adjusted for its Font DICT's
    /// units per em.
    fn placement(&self, table: &[u8], glyph: GlyphId, scale: Scale) -> Result<(FontMatrix, Scale)> {
        let dict = self.font_dict(table, u32::from(glyph.0))?;
        let own = dict.matrix.units_per_em();
        let scale = if own == self.units_per_em {
            scale
        } else {
            Scale {
                x: mul_div(scale.x, self.units_per_em, own),
                y: mul_div(scale.y, self.units_per_em, own),
            }
        };
        Ok((dict.matrix, scale))
    }
}

/// What one parse of a Private DICT reads.
struct PrivateValues {
    subrs: Option<usize>,
    vsindex: usize,
    hints: HintDict,
}

/// The Top or Font DICT entries this reader uses.
#[derive(Debug, Default)]
struct Top {
    charstrings: Option<usize>,
    charset: usize,
    encoding: usize,
    private: Option<(usize, usize)>,
    fd_array: Option<usize>,
    fd_select: Option<usize>,
    vstore: Option<usize>,
    ros: bool,
    synthetic: bool,
    charstring_type: i64,
    matrix: Option<FontMatrix>,
}

/// The size and offset of `Private`, which FreeType refuses negative.
fn private_location(operands: &[Operand<'_>]) -> Result<(usize, usize)> {
    let [size, offset] = [operands[0], operands[1]].map(Operand::integer);
    if size < 0 || offset < 0 {
        return Err(Error::Invalid("CFF Private DICT size or offset"));
    }
    Ok((size as usize, offset as usize))
}

#[cfg(test)]
#[path = "../../tests/support/cff.rs"]
mod authoring;

#[cfg(test)]
mod tests {
    use super::authoring::{CffProgram, charstring, number};
    use super::{Cff, HintDict, Keying, VariationStore, Version, dict};
    use crate::fixed::Scale;
    use crate::outline::Outline;
    use crate::sfnt::Table;
    use crate::{GlyphId, Limits};
    use triergon_core::{Budget, Error, Result, WorkBudget};

    /// A name-keyed CFF table whose glyph 1 is the charstring `glyph`, with
    /// `private` added to its Private DICT, at 1000 units per em.
    fn table(glyph: &str, private: Vec<u8>) -> Vec<u8> {
        CffProgram {
            glyphs: vec![charstring("endchar"), charstring(glyph)],
            global: Vec::new(),
            local: Vec::new(),
            charset: None,
            strings: Vec::new(),
            encoding: None,
            matrix: None,
            nominal_width: 0,
            private,
        }
        .build()
    }

    /// `table`, a whole name-keyed CFF table, at 1000 units per em.
    fn parsed(table: &[u8]) -> Result<Cff> {
        let budget = Budget::new(1 << 20).unwrap();
        let whole = Table {
            offset: 0,
            len: table.len(),
        };
        let mut work = WorkBudget::new(1 << 20);
        let parsed = Cff::parse(table, whole, Version::Cff1, 1000, 0, &budget, &mut work);
        parsed.map(|(cff, _)| cff)
    }

    /// The points of glyph 1 at the 16.16 `scale`, hinted or not.
    fn points(table: &[u8], scale: i64, hinted: bool) -> Vec<(i32, i32)> {
        try_points(table, scale, hinted).unwrap()
    }

    /// The points of glyph 1, or why it does not load.
    fn try_points(table: &[u8], scale: i64, hinted: bool) -> Result<Vec<(i32, i32)>> {
        let cff = parsed(table).unwrap();
        let (budget, mut work) = (Budget::new(1 << 20).unwrap(), WorkBudget::new(1 << 20));
        let mut outline = Outline::new(&budget);
        let (glyph, scale) = (GlyphId(1), Scale { x: scale, y: scale });
        let limits = Limits::default();
        if hinted {
            cff.load_hinted(table, glyph, scale, &mut outline, &limits, &mut work)
        } else {
            cff.load(table, glyph, scale, &mut outline, &limits, &mut work)
        }?;
        let points = outline.points().len() as u32;
        assert!(outline.contour_ends() == [points] || points == 0);
        Ok(outline
            .points()
            .iter()
            .map(|p| (p.point.x, p.point.y))
            .collect())
    }

    /// A rectangle from (0, `bottom`), 100 wide, through `heights` above it.
    fn rectangle(bottom: i16, heights: &[i16]) -> String {
        let heights: String = heights.iter().map(|h| format!("{h} vlineto ")).collect();
        format!("0 {bottom} rmoveto 100 hlineto {heights}-100 hlineto endchar")
    }

    /// Two in 16.16, whose 64th FreeType's hinter scales by: 2048, exactly a
    /// 32nd of a pixel per unit, so unhinted points double.
    const TWO: i64 = 2 << 16;

    #[test]
    fn an_open_face_keeps_nothing_for_each_glyph_or_string_id() {
        // The supplement gives code 65 to SID 65000, glyph 1.
        let program = |sid: u16| {
            let [high, low] = sid.to_be_bytes();
            CffProgram {
                glyphs: vec![charstring("endchar"); 400],
                global: Vec::new(),
                local: Vec::new(),
                charset: Some((0..399).map(|glyph| sid - glyph).collect()),
                strings: Vec::new(),
                encoding: Some(vec![0x80, 0, 1, 65, high, low]),
                matrix: None,
                nominal_width: 0,
                private: Vec::new(),
            }
            .build()
        };
        let retained = |table: &[u8]| {
            let budget = Budget::new(1 << 20).unwrap();
            let before = budget.used();
            let whole = Table {
                offset: 0,
                len: table.len(),
            };
            let mut work = WorkBudget::new(1 << 20);
            let version = Version::Cff1;
            let (cff, charset) =
                Cff::parse(table, whole, version, 1000, 0, &budget, &mut work).unwrap();
            assert_eq!(charset.unwrap().names().count(), 400);
            assert_eq!(cff.encoding().unwrap().glyphs[65], 1);
            budget.used() - before
        };
        // One Font DICT, whatever the charset holds.
        assert_eq!(retained(&program(65000)), size_of::<super::FontDict>());
        assert_eq!(retained(&program(500)), size_of::<super::FontDict>());
    }

    #[test]
    fn a_missing_or_empty_private_dict_reads_as_none() {
        let glyph = table(&rectangle(0, &[50]), Vec::new());
        let cff = parsed(&glyph).unwrap();
        let mut work = WorkBudget::new(1 << 20);
        // Offset zero with a size, size zero, or none: nothing is read.
        for location in [Some((5, 0)), Some((0, 40)), None] {
            let private = cff.private_dict(&glyph, location, &mut work).unwrap();
            assert_eq!(private.subrs.len(), 0);
            assert_eq!(private.hints, HintDict::ABSENT);
        }
    }

    /// The unhinted points of glyph 1, `glyph` run as a CFF2 charstring
    /// over a variation store of one region that weighs one.
    fn cff2_points(glyph: &str) -> Result<Vec<(i32, i32)>> {
        cff2_table_points(&table(glyph, Vec::new()), &Limits::default())
    }

    /// As [`cff2_points`], of a whole CFF table and within `limits`.
    fn cff2_table_points(table: &[u8], limits: &Limits) -> Result<Vec<(i32, i32)>> {
        let mut cff = parsed(table)?;
        let (budget, mut work) = (Budget::new(1 << 20).unwrap(), WorkBudget::new(1 << 20));
        cff.keying = Keying::Cff2 {
            select: None,
            store: VariationStore::of_one_region(&budget)?,
        };
        let mut outline = Outline::new(&budget);
        let scale = Scale { x: TWO, y: TWO };
        cff.load(table, GlyphId(1), scale, &mut outline, limits, &mut work)?;
        Ok(outline
            .points()
            .iter()
            .map(|p| (p.point.x, p.point.y))
            .collect())
    }

    #[test]
    fn cff2_subroutines_stop_at_the_callers_depth_and_at_64_calls() {
        // Global subroutine 0, numbered -107 with the bias, calls itself.
        let table = CffProgram {
            glyphs: vec![charstring("endchar"), charstring("-107 callgsubr")],
            global: vec![charstring("-107 callgsubr")],
            local: Vec::new(),
            charset: None,
            strings: Vec::new(),
            encoding: None,
            matrix: None,
            nominal_width: 0,
            private: Vec::new(),
        }
        .build();
        let nested = |depth| {
            let limits = Limits {
                depth,
                ..Limits::default()
            };
            cff2_table_points(&table, &limits)
        };
        let limited = Err(Error::Policy("charstring subroutine depth"));
        assert_eq!(nested(Limits::default().depth), limited);
        assert_eq!(nested(63), limited);
        assert_eq!(
            nested(u32::MAX),
            Err(Error::Invalid("charstring subroutines nest too deeply"))
        );
    }

    #[test]
    fn charstring_vsindex_follows_freetypes_cff2_interpreter() {
        // 10 5 1 blend: 15 with the region's 5.
        let path = "0 100 rmoveto 10 5 1 blend hlineto 50 vlineto";
        let drawn = [(0, 200), (30, 200), (30, 300)];
        assert_eq!(cff2_points(path), Ok(drawn.to_vec()));
        // A negative vsindex is ignored.
        assert_eq!(
            cff2_points(&format!("-1 vsindex {path}")),
            Ok(drawn.to_vec())
        );
        // One outside the variation store fails only at a blend.
        assert_eq!(
            cff2_points(&format!("5 vsindex {path}")),
            Err(Error::Invalid("CFF2 vsindex outside the variation store"))
        );
        assert_eq!(
            cff2_points("5 vsindex 0 100 rmoveto 15 hlineto 50 vlineto"),
            Ok(drawn.to_vec())
        );
        // vsindex after a blend is refused.
        assert_eq!(
            cff2_points(&format!("{path} 0 vsindex")),
            Err(Error::Invalid("CFF2 vsindex after blend"))
        );
    }

    #[test]
    fn top_dict_entries_read_as_freetype_reads_them() {
        let cff = parsed(&table(&rectangle(0, &[50]), Vec::new())).unwrap();
        let top =
            |bytes: &[u8]| cff.font_dict_entries(bytes, dict::Kind::Top, &mut WorkBudget::new(100));
        // An offset reads the first of its operands.
        assert_eq!(top(&[239, 240, 17]).unwrap().charstrings, Some(100));
        assert!(top(&[17]).is_err());
        // A registry of 0xFFFF is no ROS; -1 in two bytes is 0xFFFFFFFF.
        assert!(!top(&[29, 0, 0, 0xff, 0xff, 139, 139, 12, 30]).unwrap().ros);
        assert!(top(&[28, 0xff, 0xff, 139, 139, 12, 30]).unwrap().ros);
        assert!(top(&[139, 139, 139, 12, 30]).unwrap().ros);
        assert!(top(&[139, 139, 12, 30]).is_err());
        // MultipleMaster needs five operands and 2 to 16 designs; FontBBox four.
        assert!(top(&[141, 139, 139, 139, 139, 12, 24]).is_ok());
        assert!(top(&[140, 139, 139, 139, 139, 12, 24]).is_err());
        assert!(top(&[139, 139, 139, 5]).is_err());
        // A negative Private DICT size fails.
        assert!(top(&[138, 139, 18]).is_err());
        // Operators FreeType does not know are skipped with their operands.
        assert!(top(&[14, 239, 17]).is_ok());
        // A CFF Font DICT is read as a Top DICT: a bad MultipleMaster fails
        // it, and its own ROS is read, which makes FreeType skip its Private.
        let font = |bytes: &[u8]| {
            cff.font_dict_entries(bytes, dict::Kind::Font, &mut WorkBudget::new(100))
        };
        assert!(font(&[140, 139, 139, 139, 139, 12, 24]).is_err());
        let with_ros = font(&[139, 139, 139, 12, 30, 149, 239, 18]).unwrap();
        assert!(with_ros.ros && with_ros.private == Some((10, 100)));
    }

    #[test]
    fn a_failed_private_dict_reparse_keeps_what_it_read_unsanitised() {
        let mut cff = parsed(&table(&rectangle(0, &[50]), Vec::new())).unwrap();
        let mut work = WorkBudget::new(1 << 20);
        let budget = Budget::new(1 << 20).unwrap();
        cff.keying = Keying::Cff2 {
            select: None,
            store: VariationStore::new(&budget, 0),
        };
        // BlueShift 2000, then a blend whose blend vector cannot be built.
        let bytes = [28, 0x07, 0xd0, 12, 10, 139, 139, 140, 23];
        let failing = |_| {
            Err(Error::Invalid(
                "CFF2 variation store and fvar axis counts differ",
            ))
        };
        let (values, parsed) = cff.read_private(&bytes, &failing, &mut work);
        assert!(parsed.is_err());
        assert_eq!(values.hints.blue_shift, 2000);
        // A parse that succeeds corrects it to FreeType's default.
        let (values, parsed) = cff.read_private(&bytes[..5], &failing, &mut work);
        assert!(parsed.is_ok());
        assert_eq!(values.hints.blue_shift, 7);
    }

    #[test]
    fn private_dict_entries_freetype_reads_need_their_operand() {
        let parse = |private: Vec<u8>| parsed(&table(&rectangle(0, &[50]), private)).map(|_| ());
        // StdHW, StdVW, ForceBold, ForceBoldThreshold, lenIV,
        // ExpansionFactor, initialRandomSeed, defaultWidthX, nominalWidthX.
        for operator in [
            &[10][..],
            &[11],
            &[12, 14],
            &[12, 15],
            &[12, 16],
            &[12, 18],
            &[12, 19],
            &[20],
            &[21],
        ] {
            assert!(parse(operator.to_vec()).is_err(), "{operator:?}");
            assert!(
                parse([&[139][..], operator].concat()).is_ok(),
                "{operator:?}"
            );
        }
        // CFF2 has no widths, ForceBold, lenIV or seed: FreeType skips them.
        let private = |op| dict::op::min_operands(Version::Cff2, dict::Kind::Private, op);
        assert!(
            [20, 21, 0x0c0e, 0x0c0f, 0x0c10, 0x0c13]
                .into_iter()
                .all(|op| private(op).is_none())
        );
        assert!(
            [10, 11, 0x0c12, 22]
                .into_iter()
                .all(|op| private(op) == Some(1))
        );
        // Nor CFF2 Top DICTs the charset, Encoding or ROS of CFF.
        let top = |op| dict::op::min_operands(Version::Cff2, dict::Kind::Top, op);
        assert_eq!([15, 16, 0x0c1e].map(top), [None; 3]);
    }

    #[test]
    fn a_glyph_without_stems_scales_uniformly_at_the_hinted_scale() {
        let glyph = table("10 20 rmoveto 100 hlineto 50 50 rlineto", Vec::new());
        assert_eq!(points(&glyph, TWO, true), [(20, 40), (220, 40), (320, 140)]);
        assert_eq!(points(&glyph, TWO, false), points(&glyph, TWO, true));
        // At 100000 the hinter scales by (100000 + 32) / 64 = 1563: 110 units
        // are 110 × 1563 = 171930 in 16.16, 167 in 26.6 after `>> 10`, where
        // the unhinted 110 × 100000 / 65536 rounds to 168.
        assert_eq!(
            points(&glyph, 100_000, true),
            [(15, 30), (167, 30), (244, 106)]
        );
        assert_eq!(
            points(&glyph, 100_000, false),
            [(15, 31), (168, 31), (244, 107)]
        );
    }

    #[test]
    fn a_stem_pair_moves_its_nearer_edge_onto_a_pixel() {
        // hstem 100 50: edges at 100 × 2048 = 3.125 and 4.6875 pixels. The
        // initial map holds only the synthetic edge at zero, which places the
        // stem where the scale does; adjusting the map moves the pair
        // down by 0.125 (less than up by 0.3125) to 3 and 4.5625 pixels, 192
        // and 292 in 26.6, and points below follow at the nominal scale.
        let glyph = table(
            &format!("100 50 hstem {}", rectangle(100, &[50])),
            Vec::new(),
        );
        assert_eq!(
            points(&glyph, TWO, true),
            [(0, 192), (200, 192), (200, 292), (0, 292)]
        );
        assert_eq!(
            points(&glyph, TWO, false),
            [(0, 200), (200, 200), (200, 300), (0, 300)]
        );
    }

    #[test]
    fn a_hint_mask_switches_maps_after_the_element_before_it() {
        // hstemhm 100 50 150 50: stems at 100-150 and 300-350. The first mask
        // selects the lower, placed at 3 and 4.5625 pixels as above; the
        // second the upper, at 9.375 and 10.9375 pixels, moved up by 0.0625
        // to 9.4375 and 11, 604 and 704 in 26.6. The point at 150 ends the
        // line before the second mask, so the first map still places it, and
        // the closing line ends where the first map put the start.
        let glyph = table(
            "100 50 150 50 hstemhm hintmask 0x80 0 100 rmoveto 100 hlineto 50 vlineto \
             hintmask 0x40 150 vlineto 50 vlineto -100 hlineto endchar",
            Vec::new(),
        );
        assert_eq!(
            points(&glyph, TWO, true),
            [
                (0, 192),
                (200, 192),
                (200, 292),
                (200, 604),
                (200, 704),
                (0, 704)
            ]
        );
    }

    #[test]
    fn a_blue_zone_captures_a_ghost_edge() {
        // BlueValues -10 0 500 510 and the default BlueScale: 2597 in 16.16
        // is above the scale, 2048, so overshoot is suppressed and zones are
        // boosted by 0.6 - 0.6 × 2048 / 2597, 8313. The top zone's flat edge,
        // 500 × 2048 + 8313, rounds to 16 pixels. hstem 505 -20, a ghost top
        // edge at 505, is captured there (1024 in 26.6, unhinted 1010); the
        // glyph's other points lie below the map's only edge and keep the
        // nominal scale from it: 0 maps to 16 - 505 / 32 pixels, 14 in 26.6.
        let blues = [number(-10), number(10), number(500), number(10), vec![6]].concat();
        let glyph = table(&format!("505 -20 hstem {}", rectangle(0, &[505])), blues);
        assert_eq!(
            points(&glyph, TWO, true),
            [(0, 14), (200, 14), (200, 1024), (0, 1024)]
        );
        assert_eq!(
            points(&glyph, TWO, false),
            [(0, 0), (200, 0), (200, 1010), (0, 1010)]
        );
    }

    #[test]
    fn sizes_beyond_2000_pixels_per_em_load_unhinted() {
        // (8388672 + 32) / 64 = 131073 is above 2000 / 1000 in 16.16.
        let glyph = table(
            &format!("100 50 hstem {}", rectangle(100, &[50])),
            Vec::new(),
        );
        let big = 8_388_672;
        assert_eq!(points(&glyph, big, true), points(&glyph, big, false));
        assert_eq!(points(&glyph, big, false)[1], (12800, 12800));
    }

    /// `count` horizontal stems 10 units high, 5 apart, declared by `hstem`
    /// operators of at most 20 stems each.
    fn many_stems(count: usize) -> String {
        let hstem = |first: usize| "5 10 ".repeat((count - first).min(20)) + "hstem ";
        (0..count).step_by(20).map(hstem).collect()
    }

    #[test]
    fn stems_declared_after_the_first_move_are_ignored() {
        // Eight stems take one mask byte. A ninth after the move would make
        // the hint mask two bytes long and swallow the hlineto's operand.
        let glyph = format!(
            "{}0 100 rmoveto 300 50 hstem hintmask 0xff 100 hlineto 50 vlineto -100 hlineto endchar",
            many_stems(8)
        );
        let glyph = table(&glyph, Vec::new());
        let square = [(0, 200), (200, 200), (200, 300), (0, 300)];
        assert_eq!(points(&glyph, TWO, false), square);
        assert_eq!(points(&glyph, TWO, true).len(), 4);
    }

    #[test]
    fn a_later_mask_with_operands_reads_no_mask_bytes() {
        // After the first mask fixes the stems, `1 2 hintmask` is skipped and
        // the bytes after it run as charstring: vlineto 50.
        let glyph = table(
            "100 50 hstemhm hintmask 0x80 0 100 rmoveto 100 hlineto 1 2 hintmask \
             50 vlineto -100 hlineto endchar",
            Vec::new(),
        );
        let square = [(0, 200), (200, 200), (200, 300), (0, 300)];
        assert_eq!(points(&glyph, TWO, false), square);
        assert_eq!(points(&glyph, TWO, true).len(), 4);
    }

    #[test]
    fn more_than_96_stems_fail_only_once_a_mask_or_move_uses_them() {
        let unused = many_stems(100) + "endchar";
        assert_eq!(
            try_points(&table(&unused, Vec::new()), TWO, false),
            Ok(Vec::new())
        );
        let moved = many_stems(100) + &rectangle(0, &[50]);
        for hinted in [false, true] {
            assert_eq!(
                try_points(&table(&moved, Vec::new()), TWO, hinted),
                Err(Error::Invalid("more than 96 stem hints"))
            );
        }
        // 96 stems still load.
        let most = many_stems(96) + &rectangle(0, &[50]);
        assert_eq!(points(&table(&most, Vec::new()), TWO, false).len(), 4);
    }
}
