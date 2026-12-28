//! The structures of the CFF and CFF2 tables a glyph's charstring is found
//! through and runs with, read as Technical Note #5176 and the OpenType
//! specification's CFF2 chapter lay them out.

use super::{Fault, Step, Version};
use triergon_core::WorkBudget;
use triergon_core::checked::{u16_at, u32_at};
use triergon_font::CffIndex;
use triergon_font::type2::{Operand, dict_integer};

/// An INDEX whose objects must lie within its declared extent.
#[derive(Clone, Copy, Default)]
pub(super) struct Index<'a> {
    pub(super) index: CffIndex,
    table: &'a [u8],
}

impl<'a> Index<'a> {
    pub(super) fn read(table: &'a [u8], at: usize, cff2: bool) -> Option<(Self, usize)> {
        let (index, end) = CffIndex::read_at(table, at, cff2).ok()?;
        Some((
            Self {
                index,
                table: &table[..end],
            },
            end,
        ))
    }

    pub(super) fn get(&self, i: u32) -> Option<&'a [u8]> {
        self.index.get(self.table, i).ok()
    }
}

/// The last two integer operands of the first `op` entry of a DICT (TN 5176
/// §4), the last one second; a real operand reads as zero. CFF2's `blend`
/// (23) leaves its operands to the next operator.
pub(super) fn dict_find(dict: &[u8], op: u16) -> Option<[i64; 2]> {
    let mut operands = [0_i64; 2];
    let mut at = 0;
    while let Some(&b0) = dict.get(at) {
        at += 1;
        let value = match b0 {
            23 => continue,
            0..=27 => {
                let key = if b0 == 12 {
                    let b1 = *dict.get(at)?;
                    at += 1;
                    0x0C00 | u16::from(b1)
                } else {
                    u16::from(b0)
                };
                if key == op {
                    return Some(operands);
                }
                operands = [0; 2];
                continue;
            }
            30 => {
                // A real's nibbles end with the byte holding 0xF.
                loop {
                    let b = *dict.get(at)?;
                    at += 1;
                    if b >> 4 == 0x0F || b & 0x0F == 0x0F {
                        break 0;
                    }
                }
            }
            _ => match dict_integer(b0, dict, &mut at) {
                Operand::Number(value) => i64::from(value),
                _ => return None,
            },
        };
        operands = [operands[1], value];
    }
    None
}

/// A table offset from a DICT operand.
pub(super) fn offset(value: i64) -> Option<usize> {
    usize::try_from(value).ok()
}

/// The parts of a table that one glyph's charstring runs with.
pub(super) struct Program<'a> {
    pub(super) version: Version<'a>,
    pub(super) charstrings: Index<'a>,
    pub(super) global: Index<'a>,
    /// The local subroutines of the glyph's Private DICT, if it has any.
    pub(super) local: Option<Index<'a>>,
    /// The Private DICT's `vsindex`; 0 in CFF.
    pub(super) vsindex: i64,
}

impl<'a> Program<'a> {
    /// The local subroutines and `vsindex` of the Private DICT a `Private`
    /// entry (size, offset) names.
    pub(super) fn private(
        table: &'a [u8],
        [size, at]: [i64; 2],
        cff2: bool,
        work: &mut WorkBudget,
    ) -> Step<(Option<Index<'a>>, i64)> {
        let at = offset(at).ok_or(Fault::Glyph)?;
        let end = offset(size)
            .and_then(|size| at.checked_add(size))
            .ok_or(Fault::Glyph)?;
        let dict = table.get(at..end).ok_or(Fault::Glyph)?;
        charge_dict(work, dict)?;
        let local = match dict_find(dict, 19) {
            Some(v) => {
                let subrs = offset(v[1])
                    .and_then(|offset| at.checked_add(offset))
                    .ok_or(Fault::Glyph)?;
                Some(Index::read(table, subrs, cff2).ok_or(Fault::Glyph)?.0)
            }
            None => None,
        };
        let vsindex = if cff2 {
            charge_dict(work, dict)?;
            dict_find(dict, 22).map_or(0, |v| v[1])
        } else {
            0
        };
        Ok((local, vsindex))
    }

