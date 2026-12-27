//! The charset of a CFF face, which names its glyphs, and its encoding (TN 5176
//! sections 12 and 13).
//! Translated from FreeType 2.15.0 (see `docs/provenance.md`).

use super::Index;
use crate::postscript::{
    EXPERT_CHARSET, EXPERT_ENCODING, EXPERTSUBSET_CHARSET, ISOADOBE_CHARSET, STANDARD_ENCODING,
    standard_string,
};
use crate::read::Reader;
use crate::work::charge;
use std::num::NonZeroU16;
use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};

/// The names of a face's glyphs, which only opening the face reads.
#[derive(Debug)]
pub(crate) struct Charset<'a> {
    table: &'a [u8],
    strings: Index,
    /// Each glyph's SID, or in a CID-keyed face its CID.
    sids: BudgetVec<u16>,
}

/// The first glyph of each SID below the table's length, one added.
type GlyphsBySid = [Option<NonZeroU16>];

/// The SIDs of the Standard encoding, which accented glyphs name their parts
/// by, are below this.
const STANDARD_SIDS: usize = 150;

/// The first glyph of each SID of the Standard encoding.
#[derive(Debug)]
pub(super) struct StandardGlyphs([Option<NonZeroU16>; STANDARD_SIDS]);

impl StandardGlyphs {
    pub(super) const NONE: Self = Self([None; STANDARD_SIDS]);

    pub(super) fn glyph(&self, sid: u16) -> Option<u32> {
        glyph_of(&self.0, sid).map(u32::from)
    }
}

fn glyph_of(glyphs: &GlyphsBySid, sid: u16) -> Option<u16> {
    let glyph = glyphs.get(usize::from(sid)).copied().flatten()?;
    Some(glyph.get() - 1)
}

impl<'a> Charset<'a> {
    /// Reads the SID of every glyph from a charset table (formats 0, 1 and
    /// 2) or a predefined one, which must cover the glyphs. `strings` is the
    /// string INDEX.
    pub(super) fn read(
        glyph_count: u16,
        table: &'a [u8],
        offset: usize,
        strings: Index,
        budget: &Budget,
        work: &mut WorkBudget,
    ) -> Result<Self> {
        let mut charset = Self {
            table,
            strings,
            sids: BudgetVec::new(budget),
        };
        let sids = &mut charset.sids;
        let count = usize::from(glyph_count);
        charge(work, count)?;
        sids.try_reserve_exact(count)?;
        let predefined: Option<&[u16]> = match offset {
            0 => Some(&ISOADOBE_CHARSET),
            1 => Some(&EXPERT_CHARSET),
            2 => Some(&EXPERTSUBSET_CHARSET),
            _ => None,
        };
        if let Some(predefined) = predefined {
            let predefined = predefined.get(..count).ok_or(Error::Invalid(
                "CFF predefined charset shorter than the font",
            ))?;
            sids.try_extend_from_slice(predefined)?;
            return Ok(charset);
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
        Ok(charset)
    }

    /// The glyph names in index order, for a Unicode charmap; `None` for a
    /// SID beyond the strings. A CID-keyed font's CIDs are read as SIDs too.
    pub(crate) fn names(&self) -> impl Iterator<Item = Option<&'a [u8]>> {
        self.sids.iter().map(|&sid| self.string(sid))
    }

