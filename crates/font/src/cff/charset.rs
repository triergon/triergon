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
use std::sync::{Mutex, PoisonError};
use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};

/// The names of a face's glyphs.
#[derive(Debug)]
pub(super) struct Charset {
    pub(super) strings: Index,
    /// Each glyph's SID, or in a CID-keyed face its CID.
    pub(super) identifiers: BudgetVec<u16>,
}

impl Charset {
    pub(super) fn new(budget: &Budget) -> Self {
        Self {
            strings: Index::default(),
            identifiers: BudgetVec::new(budget),
        }
    }

    /// Reads the SID of every glyph from a charset table (formats 0, 1 and
    /// 2) or a predefined one, which must cover the glyphs.
    pub(super) fn read(
        &mut self,
        glyph_count: u16,
        table: &[u8],
        offset: usize,
        work: &mut WorkBudget,
    ) -> Result<()> {
        let sids = &mut self.identifiers;
        let count = usize::from(glyph_count);
        charge(work, count)?;
        sids.try_reserve_exact(count)?;
        let predefined: Option<&[u16]> = match offset {
            0 => Some(&ISOADOBE_CHARSET),
            1 => Some(&EXPERT_CHARSET),
            2 => Some(&EXPERTSUBSET_CHARSET),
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

    /// String `sid`: a standard one below 391, else an object of the string
    /// INDEX, up to a NUL.
    pub(super) fn string<'a>(&self, table: &'a [u8], sid: u16) -> Option<&'a [u8]> {
        match sid {
            0xffff => None,
            0..=390 => standard_string(sid).map(str::as_bytes),
            _ => {
                let name = self.strings.get(table, u32::from(sid - 391)).ok()?;
                Some(&name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())])
            }
        }
    }
}

/// Charset indexing deferred until a glyph or custom encoding needs it.
#[derive(Debug)]
pub(super) struct SidIndex {
    len: usize,
    entries: Mutex<BudgetVec<Option<NonZeroU16>>>,
}

impl SidIndex {
    pub(super) fn new(budget: &Budget) -> Self {
        Self {
            len: 0,
            entries: Mutex::new(BudgetVec::new(budget)),
        }
    }

    pub(super) fn prepare(&mut self, sids: &[u16], work: &mut WorkBudget) -> Result<()> {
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

    pub(super) fn glyph(&self, sids: &[u16], sid: u16) -> Result<Option<u32>> {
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
        sids: &[u16],
        glyphs_by_sid: &SidIndex,
        table: &[u8],
        offset: usize,
    ) -> Result<Option<Self>> {
        match offset {
            0 => Self::predefined(EncodingKind::Standard, &STANDARD_CODES, sids),
            1 => Self::predefined(EncodingKind::Expert, &EXPERT_CODES, sids),
            _ => Self::custom(sids, glyphs_by_sid, Reader::at(table, offset)?),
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

    fn custom(sids: &[u16], glyphs_by_sid: &SidIndex, mut r: Reader<'_>) -> Result<Option<Self>> {
        let count = sids.len();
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
            for _ in 0..r.u8()? {
                let code = usize::from(r.u8()?);
                let sid = r.u16()?;
                if let Some(glyph) = glyphs_by_sid.glyph(sids, sid)? {
                    glyphs[code] = narrow(glyph as usize)?;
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
