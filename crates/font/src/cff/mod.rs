//! CFF and CFF2 outlines in OpenType (Adobe Technical Note 5176; OpenType `CFF2`).
//! Translated from FreeType 2.15.0 (see `docs/provenance.md`).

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

use std::num::NonZeroU16;
use std::sync::{Mutex, PoisonError};

use crate::fixed::wrap32::mul_div;
use crate::fixed::{Scale, div_fix, mul_fix};
use crate::glyf::narrow;
use crate::outline::{Outline, Point};
use crate::read::{Reader, slice, u16_at, u32_at};
use crate::sfnt::Table;
use crate::work::charge;
use crate::{GlyphId, Limits};
use dict::{
    CFF_PRIVATE_STACK, CFF_TOP_STACK, CFF2_PRIVATE_STACK, CFF2_TOP_STACK, Entry, Kind, Weights, op,
};
use hint::{Blues, HintDict, HintScale};
pub use index::Index;
use matrix::FontMatrix;
use number::Operand;
use path::Scaling;
use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};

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

/// A face's encoding (TN 5176 section 12): the glyph of each code, for the
/// Adobe charmap a name-keyed CFF face gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Encoding {
    pub(crate) id: EncodingKind,
    /// The glyph of each code, zero for none.
    pub(crate) glyphs: [u16; 256],
}

#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EncodingKind {
    Standard = 0,
    Expert = 1,
    Custom = 2,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug)]
enum FdSelectFormat {
    PerGlyph = 0,
    Ranges = 3,
    WideRanges = 4,
}

#[derive(Clone, Copy, Debug)]
struct FdSelect {
    offset: usize,
    format: FdSelectFormat,
}

/// Charset indexing deferred until a glyph or custom encoding needs it.
#[derive(Debug)]
struct SidIndex {
    len: usize,
    entries: Mutex<BudgetVec<Option<NonZeroU16>>>,
}

impl SidIndex {
    fn new(budget: &Budget) -> Self {
        Self {
            len: 0,
            entries: Mutex::new(BudgetVec::new(budget)),
        }
    }

    fn prepare(&mut self, sids: &[u16], work: &mut WorkBudget) -> Result<()> {
        let most = sids.iter().copied().max().map_or(0, usize::from);
        charge(work, sids.len() + most)?;
        let entries = self
            .entries
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        entries.try_reserve_exact(most + 1)?;
        self.len = most + 1;
        Ok(())
    }

    fn glyph(&self, sids: &[u16], sid: u16) -> Result<Option<u32>> {
        if usize::from(sid) >= self.len {
            return Ok(None);
        }
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.is_empty() {
            entries.try_resize(self.len, None)?;
            for (glyph, &sid) in sids.iter().enumerate().rev() {
                entries[usize::from(sid)] = NonZeroU16::new(glyph as u16 + 1);
            }
        }
        Ok(entries[usize::from(sid)].map(|glyph| u32::from(glyph.get() - 1)))
    }
}

/// The codes carrying each SID in a predefined encoding. The Expert
/// encoding assigns two codes to one SID. Zero denotes an unused code.
const fn codes_by_sid(encoding: &[u16; 256]) -> [[u8; 2]; 391] {
    assert!(encoding[0] == 0);
    let mut codes = [[0; 2]; 391];
    let mut code = 1;
    while code < encoding.len() {
        let sid = encoding[code] as usize;
        if sid != 0 {
            if codes[sid][0] == 0 {
                codes[sid][0] = code as u8;
            } else {
                assert!(codes[sid][1] == 0);
                codes[sid][1] = code as u8;
            }
        }
        code += 1;
    }
    codes
}

const STANDARD_CODES: [[u8; 2]; 391] = codes_by_sid(&crate::postscript::STANDARD_ENCODING);
const EXPERT_CODES: [[u8; 2]; 391] = codes_by_sid(&crate::postscript::EXPERT_ENCODING);

#[derive(Debug)]
struct Charset {
    strings: Index,
    identifiers: BudgetVec<u16>,
}

#[derive(Debug)]
struct VariationStore {
    scalars: BudgetVec<RegionScalar>,
    data: BudgetVec<(u32, u32)>,
    axes: u16,
    face_axes: u16,
}