    /// String `sid`: a standard one below 391, else an object of the string
    /// INDEX, up to a NUL.
    fn string(&self, sid: u16) -> Option<&'a [u8]> {
        match sid {
            0xffff => None,
            0..=390 => standard_string(sid).map(str::as_bytes),
            _ => {
                let name = self.strings.get(self.table, u32::from(sid - 391)).ok()?;
                Some(&name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())])
            }
        }
    }

    /// Charges `work` for looking glyphs up by SID, over every SID up to the
    /// highest, and finds those of the Standard encoding.
    pub(super) fn standard_glyphs(&self, work: &mut WorkBudget) -> Result<StandardGlyphs> {
        charge(work, self.sids.len() + self.highest_sid())?;
        let mut glyphs = StandardGlyphs::NONE;
        self.index(&mut glyphs.0);
        Ok(glyphs)
    }

    fn highest_sid(&self) -> usize {
        self.sids.iter().copied().max().map_or(0, usize::from)
    }

    /// Enters the first glyph of each SID `glyphs` has room for.
    fn index(&self, glyphs: &mut GlyphsBySid) {
        for (glyph, &sid) in self.sids.iter().enumerate().rev() {
            if let Some(entry) = glyphs.get_mut(usize::from(sid)) {
                *entry = NonZeroU16::new(glyph as u16 + 1);
            }
        }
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

const STANDARD_CODES: [[u8; 2]; 391] = codes_by_sid(&STANDARD_ENCODING);
const EXPERT_CODES: [[u8; 2]; 391] = codes_by_sid(&EXPERT_ENCODING);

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

impl Encoding {
    /// Reads the glyph of each code from an encoding table (formats 0 and 1,
    /// with supplements) or the Standard or Expert encoding through the
    /// charset; `None` when no code has a glyph, where FreeType lists no
    /// Adobe charmap.
    pub(super) fn read(
        charset: &Charset<'_>,
        offset: usize,
        budget: &Budget,
    ) -> Result<Option<Self>> {
        match offset {
            0 => Self::predefined(EncodingKind::Standard, &STANDARD_CODES, &charset.sids),
            1 => Self::predefined(EncodingKind::Expert, &EXPERT_CODES, &charset.sids),
            _ => Self::custom(charset, Reader::at(charset.table, offset)?, budget),
        }
    }

    fn predefined(id: EncodingKind, codes: &[[u8; 2]; 391], sids: &[u16]) -> Result<Option<Self>> {
        let mut glyphs = [0; 256];
        let mut coded = false;
        // Visit the lowest glyph for each SID last.
        for (glyph, &sid) in sids.iter().enumerate().skip(1).rev() {
            if let Some(&[first, second]) = codes.get(usize::from(sid))
                && first != 0
            {
                let glyph = narrow(glyph)?;
                glyphs[usize::from(first)] = glyph;
                if second != 0 {
                    glyphs[usize::from(second)] = glyph;
                }
                coded = true;
            }
        }
        Ok(coded.then_some(Self { id, glyphs }))
    }

    fn custom(charset: &Charset<'_>, mut r: Reader<'_>, budget: &Budget) -> Result<Option<Self>> {
        let count = charset.sids.len();
        let mut glyphs = [0; 256];
        let format = r.u8()?;
        let entries = usize::from(r.u8()?);
        let coded = match format & 0x7f {
            0 => {
                for glyph in 1..=entries {
                    let code = usize::from(r.u8()?);
                    if glyph < count {
                        glyphs[code] = narrow(glyph)?;
                    }
                }
                true
            }
            1 => {
                let mut glyph = 1;
                for _ in 0..entries {
                    let first = usize::from(r.u8()?);
                    let left = usize::from(r.u8()?) + 1;
                    for (code, glyph) in (first..256).zip(glyph..count.min(glyph + left)) {
                        glyphs[code] = narrow(glyph)?;
                    }
                    glyph += left;
                }
                entries > 0
            }
            _ => return Err(Error::Invalid("CFF encoding format")),
        };
        if format & 0x80 != 0 {
            let mut glyphs_by_sid = BudgetVec::new(budget);
            glyphs_by_sid.try_resize(charset.highest_sid() + 1, None)?;
            charset.index(&mut glyphs_by_sid);
            for _ in 0..r.u8()? {
                let code = usize::from(r.u8()?);
                if let Some(glyph) = glyph_of(&glyphs_by_sid, r.u16()?) {
                    glyphs[code] = glyph;
                }
            }
        }
        Ok(coded.then_some(Self {
            id: EncodingKind::Custom,
            glyphs,
        }))
    }
}

fn narrow(glyph: usize) -> Result<u16> {
    u16::try_from(glyph).map_err(|_| Error::Overflow)
}