    /// The regions of ItemVariationData `ivd`: none for one the store lacks,
    /// or without a store. probe: cff2-blend, cff2-blend-no-store
    pub(super) fn regions(&self, ivd: i64) -> usize {
        let count = |store: &[u8]| -> Option<usize> {
            let data = usize::from(u16_at(store, 6)?);
            let ivd = usize::try_from(ivd).ok().filter(|&i| i < data)?;
            let at = u32_at(store, 8 + 4 * ivd)? as usize;
            Some(usize::from(u16_at(store, at.checked_add(4)?)?))
        };
        match self.version {
            Version::Cff2 { store } => store.and_then(count).unwrap_or(0),
            Version::Cff { .. } => 0,
        }
    }
}

/// A DICT lookup reserves enough work to read its entire input.
pub(super) fn charge_dict(work: &mut WorkBudget, dict: &[u8]) -> Step<()> {
    work.charge(dict.len() as u64, "charstring work")
        .map_err(Fault::Limit)
}

/// The Font DICT FDSelect at `at` gives `glyph` (formats 0 and 3; 4 in
/// CFF2).
pub(super) fn fd_select(
    table: &[u8],
    at: usize,
    glyph: u16,
    cff2: bool,
    work: &mut WorkBudget,
) -> Step<u32> {
    let data = table.get(at..).ok_or(Fault::Glyph)?;
    let glyph = u32::from(glyph);
    let (field, record) = match data.first() {
        Some(0) => {
            return data
                .get(1 + glyph as usize)
                .copied()
                .map(u32::from)
                .ok_or(Fault::Glyph);
        }
        Some(3) => (2, 3),
        Some(4) if cff2 => (4, 6),
        _ => return Err(Fault::Glyph),
    };
    let number = |at| {
        if field == 4 {
            u32_at(data, at)
        } else {
            u16_at(data, at).map(u32::from)
        }
    };
    let count = number(1).ok_or(Fault::Glyph)? as usize;
    let start = 1 + field;
    for (i, range) in data[start..].chunks_exact(record).take(count).enumerate() {
        charge(work)?;
        let at = start + i * record;
        let first = number(at).ok_or(Fault::Glyph)?;
        let next = number(at + record).ok_or(Fault::Glyph)?;
        if (first..next).contains(&glyph) {
            return Ok(if field == 4 {
                u32::from(u16::from_be_bytes([range[4], range[5]]))
            } else {
                u32::from(range[2])
            });
        }
    }
    Err(Fault::Glyph)
}

/// A name-keyed CFF table's charset (TN 5176 §13), which maps glyphs to
/// string IDs.
#[derive(Clone, Copy)]
pub(super) struct Charset<'a> {
    pub(super) table: &'a [u8],
    /// The charset's offset, or 0 for the predefined ISOAdobe charset (1 and
    /// 2, the Expert charsets, are not read).
    pub(super) at: i64,
    pub(super) glyphs: u32,
}

impl Charset<'_> {
    /// The glyph after .notdef whose string ID is `sid`.
    pub(super) fn glyph(&self, sid: u16, work: &mut WorkBudget) -> Step<Option<u32>> {
        let Ok(at) = usize::try_from(self.at) else {
            return Ok(None);
        };
        if at == 0 {
            return Ok(
                (sid != 0 && u32::from(sid) < self.glyphs.min(229)).then_some(u32::from(sid))
            );
        }
        if at <= 2 {
            return Ok(None);
        }
        let table = self.table;
        let Some(&format) = table.get(at) else {
            return Ok(None);
        };
        let mut glyph = 1_u32;
        let mut entry = at + 1;
        while glyph < self.glyphs {
            charge(work)?;
            let (first, left, size) = match format {
                0 => (u16_at(table, entry), Some(0), 2),
                1 => (
                    u16_at(table, entry),
                    table.get(entry + 2).map(|&n| u32::from(n)),
                    3,
                ),
                2 => (
                    u16_at(table, entry),
                    u16_at(table, entry + 2).map(u32::from),
                    4,
                ),
                _ => return Ok(None),
            };
            let (Some(first), Some(left)) = (first, left) else {
                return Ok(None);
            };
            if sid >= first && u32::from(sid - first) <= left {
                let found = glyph + u32::from(sid - first);
                return Ok((found < self.glyphs).then_some(found));
            }
            glyph += left + 1;
            entry += size;
        }
        Ok(None)
    }
}

pub(super) fn charge(work: &mut WorkBudget) -> Step<()> {
    work.charge(1, "charstring work").map_err(Fault::Limit)
}