impl VariationStore {
    fn new(budget: &Budget, face_axes: u16) -> Self {
        Self {
            scalars: BudgetVec::new(budget),
            data: BudgetVec::new(budget),
            axes: 0,
            face_axes,
        }
    }
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant, reason = "the encoding table stays inline")]
enum Keying {
    Name {
        charset: Charset,
        glyphs_by_sid: SidIndex,
        encoding: Option<Encoding>,
    },
    Cid {
        charset: Charset,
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

impl Cff {
    /// The `CFF ` or `CFF2` table at `table`. `fvar_axes` is the axis count of
    /// the face's `fvar`, zero without one, which decides the region scalars.
    pub(crate) fn parse(
        data: &[u8],
        table: Table,
        version: Version,
        units_per_em: u16,
        fvar_axes: u16,
        budget: &Budget,
        work: &mut WorkBudget,
    ) -> Result<Self> {
        let bytes = slice(data, table.offset, table.len)?;
        let mut r = Reader::new(bytes);
        let major = r.u8()?;
        r.u8()?; // minor
        let header = usize::from(r.u8()?);
        let mut cff = Self {
            table,
            charstrings: Index::default(),
            global: Index::default(),
            font_dicts: BudgetVec::new(budget),
            keying: match version {
                Version::Cff1 => Keying::Name {
                    charset: Charset {
                        strings: Index::default(),
                        identifiers: BudgetVec::new(budget),
                    },
                    glyphs_by_sid: SidIndex::new(budget),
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
        let top = match (version, major) {
            (Version::Cff1, 1) => {
                r = r.moved_to(header)?;
                let names = Index::parse(&mut r, version)?;
                let tops = Index::parse(&mut r, version)?;
                if names.is_empty() || tops.is_empty() {
                    return Err(Error::Invalid("CFF without a font"));
                }
                if let Keying::Name { charset, .. } = &mut cff.keying {
                    charset.strings = Index::parse(&mut r, version)?;
                }
                cff.global = Index::parse(&mut r, version)?;
                tops.get(bytes, 0)?
            }
            (Version::Cff2, 2) => {
                let size = usize::from(r.u16()?);
                r = r.moved_to(header)?;
                let top = r.take(size)?;
                cff.global = Index::parse(&mut r, version)?;
                top
            }
            _ => return Err(Error::Invalid("CFF major version")),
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
            Self::variation_store(store, bytes, vstore, work)?;
        }
        let top_matrix = top
            .matrix
            .unwrap_or(FontMatrix::identity(i64::from(units_per_em)))
            .normalized();
        cff.units_per_em = top_matrix.units_per_em();
        if let Keying::Name {
            charset,
            glyphs_by_sid,
            encoding,
        } = &mut cff.keying
        {
            Self::read_charset(
                &mut charset.identifiers,
                cff.glyph_count,
                bytes,
                top.charset,
                work,
            )?;
            if !top.ros {
                glyphs_by_sid.prepare(&charset.identifiers, work)?;
                *encoding =
                    Self::read_encoding(&charset.identifiers, glyphs_by_sid, bytes, top.encoding)?;
            }
        }
        if top.ros || version == Version::Cff2 {
            let select = cff.read_font_dicts(bytes, &top, top_matrix, work)?;
            cff.keying = match cff.keying {
                Keying::Name { charset, .. } | Keying::Cid { charset, .. } => {
                    Keying::Cid { charset, select }
                }
                Keying::Cff2 { store, .. } => Keying::Cff2 { select, store },
            };
        } else {
            let private = cff.private_dict(bytes, top.private, work)?;
            cff.font_dicts
                .try_push(FontDict {
                    private,
                    matrix: top_matrix,
                })
                .map_err(|e| e.error)?;
        }
        Ok(cff)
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
            Some(offset) => self.check_fd_select(bytes, offset).map(Some),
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
        let zero = |i| self.region_scalars(i).map(|s| Weights::Zero(s.len()));
        let (opened, parsed) = self.read_private(bytes, &zero, work);
        parsed?;
        private.vsindex = opened.vsindex;
        private.hints = opened.hints;
        if matches!(&self.keying, Keying::Cff2 { store, .. } if store.face_axes != 0 && !store.data.is_empty())
        {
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

    /// Checks the FDSelect header; entries are read per glyph.
    fn check_fd_select(&self, table: &[u8], offset: usize) -> Result<FdSelect> {
        let format = *table
            .get(offset)
            .ok_or(Error::Invalid("CFF FDSelect outside the table"))?;
        let (format, needed) = match format {
            0 => (
                FdSelectFormat::PerGlyph,
                Some(1 + usize::from(self.glyph_count)),
            ),
            3 => (
                FdSelectFormat::Ranges,
                u16_at(table, offset + 1).map(|n| 5 + 3 * usize::from(n)),
            ),
            4 if self.version() == Version::Cff2 => (
                FdSelectFormat::WideRanges,
                u32_at(table, offset + 1)
                    .and_then(|n| usize::try_from(n).ok()?.checked_mul(6)?.checked_add(9)),
            ),
            _ => return Err(Error::Invalid("CFF FDSelect format")),
        };
        if needed.is_none_or(|n| offset.checked_add(n).is_none_or(|end| end > table.len())) {
            return Err(Error::Invalid("CFF FDSelect outside the table"));
        }
        Ok(FdSelect { offset, format })
    }

    /// The Font DICT of `glyph`.
    fn font_dict(&self, table: &[u8], glyph: u32) -> Result<&FontDict> {
        let select = match self.keying {
            Keying::Name { .. } => None,
            Keying::Cid { select, .. } | Keying::Cff2 { select, .. } => select,
        };
        let fd = match select {
            None => 0,
            Some(select) => fd_index(table, select, glyph)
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

    fn variation_store(
        store: &mut VariationStore,
        table: &[u8],
        offset: usize,
        work: &mut WorkBudget,
    ) -> Result<()> {
        // A 16-bit length precedes the ItemVariationStore.
        let start = offset.checked_add(2).ok_or(Error::Overflow)?;
        let mut r = Reader::at(table, start)?;
        if r.u16()? != 1 {
            return Err(Error::Invalid("ItemVariationStore format"));
        }
        let regions = usize::try_from(r.u32()?).map_err(|_| Error::Overflow)?;
        let count = r.u16()?;
        charge(work, usize::from(count))?;
        let mut list = Reader::at(table, start.checked_add(regions).ok_or(Error::Overflow)?)?;
        store.axes = list.u16()?;
        let axes = usize::from(store.axes);
        let region_count = list.u16()?;
        let records = list.offset();
        store.data.try_reserve_exact(usize::from(count))?;
        for _ in 0..count {
            let data_offset = usize::try_from(r.u32()?).map_err(|_| Error::Overflow)?;
            let mut item = Reader::at(
                table,
                start.checked_add(data_offset).ok_or(Error::Overflow)?,
            )?;
            item.skip(4)?; // itemCount, wordDeltaCount
            let indices = item.u16()?;
            // Every region index costs work, also when there are no axes.
            charge(work, usize::from(indices) * axes.max(1))?;
            let first = u32::try_from(store.scalars.len()).map_err(|_| Error::Overflow)?;
            store.scalars.try_reserve_exact(usize::from(indices))?;
            for _ in 0..indices {
                let region = item.u16()?;
                if region >= region_count {
                    return Err(Error::Invalid("variation region index"));
                }
                let at = usize::from(region)
                    .checked_mul(axes * 6)
                    .and_then(|n| n.checked_add(records))
                    .ok_or(Error::Overflow)?;
                let axis = &mut Reader::at(table, at)?;
                let scalar = region_scalar(store.face_axes, store.axes, axis)?;
                store.scalars.try_push(scalar).map_err(|e| e.error)?;
            }
            store
                .data
                .try_push((first, u32::from(indices)))
                .map_err(|e| e.error)?;
        }
        Ok(())
    }

    /// The region scalars a `blend` applies under `vsindex`. The variation
    /// store must have as many axes as `fvar`, as FreeType requires to build
    /// its blend vector.
    fn blend_scalars(&self, vsindex: usize) -> Result<&[RegionScalar]> {
        let store = self.variations()?;
        if store.face_axes != 0 && store.face_axes != store.axes {
            return Err(Error::Invalid(
                "CFF2 variation store and fvar axis counts differ",
            ));
        }
        Self::lookup_scalars(store, vsindex)
    }

    fn region_scalars(&self, vsindex: usize) -> Result<&[RegionScalar]> {
        Self::lookup_scalars(self.variations()?, vsindex)
    }

    fn variations(&self) -> Result<&VariationStore> {
        match &self.keying {
            Keying::Cff2 { store, .. } => Ok(store),
            _ => Err(Error::Invalid("CFF2 vsindex outside the variation store")),
        }
    }

    fn lookup_scalars(store: &VariationStore, vsindex: usize) -> Result<&[RegionScalar]> {
        let &(first, len) = store
            .data
            .as_slice()
            .get(vsindex)
            .ok_or(Error::Invalid("CFF2 vsindex outside the variation store"))?;
        let (first, len) = (first as usize, len as usize);
        Ok(&store.scalars.as_slice()[first..first + len])
    }

    /// The first glyph whose charset SID is `sid`.
    pub(super) fn glyph_for_sid(&self, sid: u16) -> Result<Option<u32>> {
        let Keying::Name {
            charset,
            glyphs_by_sid,
            ..
        } = &self.keying
        else {
            return Ok(None);
        };
        glyphs_by_sid.glyph(&charset.identifiers, sid)
    }

    fn charset(&self) -> Option<&Charset> {
        match &self.keying {
            Keying::Name { charset, .. } | Keying::Cid { charset, .. } => Some(charset),
            Keying::Cff2 { .. } => None,
        }
    }

    /// The glyph names in index order, for a Unicode charmap: each glyph's
    /// charset SID as a standard string below 391, else as an object of the
    /// string INDEX, up to a NUL; `None` beyond the strings. A CID-keyed
    /// font's CIDs are read as SIDs too. Empty for CFF2.
    pub(crate) fn glyph_names<'a>(
        &'a self,
        data: &'a [u8],
    ) -> impl Iterator<Item = Option<&'a [u8]>> + 'a {
        let table = self.table.bytes(data);
        self.charset().into_iter().flat_map(move |charset| {
            charset.identifiers.iter().map(move |&sid| match sid {
                0xffff => None,
                0..=390 => crate::postscript::standard_string(sid).map(str::as_bytes),
                _ => {
                    let name = charset.strings.get(table, u32::from(sid - 391)).ok()?;
                    Some(&name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())])
                }
            })
        })
    }

    /// Whether the face has glyph names to build a Unicode charmap from: a
    /// charset, which CFF2 has not.
    pub(crate) fn has_charset(&self) -> bool {
        self.charset()
            .is_some_and(|charset| !charset.identifiers.is_empty())
    }

    /// The face's encoding, where it maps a code.
    pub(crate) const fn encoding(&self) -> Option<&Encoding> {
        match &self.keying {
            Keying::Name { encoding, .. } => encoding.as_ref(),
            _ => None,
        }
    }

    /// Reads the SID of every glyph from a charset table (formats 0, 1 and
    /// 2) or a predefined one, which must cover the glyphs.
    fn read_charset(
        sids: &mut BudgetVec<u16>,
        glyph_count: u16,
        table: &[u8],
        offset: usize,
        work: &mut WorkBudget,
    ) -> Result<()> {
        let count = usize::from(glyph_count);
        charge(work, count)?;
        sids.try_reserve_exact(count)?;
        let predefined: Option<&[u16]> = match offset {
            0 => Some(&crate::postscript::ISOADOBE_CHARSET),
            1 => Some(&crate::postscript::EXPERT_CHARSET),
            2 => Some(&crate::postscript::EXPERTSUBSET_CHARSET),
            _ => None,
        };
        if let Some(charset) = predefined {
            let predefined = charset.get(..count).ok_or(Error::Invalid(
                "CFF predefined charset shorter than the font",
            ))?;
            return sids.try_extend_from_slice(predefined);
        }
        let mut r = Reader::at(table, offset)?;
        let format = r.u8()?;
        sids.try_push(0).map_err(|e| e.error)?;
        match format {
            0 => {
                for _ in 1..count {
                    sids.try_push(r.u16()?).map_err(|e| e.error)?;
                }
            }
            1 | 2 => {
                while sids.len() < count {
                    let first = r.u16()?;
                    let left = if format == 2 {
                        r.u16()?
                    } else {
                        u16::from(r.u8()?)
                    };
                    // FreeType keeps a range from running past SID 65535.
                    let left = left.min(u16::MAX - first);
                    for sid in first..=first + left {
                        if sids.len() == count {
                            break;
                        }
                        sids.try_push(sid).map_err(|e| e.error)?;
                    }
                }
            }
            _ => return Err(Error::Invalid("CFF charset format")),
        }
        Ok(())
    }

    /// Reads the glyph of each code from an encoding table (formats 0 and 1,
    /// with supplements) or the Standard or Expert encoding through the
    /// charset; `None` when no code has a glyph, where FreeType lists no
    /// Adobe charmap.
    fn read_encoding(
        sids: &[u16],
        glyphs_by_sid: &SidIndex,
        table: &[u8],
        offset: usize,
    ) -> Result<Option<Encoding>> {
        let count = sids.len();
        let mut glyphs = [0_u16; 256];
        let narrow = |glyph: usize| u16::try_from(glyph).map_err(|_| Error::Overflow);
        let (id, coded) = match offset {
            0 | 1 => {
                let (encoding, codes) = if offset == 0 {
                    (EncodingKind::Standard, &STANDARD_CODES)
                } else {
                    (EncodingKind::Expert, &EXPERT_CODES)
                };
                // Visit the lowest glyph for each SID last.
                let mut coded = 0;
                for (glyph, &sid) in sids.iter().enumerate().skip(1).rev() {
                    if let Some(&[first, second]) = codes.get(usize::from(sid))
                        && first != 0
                    {
                        let glyph = narrow(glyph)?;
                        glyphs[usize::from(first)] = glyph;
                        if second != 0 {
                            glyphs[usize::from(second)] = glyph;
                        }
                        coded = 1;
                    }
                }
                (encoding, coded)
            }
            _ => {
                let mut r = Reader::at(table, offset)?;
                let format = r.u8()?;
                let ranges = usize::from(r.u8()?);
                let coded = match format & 0x7f {
                    0 => {
                        for glyph in 1..=ranges {
                            let code = usize::from(r.u8()?);
                            if glyph < count {
                                glyphs[code] = narrow(glyph)?;
                            }
                        }
                        ranges + 1
                    }
                    1 => {
                        let (mut glyph, mut widest) = (1, 0);
                        for _ in 0..ranges {
                            let first = usize::from(r.u8()?);
                            let left = usize::from(r.u8()?) + 1;
                            widest = widest.max(left);
                            for (code, glyph) in (first..).zip(glyph..glyph + left) {
                                if glyph < count && code < 256 {
                                    glyphs[code] = narrow(glyph)?;
                                }
                            }
                            glyph += left;
                        }
                        widest.min(256)
                    }
                    _ => return Err(Error::Invalid("CFF encoding format")),
                };
                if format & 0x80 != 0 {
                    for _ in 0..r.u8()? {
                        let code = usize::from(r.u8()?);
                        let sid = r.u16()?;
                        if let Some(glyph) = glyphs_by_sid.glyph(sids, sid)? {
                            glyphs[code] = narrow(glyph as usize)?;
                        }
                    }
                }
                (EncodingKind::Custom, coded)
            }
        };
        Ok((coded > 0).then_some(Encoding { id, glyphs }))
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

/// A CFF2 variation region's weight in signed 16.16.
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RegionScalar(i32);

impl RegionScalar {
    const ZERO: Self = Self(0);

    fn apply(self, delta: i64) -> i64 {
        mul_fix(delta, i64::from(self.0))
    }
}

/// The scalar of the region whose `axes` axes `axis` reads, at the default
/// instance: zero without `fvar`; else, at a coordinate of zero on every
/// axis, one, scaled down by each axis that peaks away from zero with a
/// range around it, and zero when such an axis's range excludes zero.
fn region_scalar(fvar_axes: u16, axes: u16, axis: &mut Reader<'_>) -> Result<RegionScalar> {
    if fvar_axes == 0 {
        return Ok(RegionScalar::ZERO);
    }
    let mut scalar: i64 = 0x10000;
    for _ in 0..axes {
        // F2Dot14 coordinates, used as they are: only their ratios matter.
        let [start, peak, end] = [axis.i16()?, axis.i16()?, axis.i16()?].map(i64::from);
        if peak == 0 {
            continue;
        }
        if start >= 0 || end <= 0 {
            return Ok(RegionScalar::ZERO);
        }
        scalar = if peak > 0 {
            mul_div(scalar, -start, peak - start)
        } else {
            mul_div(scalar, end, end - peak)
        };
    }
    Ok(RegionScalar(scalar as i32))
}

/// The FD of `glyph` in an FDSelect whose header [`Cff::check_fd_select`] checked.
fn fd_index(table: &[u8], select: FdSelect, glyph: u32) -> Option<usize> {
    let at = select.offset + 1;
    match select.format {
        FdSelectFormat::PerGlyph => table
            .get(at + usize::try_from(glyph).ok()?)
            .map(|&fd| usize::from(fd)),
        FdSelectFormat::Ranges => fd_ranges::<false>(table, at, glyph),
        FdSelectFormat::WideRanges => fd_ranges::<true>(table, at, glyph),
    }
}

fn fd_ranges<const WIDE: bool>(table: &[u8], at: usize, glyph: u32) -> Option<usize> {
    let read = |at| {
        if WIDE {
            u32_at(table, at)
        } else {
            u16_at(table, at).map(u32::from)
        }
    };
    let field = if WIDE { 4 } else { 2 };
    let width = if WIDE { 6 } else { 3 };
    let mut low = 0;
    let mut high = usize::try_from(read(at)?).ok()?;
    while low < high {
        let mid = low + (high - low) / 2;
        let range = at + field + width * mid;
        let first = read(range)?;
        let next = read(range + width)?;
        if glyph < first {
            high = mid;
        } else if glyph >= next {
            low = mid + 1;
        } else {
            return if WIDE {
                u16_at(table, range + field).map(usize::from)
            } else {
                table.get(range + field).copied().map(usize::from)
            };
        }
    }
    None
}

#[cfg(test)]
#[path = "../../tests/support/cff.rs"]
mod authoring;

#[cfg(test)]
mod tests {
    use super::authoring::{CffProgram, charstring, number};
    use super::{
        Cff, FdSelect, FdSelectFormat, HintDict, Keying, RegionScalar, VariationStore, Version,
        dict, fd_index, region_scalar,
    };
    use crate::fixed::Scale;
    use crate::outline::Outline;
    use crate::read::Reader;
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
        Cff::parse(table, whole, Version::Cff1, 1000, 0, &budget, &mut work)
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
    fn region_scalars_follow_freetypes_blend_vector_at_the_origin() {
        let scalar = |fvar: u16, axes: &[[i16; 3]]| {
            let bytes: Vec<u8> = axes
                .iter()
                .flatten()
                .flat_map(|v| v.to_be_bytes())
                .collect();
            region_scalar(fvar, axes.len() as u16, &mut Reader::new(&bytes))
                .unwrap()
                .0
        };
        let half = 1 << 13;
        // Without fvar, FreeType has no design vector: every region weighs 0.
        assert_eq!(scalar(0, &[[0, 0, 0]]), 0);
        // An axis peaking at zero, or not peaking, keeps the region whole.
        assert_eq!(scalar(1, &[[-half, 0, half]]), 0x10000);
        // A range that excludes zero excludes the region, ordered or not.
        assert_eq!(scalar(1, &[[0, half, 2 * half]]), 0);
        assert_eq!(scalar(1, &[[half, -half, 2 * half]]), 0);
        // A range around zero with a peak away from it scales the region:
        // from -0.5 to the peak at 0.5, zero is halfway; past a negative
        // peak at -0.5 towards 1, two thirds of the way back.
        assert_eq!(scalar(1, &[[-half, half, 2 * half]]), 0x8000);
        assert_eq!(scalar(1, &[[-2 * half, -half, 2 * half]]), 43691);
        // Axes multiply; a disordered range around zero still scales.
        assert_eq!(
            scalar(2, &[[-half, half, 2 * half], [-half, 2 * half, half]]),
            10923
        );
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
        let mut store = VariationStore::new(&budget, 0);
        store
            .scalars
            .try_push(RegionScalar(0x10000))
            .map_err(|e| e.error)?;
        store.data.try_push((0, 1)).map_err(|e| e.error)?;
        cff.keying = Keying::Cff2 {
            select: None,
            store,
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

    #[test]
    fn fd_select_ranges() {
        // Format 3: glyphs 0-1 use FD 2, glyphs 2-4 FD 0; sentinel 5.
        let table = [3, 0, 2, 0, 0, 2, 0, 2, 0, 0, 5];
        let select = FdSelect {
            offset: 0,
            format: FdSelectFormat::Ranges,
        };
        assert_eq!(
            (0..6)
                .map(|g| fd_index(&table, select, g))
                .collect::<Vec<_>>(),
            [Some(2), Some(2), Some(0), Some(0), Some(0), None]
        );
        let per_glyph = [0, 1, 0];
        assert_eq!(
            fd_index(
                &per_glyph,
                FdSelect {
                    offset: 0,
                    format: FdSelectFormat::PerGlyph
                },
                0
            ),
            Some(1)
        );
        assert_eq!(
            fd_index(
                &per_glyph,
                FdSelect {
                    offset: 0,
                    format: FdSelectFormat::PerGlyph
                },
                2
            ),
            None
        );
    }
}
