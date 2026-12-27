//! Character to glyph mapping: OpenType `cmap` formats 0, 2, 4, 6, 8, 10, 12 and
//! 13, the two charmaps a CFF face gets besides, one built from its glyph
//! names and one from its encoding, and the variation sequences of formats 14
//! and 15.
//!
//! Subtable headers are checked when the face is parsed; lookups read the font bytes
//! directly, bounded by the end of the `cmap` table. A declared subtable length is
//! not trusted, because fonts with more than 64 KiB of format 4 data overflow it.
//!
//! # What a lookup observes
//!
//! Every charmap of a face stays selectable and each code is looked up as it
//! is given, with FreeType 2.15.0's result for well-formed and malformed
//! tables alike. A reader that sanitises the table as a whole, picks one
//! subtable and remaps symbol or Macintosh codes (a shaper's) differs in each
//! of these:
//!
//! - **Table.** The version is not checked. Encoding records stop at the
//!   table's end, a record at offset 0 is skipped, and a table too short for
//!   its header has no charmaps.
//! - **Charmaps.** Every record of a format above, on any platform, in
//!   directory order, whose subtable passes validation; a subtable that fails
//!   drops only the records pointing at it. Validation asks that the declared
//!   length fits the table and holds the format's header and arrays (262
//!   bytes for format 0); that the groups of formats 8, 12 and 13 ascend
//!   without overlapping; that each format 4 segment starts at or before its
//!   end, in any order, with glyph arrays inside the table; and that format
//!   2's subheaders and glyph arrays lie inside the subtable.
//! - **Bounds.** A lookup reads to the end of the `cmap` table, whatever the
//!   subtable's length says; what lies beyond reads as glyph 0.
//! - **Glyphs.** Glyph 0 and glyphs at or above the face's glyph count are
//!   unmapped.
//! - **Format 4.** Codes above 0xFFFF are unmapped. Segments that validation
//!   found out of order are searched linearly, in table order, up to the
//!   first that holds the code or starts after it; others by binary search,
//!   which among overlapping segments takes the first in table order that
//!   holds the code and has glyphs. An `idRangeOffset` of 0xFFFF marks a
//!   segment without glyphs. A glyph array entry of 0 is unmapped; any other
//!   has `idDelta` added modulo 65536. A final 0xFFFF segment whose glyph
//!   array lies past the table maps to glyph 0.
//! - **Format 2.** A single byte maps through the first subheader, and only
//!   when its key is zero; a two-byte code through its high byte's
//!   subheader, which may not be the first. Codes above 0xFFFF are unmapped.
//! - **Formats 8, 12 and 13.** A binary search over the groups
//!   ([`bsearch`]); a format 8 or 12 glyph that overflows 32 bits is
//!   unmapped. Format 8's `is32` bitmap is not read.
//! - **Iteration.** [`Charmap::mappings`] documents its order, which for
//!   formats 2, 4 and 8 is the walk from each code to the next mapped one.
//! - **Variation sequences.** [`VariationSequences::variant`] documents the
//!   lookup; the subtable is the first that an encoding record lists for the
//!   Unicode platform's encoding 5 and that passes validation, and
//!   [`VariationSequences::format14`] reads one another reader selects.

use crate::GlyphId;
use crate::cff::Encoding;
use crate::name::Platform;
use crate::postscript::UnicodeMap;
use crate::read::{Reader, bsearch, slice, u16_at, u24_at, u32_at};
use crate::sfnt::Table;
use crate::work::charge;
use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};

/// The last Unicode scalar value; mapping iteration stops there.
const MAX_CODE: u32 = 0x10_ffff;

/// A subtable walk charges its remaining visits locally and settles once.
struct Visits(Option<u64>);

impl Visits {
    fn new(work: &WorkBudget) -> Self {
        Self(Some(work.remaining()))
    }

    fn settle(self, work: &mut WorkBudget) -> Result<()> {
        let remaining = self.0.ok_or(Error::Policy("font work"))?;
        work.take(work.remaining() - remaining);
        Ok(())
    }

    fn spend(&mut self, count: usize) -> Option<()> {
        self.0 = self.0?.checked_sub(count as u64);
        self.0.map(|_| ())
    }
}

/// A `cmap` subtable format that maps codes to glyphs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmapFormat {
    /// Format 0: one byte per code 0 to 255.
    ByteEncoding,
    /// Format 2: one- and two-byte codes through high-byte subheaders.
    HighByte,
    /// Format 4: segments of 16-bit codes with deltas or glyph arrays.
    SegmentDelta,
    /// Format 6: one run of 16-bit codes.
    Trimmed,
    /// Format 8: groups of mixed 16- and 32-bit codes.
    Mixed,
    /// Format 10: one run of 32-bit codes.
    TrimmedArray,
    /// Format 12: groups of consecutive codes mapping to consecutive glyphs.
    SegmentedCoverage,
    /// Format 13: groups of codes mapping to one glyph.
    ManyToOne,
}

impl CmapFormat {
    const fn from_number(number: u16) -> Option<Self> {
        Some(match number {
            0 => Self::ByteEncoding,
            2 => Self::HighByte,
            4 => Self::SegmentDelta,
            6 => Self::Trimmed,
            8 => Self::Mixed,
            10 => Self::TrimmedArray,
            12 => Self::SegmentedCoverage,
            13 => Self::ManyToOne,
            _ => return None,
        })
    }

    /// The format number the subtable stores.
    pub const fn number(self) -> u16 {
        match self {
            Self::ByteEncoding => 0,
            Self::HighByte => 2,
            Self::SegmentDelta => 4,
            Self::Trimmed => 6,
            Self::Mixed => 8,
            Self::TrimmedArray => 10,
            Self::SegmentedCoverage => 12,
            Self::ManyToOne => 13,
        }
    }

    /// Whether the subtable passes validation, given the bytes from its
    /// start to the end of the `cmap` table, with the order of format 4's
    /// segments; `steps` counts the records read.
    fn check(self, table: &[u8], steps: &mut Visits) -> Option<SegmentOrder> {
        let short = |at| u16_at(table, at).map(usize::from);
        let long = |at| u32_at(table, at).and_then(|n| usize::try_from(n).ok());
        let limit = table.len();
        let fits = |ok: bool| ok.then_some(());
        match self {
            Self::SegmentDelta => return segment_delta_valid(table, steps),
            Self::ByteEncoding => {
                let length = short(2)?;
                fits(length <= limit && length >= 262)
            }
            Self::HighByte => high_byte_valid(table, steps),
            Self::Mixed => {
                fits(limit >= 16 + 8192)?;
                let length = long(4)?;
                fits(length <= limit && length >= 16 + 8192)?;
                let groups = long(8204)?;
                fits(groups <= (limit - 8208) / 12)?;
                ascending_groups(table, 8208, groups, steps)
            }
            Self::Trimmed => {
                fits(limit >= 10)?;
                let (length, count) = (short(2)?, short(8)?);
                fits(length <= limit && length >= 10 + 2 * count)
            }
            Self::TrimmedArray => {
                fits(limit >= 20)?;
                let (length, count) = (long(4)?, long(16)?);
                fits(length <= limit && length >= 20 && (length - 20) / 2 >= count)
            }
            Self::SegmentedCoverage | Self::ManyToOne => {
                fits(limit >= 16)?;
                let (length, groups) = (long(4)?, long(12)?);
                fits(length <= limit && length >= 16 && (length - 16) / 12 >= groups)?;
                ascending_groups(table, 16, groups, steps)
            }
        }
        .map(|()| SegmentOrder::Sorted)
    }
}

/// What a charmap reads codes through: a `cmap` subtable, or one of the
/// charmaps a CFF face gets besides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CharmapKind {
    /// A `cmap` subtable.
    Subtable(CmapFormat),
    /// The Unicode charmap built from the glyph names of a CFF face without
    /// a Unicode subtable (Windows platform, encoding 1).
    GlyphNames,
    /// The encoding of a name-keyed CFF face (platform 7, encoding 0
    /// Standard, 1 Expert or 2 Custom).
    CffEncoding,
}

impl CharmapKind {
    /// The subtable's format number, or `None` for a charmap that is not a
    /// `cmap` subtable.
    pub const fn format_number(self) -> Option<u16> {
        match self {
            Self::Subtable(format) => Some(format.number()),
            Self::GlyphNames | Self::CffEncoding => None,
        }
    }
}

/// Groups of formats 8, 12 and 13 at `at` ascend without overlapping.
fn ascending_groups(table: &[u8], at: usize, groups: usize, steps: &mut Visits) -> Option<()> {
    // Counted here and added once, so the count stays in a register.
    let cap = groups.min(usize::try_from(steps.0?).unwrap_or(usize::MAX));
    let mut read = 0;
    let mut last = None;
    let ascending = (0..cap).all(|g| {
        read += 1;
        let Some((start, end)) = u32_at(table, at + 12 * g).zip(u32_at(table, at + 4 + 12 * g))
        else {
            return false;
        };
        let ascends = start <= end && last.is_none_or(|last| start > last);
        last = Some(end);
        ascends
    });
    steps.spend(read + usize::from(ascending && cap < groups))?;
    ascending.then_some(())
}

/// Validates a format 2 subtable: the keys and the subheaders they reach fit
/// the table, and each subheader's glyph array lies within the subtable after
/// the subheaders.
fn high_byte_valid(table: &[u8], steps: &mut Visits) -> Option<()> {
    let fits = |ok: bool| ok.then_some(());
    fits(table.len() >= 4)?;
    let length = usize::from(u16_at(table, 2)?);
    fits(length <= table.len() && length >= 6 + 512)?;
    let subheaders = (0..256)
        .map(|n| u16_at(table, 6 + 2 * n).map(|key| usize::from(key >> 3)))
        .try_fold(0, |most, key| key.map(|key| most.max(key)))?;
    let glyph_ids = 518 + (subheaders + 1) * 8;
    fits(glyph_ids <= table.len())?;
    steps.spend(256 + subheaders)?;
    for n in 0..=subheaders {
        let header = HighByteHeader::at(table, 518 + 8 * n);
        if header.count == 0 || header.offset == 0 {
            continue;
        }
        let ids = header.array;
        fits(ids >= glyph_ids && ids + 2 * header.count as usize <= length)?;
    }
    Some(())
}

/// Validates a format 14 subtable or, `extended`, a format 15 one with
/// three-byte glyphs: the selector records ascend and their default and
/// non-default tables fit and ascend below U+110000.
fn variations_valid(table: &[u8], extended: bool, steps: &mut Visits) -> Option<()> {
    let fits = |ok: bool| ok.then_some(());
    let long = |at: usize| u32_at(table, at).and_then(|n| usize::try_from(n).ok());
    let record = if extended { 6 } else { 5 };
    fits(table.len() >= 10)?;
    let (length, selectors) = (long(2)?, long(6)?);
    fits(length <= table.len() && length >= 10 && (length - 10) / 11 >= selectors)?;
    let mut last_selector = 1;
    for n in 0..selectors {
        steps.spend(1)?;
        let at = 10 + 11 * n;
        let selector = u24_at(table, at)?;
        let (defaults, mappings) = (long(at + 3)?, long(at + 7)?);
        fits(defaults < length && mappings < length && selector >= last_selector)?;
        last_selector = selector + 1;
        if defaults != 0 {
            let ranges = long(defaults)?;
            fits(ranges <= table.len().checked_sub(defaults + 4)? / 4)?;
            let mut last = 0;
            for i in 0..ranges {
                steps.spend(1)?;
                let at = defaults + 4 + 4 * i;
                let (base, count) = (u24_at(table, at)?, u32::from(*table.get(at + 3)?));
                fits(base + count < 0x11_0000 && base >= last)?;
                last = base + count + 1;
            }
        }
        if mappings != 0 {
            let count = long(mappings)?;
            fits(count <= table.len().checked_sub(mappings + 4)? / record)?;
            let mut last = 0;
            for i in 0..count {
                steps.spend(1)?;
                let code = u24_at(table, mappings + 4 + record * i)?;
                fits(code < 0x11_0000 && code >= last)?;
                last = code + 1;
            }
        }
    }
    Some(())
}

/// Validates a format 4 subtable: the segment arrays fit the rest of the
/// `cmap` table, no segment starts after it ends, and glyph-array offsets
/// stay within the table, but for a final 0xFFFF segment. Returns the order
/// of its segments.
fn segment_delta_valid(table: &[u8], steps: &mut Visits) -> Option<SegmentOrder> {
    let limit = table.len();
    let fits = |ok: bool| ok.then_some(());
    // The subtable is measured to the end of `cmap`, whatever its length says.
    fits(limit >= 16)?;
    let segments = usize::from(u16_at(table, 6)? / 2);
    fits(limit >= 16 + 8 * segments)?;
    steps.spend(segments)?;
    let (starts, offsets) = (16 + 2 * segments, 16 + 6 * segments);
    let glyph_ids = offsets + 2 * segments;
    let (mut order, mut last_start, mut last_end) = (SegmentOrder::Sorted, 0, 0);
    for n in 0..segments {
        let end = usize::from(u16_at(table, 14 + 2 * n)?);
        let start = usize::from(u16_at(table, starts + 2 * n)?);
        let offset = usize::from(u16_at(table, offsets + 2 * n)?);
        fits(start <= end)?;
        // Overlapping segments pass at the default level, ordered or not.
        if n > 0 && start <= last_end {
            order = order.max(if last_start > start || last_end > end {
                SegmentOrder::Unsorted
            } else {
                SegmentOrder::Overlapping
            });
        }
        (last_start, last_end) = (start, end);
        let sentinel = n == segments - 1 && start == 0xffff && end == 0xffff;
        if offset == 0xffff {
            fits(sentinel)?;
        } else if offset != 0 && !sentinel {
            let array = offsets + 2 * n + offset;
            fits(array >= glyph_ids && array + 2 * (end - start + 1) <= limit)?;
        }
    }
    Some(order)
}

/// What a platform and encoding number mean, for cmap subtables and name
/// records alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CharEncoding {
    /// Unicode BMP: Windows encoding 1, or Unicode-platform encodings 0 to 3.
    Unicode,
    /// Full Unicode: Windows encoding 10, or Unicode-platform encodings 4 and 6.
    UnicodeFull,
    /// Unicode variation sequences (Unicode-platform encoding 5, cmap format
    /// 14, or FreeType's format 15).
    UnicodeVariations,
    /// Windows Symbol (encoding 0): codes usually in U+F020..U+F0FF.
    Symbol,
    /// Macintosh Roman (Macintosh encoding 0).
    MacRoman,
    /// Any other platform-specific encoding.
    Other,
}

impl CharEncoding {
    /// The encoding `id` names on `platform`.
    pub const fn of(platform: Platform, id: u16) -> Self {
        match (platform, id) {
            (Platform::Windows, 1) | (Platform::Unicode, 0..=3) => Self::Unicode,
            (Platform::Windows, 10) | (Platform::Unicode, 4 | 6) => Self::UnicodeFull,
            (Platform::Unicode, 5) => Self::UnicodeVariations,
            (Platform::Windows, 0) => Self::Symbol,
            (Platform::Macintosh, 0) => Self::MacRoman,
            _ => Self::Other,
        }
    }
}

/// One selectable subtable of a face; [`Charmap`] is its public view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Subtable {
    platform: Platform,
    encoding: u16,
    format: CmapFormat,
    /// The order validation found format 4's segments in.
    order: SegmentOrder,
    /// The subtable's offset in the file.
    offset: usize,
    /// The end of the `cmap` table in the file.
    end: usize,
}

/// A variation-sequence subtable that passed validation (format 14, or 15
/// with three-byte glyphs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Variations {
    pub(crate) table: Table,
    pub(crate) extended: bool,
}

/// The subtables of a `cmap` table that are read.
#[derive(Debug)]
pub(crate) struct Subtables {
    /// The subtables that map codes, in directory order.
    pub(crate) list: BudgetVec<Subtable>,
    /// Whether a variation-sequence subtable (format 14 or 15, which maps no
    /// codes) is listed for the Unicode platform or as Windows (3, 1): a CFF
    /// face then gets no charmap built from glyph names.
    unicode_variations: bool,
    /// The first valid (0, 5) variation-sequence subtable, which variation
    /// sequences are read from.
    pub(crate) variation_sequences: Option<Variations>,
}

/// What validating one subtable gave: a selectable format, a variation-sequence
/// subtable, or nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kept {
    /// A selectable format, with the order of format 4's segments.
    Format(CmapFormat, SegmentOrder),
    /// A variation-sequence subtable: format 14, or 15 when `extended`.
    Variations { extended: bool },
    /// A subtable of another format, or one that fails validation.
    None,
}

impl Kept {
    /// Validates the subtable `sub` (its bytes to the end of the `cmap`
    /// table); `steps` counts the records read.
    fn of(sub: &[u8], steps: &mut Visits) -> Self {
        match u16_at(sub, 0) {
            Some(n @ (14 | 15)) => variations_valid(sub, n == 15, steps)
                .map_or(Self::None, |()| Self::Variations { extended: n == 15 }),
            number => number
                .and_then(CmapFormat::from_number)
                .and_then(|format| format.check(sub, steps).map(|order| (format, order)))
                .map_or(Self::None, |(format, order)| Self::Format(format, order)),
        }
    }
}

/// One encoding record: a platform and encoding, and the subtable's offset
/// in the `cmap` table.
#[derive(Clone, Copy, Debug)]
struct Record {
    platform: Platform,
    encoding: u16,
    offset: u32,
    index: u16,
    kept: Kept,
}

impl Subtables {
    /// Whether a subtable of any format, variation sequences included, is
    /// listed for the Unicode platform or as Windows (3, 1).
    pub(crate) fn has_unicode(&self) -> bool {
        self.unicode_variations
            || self.list.iter().any(|s| {
                s.platform == Platform::Unicode
                    || (s.platform == Platform::Windows && s.encoding == 1)
            })
    }

    /// No subtables.
    pub(crate) fn empty(budget: &Budget) -> Self {
        Self {
            list: BudgetVec::new(budget),
            unicode_variations: false,
            variation_sequences: None,
        }
    }

    /// Keeps the subtable `record` points at, as validation found it.
    fn keep(&mut self, table: Table, record: Record) -> Result<()> {
        let Record {
            platform,
            encoding,
            offset,
            kept,
            ..
        } = record;
        let offset = offset as usize;
        match kept {
            Kept::Format(format, order) => {
                let subtable = Subtable {
                    platform,
                    encoding,
                    format,
                    order,
                    offset: table.offset + offset,
                    end: table.offset + table.len,
                };
                self.list.try_push(subtable).map_err(|e| e.error)?;
            }
            Kept::Variations { extended } => {
                self.unicode_variations |= platform == Platform::Unicode
                    || (platform == Platform::Windows && encoding == 1);
                if platform == Platform::Unicode && encoding == 5 {
                    self.variation_sequences.get_or_insert(Variations {
                        table: Table {
                            offset: table.offset + offset,
                            len: table.len - offset,
                        },
                        extended,
                    });
                }
            }
            Kept::None => {}
        }
        Ok(())
    }
}

/// Reads the encoding records, keeping the subtables that pass validation,
/// in directory order. A table too short for its header has no subtables,
/// records stop at the table's end, and a record at offset 0 is skipped. A
/// subtable is validated once however many records point at it, and the
/// records it reads are charged to `work`.
pub(crate) fn parse(
    data: &[u8],
    table: Table,
    budget: &Budget,
    work: &mut WorkBudget,
) -> Result<Subtables> {
    let bytes = slice(data, table.offset, table.len)?;
    let mut subtables = Subtables::empty(budget);
    let mut records = records(bytes, budget, work)?;
    let records = records.as_mut_slice();
    records.sort_unstable_by_key(|r| r.offset);
    let mut last: Option<(u32, Kept)> = None;
    for record in records.iter_mut() {
        if let Some((_, kept)) = last.filter(|&(seen, _)| seen == record.offset) {
            record.kept = kept;
            continue;
        }
        let mut visits = Visits::new(work);
        let subtable = bytes.get(record.offset as usize..).unwrap_or_default();
        record.kept = Kept::of(subtable, &mut visits);
        visits.settle(work)?;
        last = Some((record.offset, record.kept));
    }
    records.sort_unstable_by_key(|r| r.index);
    for &record in records.iter() {
        subtables.keep(table, record)?;
    }
    Ok(subtables)
}

/// The encoding records of the `cmap` table `bytes` with a subtable, in
/// directory order.
fn records(bytes: &[u8], budget: &Budget, work: &mut WorkBudget) -> Result<BudgetVec<Record>> {
    let mut list = BudgetVec::new(budget);
    // The version is ignored: the format allows newer subtables under 0.
    let Some(count) = u16_at(bytes, 2) else {
        return Ok(list);
    };
    let records = usize::from(count).min(bytes.len().saturating_sub(4) / 8);
    charge(work, records)?;
    list.try_reserve_exact(records)?;
    let mut r = Reader::at(bytes, 4)?;
    for index in 0..records as u16 {
        let platform = Platform::from_id(r.u16()?);
        let encoding = r.u16()?;
        let offset = r.u32()?;
        if offset != 0 {
            let record = Record {
                platform,
                encoding,
                offset,
                index,
                kept: Kept::None,
            };
            list.try_push(record).map_err(|e| e.error)?;
        }
    }
    Ok(list)
}

impl Subtable {
    fn table<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        // A missing validated span has no entries to look up.
        data.get(self.offset..self.end).unwrap_or_default()
    }

    /// The glyph `code` maps to, without the glyph-count check.
    fn lookup(&self, table: &[u8], code: u32, glyph_count: u32) -> Option<u32> {
        match self.format {
            CmapFormat::ByteEncoding => {
                let code = usize::try_from(code).ok().filter(|&c| c < 256)?;
                table.get(6 + code).map(|&g| u32::from(g))
            }
            CmapFormat::HighByte => Some(u32::from(high_byte(table, code))),
            CmapFormat::SegmentDelta => {
                Some(SegmentDelta::new(table, self.order, glyph_count).char_index(code))
            }
            CmapFormat::Trimmed => {
                let first = u32::from(u16_at(table, 6)?);
                let count = u32::from(u16_at(table, 8)?);
                trimmed(table, 10, first, count, code)
            }
            CmapFormat::Mixed => groups(mixed_groups(table)?, code, true),
            CmapFormat::TrimmedArray => {
                trimmed(table, 20, u32_at(table, 12)?, u32_at(table, 16)?, code)
            }
            CmapFormat::SegmentedCoverage => groups(table, code, true),
            CmapFormat::ManyToOne => groups(table, code, false),
        }
    }

    /// For formats 2, 4 and 8: the first code after `code` that maps to a
    /// glyph other than zero, and that glyph; `None` past the last.
    fn next_mapping(
        &self,
        table: &[u8],
        code: u32,
        glyph_count: u32,
        resume: &mut Resume,
        steps: &mut Visits,
    ) -> Option<(u32, u32)> {
        match self.format {
            CmapFormat::HighByte => high_byte_next(table, code, steps),
            CmapFormat::SegmentDelta => {
                let (code, glyph) = SegmentDelta::new(table, self.order, glyph_count).char_next(
                    &mut resume.segment,
                    code,
                    steps,
                );
                (glyph != 0).then_some((code, glyph))
            }
            CmapFormat::Mixed => mixed_next(table, code, glyph_count, &mut resume.group, steps),
            _ => None,
        }
    }

    /// Range `i` of codes the subtable can map, in subtable order; formats 2,
    /// 4 and 8 are stepped through instead.
    fn code_range(&self, table: &[u8], i: usize) -> Option<(u32, u32)> {
        match self.format {
            CmapFormat::ByteEncoding => (i == 0).then_some((0, 255)),
            CmapFormat::Trimmed | CmapFormat::TrimmedArray => {
                (i == 0).then_some(())?;
                let (first, count) = if self.format == CmapFormat::Trimmed {
                    (u32::from(u16_at(table, 6)?), u32::from(u16_at(table, 8)?))
                } else {
                    (u32_at(table, 12)?, u32_at(table, 16)?)
                };
                Some((first, first.checked_add(count.checked_sub(1)?)?))
            }
            CmapFormat::SegmentedCoverage | CmapFormat::ManyToOne => {
                let count = usize::try_from(u32_at(table, 12)?).ok()?;
                (i < count).then_some(())?;
                let at = 16 + 12 * i;
                let (first, last) = (u32_at(table, at)?, u32_at(table, at + 4)?);
                Some((first, last.max(first)))
            }
            CmapFormat::HighByte | CmapFormat::SegmentDelta | CmapFormat::Mixed => None,
        }
    }
}

/// Where a charmap's mappings come from.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Source<'f> {
    Table(Subtable),
    Names(&'f UnicodeMap),
    Encoding(&'f Encoding),
}

/// A charmap of one face: a `cmap` subtable, or a charmap a CFF face gets
/// besides ([`CharmapKind`]). It borrows the face, so it cannot be used with
/// another face.
#[derive(Clone, Copy, Debug)]
pub struct Charmap<'f> {
    data: &'f [u8],
    glyph_count: u32,
    source: Source<'f>,
    work: u64,
}

impl<'f> Charmap<'f> {
    pub(crate) const fn new(
        data: &'f [u8],
        glyph_count: u32,
        source: Source<'f>,
        work: u64,
    ) -> Self {
        Self {
            data,
            glyph_count,
            source,
            work,
        }
    }

    /// The encoding record's platform; Windows for the charmap built from
    /// glyph names, platform 7 for a CFF encoding.
    pub const fn platform(&self) -> Platform {
        match self.source {
            Source::Table(subtable) => subtable.platform,
            Source::Names(_) => Platform::Windows,
            Source::Encoding(_) => Platform::Other(7),
        }
    }

    /// The encoding record's platform-specific encoding number.
    pub const fn encoding_id(&self) -> u16 {
        match self.source {
            Source::Table(subtable) => subtable.encoding,
            Source::Names(_) => 1,
            Source::Encoding(encoding) => encoding.id as u16,
        }
    }

    /// What the platform and encoding number mean.
    pub const fn encoding(&self) -> CharEncoding {
        CharEncoding::of(self.platform(), self.encoding_id())
    }

    /// What the charmap reads codes through.
    pub const fn kind(&self) -> CharmapKind {
        match self.source {
            Source::Table(subtable) => CharmapKind::Subtable(subtable.format),
            Source::Names(_) => CharmapKind::GlyphNames,
            Source::Encoding(_) => CharmapKind::CffEncoding,
        }
    }

    /// Priority among the selectable Unicode charmaps. Formats 14 and 15
    /// supply variation sequences separately.
    pub(crate) fn unicode_priority(&self) -> u8 {
        match (self.platform(), self.encoding_id()) {
            (Platform::Windows, 10) | (Platform::Unicode, 4) => 2,
            (Platform::Unicode, 6)
                if self.kind() == CharmapKind::Subtable(CmapFormat::ManyToOne) =>
            {
                2
            }
            (Platform::Unicode | Platform::Iso, _) | (Platform::Windows, 1) => 1,
            _ => 0,
        }
    }

    /// The glyph `code` maps to, looked up unchanged. Unmapped codes and glyphs at or
    /// above the face's glyph count give `None`.
    pub fn glyph(&self, code: u32) -> Option<GlyphId> {
        let glyph = match self.source {
            Source::Table(subtable) => {
                subtable.lookup(subtable.table(self.data), code, self.glyph_count)?
            }
            Source::Names(map) => u32::from(map.char_index(code)),
            Source::Encoding(encoding) => {
                u32::from(*encoding.glyphs.get(usize::try_from(code).ok()?)?)
            }
        };
        self.valid(glyph)
    }

    /// `glyph` unless it is 0 or at or above the glyph count, which is no
    /// glyph.
    fn valid(&self, glyph: u32) -> Option<GlyphId> {
        let glyph = u16::try_from(glyph)
            .ok()
            .filter(|&g| g != 0 && u32::from(g) < self.glyph_count)?;
        Some(GlyphId(glyph))
    }

    /// The first code after `code` the charmap gives a glyph other than
    /// zero, perhaps one past the glyph count, and that glyph. `steps` counts
    /// the records and codes it passes over.
    fn next_mapping(
        &self,
        code: u32,
        resume: &mut Resume,
        steps: &mut Visits,
    ) -> Option<(u32, u32)> {
        match self.source {
            Source::Table(subtable) => subtable.next_mapping(
                subtable.table(self.data),
                code,
                self.glyph_count,
                resume,
                steps,
            ),
            Source::Names(map) => match map.char_next(code) {
                (_, 0) => None,
                (code, glyph) => Some((code, u32::from(glyph))),
            },
            Source::Encoding(encoding) => {
                let start = usize::try_from(code).ok()?.checked_add(1)?;
                for (i, &glyph) in encoding.glyphs.get(start..)?.iter().enumerate() {
                    steps.spend(1)?;
                    if glyph != 0 {
                        return Some(((start + i) as u32, u32::from(glyph)));
                    }
                }
                None
            }
        }
    }

    /// Whether the mappings are read by stepping from each code to the next
    /// mapped one, rather than by the subtable's ranges.
    const fn steps(&self) -> bool {
        !matches!(
            self.source,
            Source::Table(Subtable {
                format: CmapFormat::ByteEncoding
                    | CmapFormat::Trimmed
                    | CmapFormat::TrimmedArray
                    | CmapFormat::SegmentedCoverage
                    | CmapFormat::ManyToOne,
                ..
            })
        )
    }

    /// Every (code, glyph) pair without glyph 0: for formats 2, 4 and 8 and
    /// the charmaps that are not subtables, code 0 when it maps and then each
    /// next mapped code in turn, as FreeType enumerates a charmap; for the
    /// other formats, by range or group in subtable order and by code within
    /// each, where codes above U+10FFFF are not visited. Each code visited or
    /// step taken costs one unit of the face's work limit; when it runs out
    /// the iterator yields `Error::Policy` once and ends.
    pub fn mappings(&self) -> Mappings<'f> {
        Mappings {
            charmap: *self,
            walk: if self.steps() {
                Walk::Steps {
                    last: None,
                    resume: Resume::default(),
                }
            } else {
                Walk::Ranges {
                    range: 0,
                    codes: None,
                }
            },
            work: WorkBudget::new(self.work),
        }
    }
}

/// The iterator of [`Charmap::mappings`].
#[derive(Debug)]
pub struct Mappings<'f> {
    charmap: Charmap<'f>,
    walk: Walk,
    work: WorkBudget,
}

/// How far the walk over a charmap's mappings has come.
#[derive(Debug)]
enum Walk {
    /// Through the codes of each range the subtable lists.
    Ranges {
        /// The next range.
        range: usize,
        /// The next code and the last code of the current range.
        codes: Option<(u32, u32)>,
    },
    /// From each mapped code to the next.
    Steps {
        /// The last code given, or 0 once it is known not to map.
        last: Option<u32>,
        resume: Resume,
    },
    Done,
}

/// Where stepping from the last code given goes on, so that a step does not
/// pass over the records before it again.
#[derive(Debug, Default)]
struct Resume {
    /// Format 4's segment.
    segment: SegmentState,
    /// Format 8's group.
    group: usize,
}

impl Iterator for Mappings<'_> {
    type Item = Result<(u32, GlyphId)>;

    fn next(&mut self) -> Option<Self::Item> {
        let mapping = match &mut self.walk {
            Walk::Ranges { range, codes } => {
                next_in_ranges(&self.charmap, range, codes, &mut self.work)
            }
            Walk::Steps { last, resume } => next_step(&self.charmap, last, resume, &mut self.work),
            Walk::Done => return None,
        };
        if !matches!(mapping, Some(Ok(_))) {
            self.walk = Walk::Done;
        }
        mapping
    }
}

/// The next mapped code of the ranges from `range` on, after what is left of
/// the current one, `codes`.
fn next_in_ranges(
    charmap: &Charmap<'_>,
    range: &mut usize,
    codes: &mut Option<(u32, u32)>,
    work: &mut WorkBudget,
) -> Option<Result<(u32, GlyphId)>> {
    let Source::Table(subtable) = charmap.source else {
        return None;
    };
    let table = subtable.table(charmap.data);
    loop {
        let Some((code, last)) = *codes else {
            let (first, last) = subtable.code_range(table, *range)?;
            *range += 1;
            if first > MAX_CODE {
                return None;
            }
            *codes = Some((first, last.min(MAX_CODE)));
            continue;
        };
        *codes = (code < last).then_some((code + 1, last));
        if !work.try_charge(1) {
            return Some(Err(Error::Policy("font work")));
        }
        if let Some(glyph) = charmap.glyph(code) {
            return Some(Ok((code, glyph)));
        }
    }
}

/// Code 0 when it maps, then each next code whose glyph is below the glyph
/// count.
fn next_step(
    charmap: &Charmap<'_>,
    last: &mut Option<u32>,
    resume: &mut Resume,
    work: &mut WorkBudget,
) -> Option<Result<(u32, GlyphId)>> {
    let mut code = match *last {
        Some(code) => code,
        None => {
            *last = Some(0);
            if let Some(glyph) = charmap.glyph(0) {
                return Some(Ok((0, glyph)));
            }
            0
        }
    };
    loop {
        let mut steps = Visits::new(work);
        let next = steps
            .spend(1)
            .and_then(|()| charmap.next_mapping(code, resume, &mut steps));
        if let Err(error) = steps.settle(work) {
            return Some(Err(error));
        }
        let (next, glyph) = next?;
        code = next;
        if let Some(glyph) = charmap.valid(glyph) {
            *last = Some(code);
            return Some(Ok((code, glyph)));
        }
    }
}

/// How a Unicode variation sequence maps, in a `cmap` format 14 or 15 subtable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Variant {
    /// To the base character's glyph in the face's Unicode charmap.
    Default,
    /// To this glyph.
    Glyph(GlyphId),
    /// Not at all.
    None,
}

/// A `cmap` variation-sequence subtable: format 14, or the format 15 variant
/// whose mappings name three-byte glyphs.
/// [`Font::variation_sequences`](crate::Font::variation_sequences) gives the
/// face's; [`Self::format14`] reads one another reader selects.
#[derive(Clone, Copy, Debug)]
pub struct VariationSequences<'f> {
    table: &'f [u8],
    extended: bool,
}

impl<'f> VariationSequences<'f> {
    pub(crate) const fn new(table: &'f [u8], extended: bool) -> Self {
        Self { table, extended }
    }

    /// The sequences of the format 14 subtable starting `table`, read to the
    /// end of the `cmap` table, for a reader that selects the subtable by
    /// its own rule.
    pub const fn format14(table: &'f [u8]) -> Self {
        Self::new(table, false)
    }

    /// How `c` followed by `selector` maps: the selector's record, then its
    /// default ranges, then its mappings, where glyph 0 is none, each found
    /// by binary search ([`bsearch`], whose result on the ascending tables
    /// validation keeps does not depend on the probes). An offset of zero is
    /// no table, as is one whose entries run past the end of the `cmap`
    /// table, and a glyph beyond 65535 is none. FreeType 2.15.0 and HarfBuzz
    /// 14.6.0 both read a subtable they keep this way.
    pub fn variant(&self, c: u32, selector: u32) -> Variant {
        let table = self.table;
        let u24 = |t: &[u8], at: usize| u24_at(t, at).unwrap_or(0);
        let long = |t: &[u8], at: usize| u32_at(t, at).map_or(0, |n| n as usize);
        // Entries of `size` bytes after a 32-bit count at `at`, if they fit.
        let entries = |t: &[u8], at: usize, size: usize| {
            let count = long(t, at);
            (count <= t.len().saturating_sub(at + 4) / size).then_some(count)
        };
        let records = entries(table, 6, 11).unwrap_or(0);
        let Some(record) = bsearch(records, |i| u24(table, 10 + 11 * i).cmp(&selector)) else {
            return Variant::None;
        };
        let at = 10 + 11 * record;
        let part = |offset: usize| (offset != 0).then(|| table.get(offset..)).flatten();
        if let Some(defaults) = part(long(table, at + 3)) {
            let count = entries(defaults, 0, 4).unwrap_or(0);
            let found = bsearch(count, |i| {
                let first = u24(defaults, 4 + 4 * i);
                let last = first + u32::from(defaults.get(4 + 4 * i + 3).copied().unwrap_or(0));
                if c < first {
                    std::cmp::Ordering::Greater
                } else if c > last {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            });
            if found.is_some() {
                return Variant::Default;
            }
        }
        let Some(mappings) = part(long(table, at + 7)) else {
            return Variant::None;
        };
        let record = if self.extended { 6 } else { 5 };
        let count = entries(mappings, 0, record).unwrap_or(0);
        let glyph = bsearch(count, |i| u24(mappings, 4 + record * i).cmp(&c)).map(|i| {
            let at = 4 + record * i + 3;
            if self.extended {
                u24(mappings, at)
            } else {
                u32::from(u16_at(mappings, at).unwrap_or(0))
            }
        });
        match glyph.map(u16::try_from) {
            Some(Ok(glyph)) if glyph != 0 => Variant::Glyph(GlyphId(glyph)),
            _ => Variant::None,
        }
    }
}

/// Formats 6 and 10: `count` glyph words for codes from `first`, at `array`.
fn trimmed(table: &[u8], array: usize, first: u32, count: u32, code: u32) -> Option<u32> {
    let index = code.checked_sub(first).filter(|&i| i < count)?;
    let at = array + 2 * usize::try_from(index).ok()?;
    u16_at(table, at).map(u32::from)
}

/// The order of a format 4 subtable's segments, as validation finds it,
/// which decides how they are searched; `Sorted` for the other formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SegmentOrder {
    /// Ascending without overlaps: searched by bisection.
    Sorted,
    /// Ascending, some overlapping: by bisection, then for the first that
    /// holds the code.
    Overlapping,
    /// Some starts or ends descend: searched in table order.
    Unsorted,
}

/// Where stepping through a format 4 subtable continues from: the last code
/// it gave and the segment that code is in.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SegmentState {
    charcode: u32,
    gindex: u32,
    range: usize,
    start: u32,
    end: u32,
    delta: i32,
    /// Where the segment's glyph array starts in the subtable, if it has one.
    values: Option<usize>,
}

impl SegmentState {
    const NO_CODE: u32 = u32::MAX;
}

impl Default for SegmentState {
    fn default() -> Self {
        Self {
            charcode: Self::NO_CODE,
            gindex: 0,
            range: 0,
            start: 0,
            end: 0,
            delta: 0,
            values: None,
        }
    }
}

/// A format 4 subtable: a linear search through segments validation found
/// unsorted, else a binary search, which for overlapping segments takes the
/// first that holds the code and has glyphs. The arrays are read to the end
/// of the `cmap` table, which bounds glyph arrays; reads past it give zero.
#[derive(Clone, Copy, Debug)]
struct SegmentDelta<'a> {
    table: &'a [u8],
    segments: usize,
    order: SegmentOrder,
    glyph_count: u32,
}

impl<'a> SegmentDelta<'a> {
    fn new(table: &'a [u8], order: SegmentOrder, glyph_count: u32) -> Self {
        let segments = usize::from(u16_at(table, 6).unwrap_or(0) >> 1);
        Self {
            table,
            segments,
            order,
            glyph_count,
        }
    }

    fn word(&self, at: usize) -> u32 {
        u16_at(self.table, at).map_or(0, u32::from)
    }

    fn short(&self, at: usize) -> i32 {
        i32::from(self.word(at) as u16 as i16)
    }

    /// Repairs a last segment 0xFFFF..0xFFFF whose glyph array lies past the
    /// table: delta 1 and no array. `at` is its offset word.
    fn last_fix(
        &self,
        i: usize,
        start: u32,
        end: u32,
        at: usize,
        delta: &mut i32,
        offset: &mut u32,
    ) {
        if i + 1 >= self.segments
            && start == 0xffff
            && end == 0xffff
            && *offset != 0
            && at + *offset as usize + 2 > self.table.len()
        {
            *delta = 1;
            *offset = 0;
        }
    }

    /// A glyph array entry adjusted by `delta`: zero for an empty entry or
    /// one past the glyph count.
    fn array_glyph(&self, at: usize, delta: i32) -> u32 {
        match self.word(at) {
            0 => 0,
            g => match (g as i32).wrapping_add(delta) as u32 & 0xffff {
                g if g >= self.glyph_count => 0,
                g => g,
            },
        }
    }

    const fn delta_glyph(code: u32, delta: i32) -> u32 {
        (code as i32).wrapping_add(delta) as u32 & 0xffff
    }

    /// A glyph within the face, or zero after jumping to the next wrap of
    /// the 16-bit glyph index. A segment with no wrap left yields `None`.
    fn next_delta_glyph(&self, code: &mut u32, end: u32, delta: i32) -> Option<u32> {
        let glyph = Self::delta_glyph(*code, delta);
        if glyph < self.glyph_count {
            return Some(glyph);
        }
        let (start, last) = (*code as i32 + delta, end as i32 + delta);
        let boundary = if start < 0 { 0 } else { 0x1_0000 };
        if start >= boundary || last < boundary {
            return None;
        }
        *code = (boundary - delta) as u32;
        Some(0)
    }

    /// The glyph of `code`, zero for none.
    fn char_index(&self, code: u32) -> u32 {
        if code >= 0x1_0000 {
            0
        } else if self.order == SegmentOrder::Unsorted {
            self.linear::<false>(code, &mut Visits(None)).1
        } else {
            self.binary::<false>(code, &mut Visits(None)).1
        }
    }

    /// The code after `code` that maps, and its glyph (zero at the end).
    /// `steps` counts the segments and codes it passes over.
    fn char_next(&self, state: &mut SegmentState, code: u32, steps: &mut Visits) -> (u32, u32) {
        if code >= 0xffff {
            return (code, 0);
        }
        if self.order == SegmentOrder::Unsorted {
            return self.linear::<true>(code, steps);
        }
        if code == state.charcode {
            self.next(state, steps);
            let gindex = state.gindex;
            return (if gindex != 0 { state.charcode } else { code }, gindex);
        }
        let (charcode, gindex, mid, end) = self.binary::<true>(code, steps);
        if self.segments == 0 {
            return (code, 0);
        }
        // Where the search stopped is the nearest segment to the code.
        let mid = if charcode > end { mid + 1 } else { mid };
        if mid == self.segments && charcode > end {
            return (code, 0);
        }
        if !self.set_range(state, mid, steps) {
            return (if gindex != 0 { charcode } else { code }, gindex);
        }
        state.charcode = charcode;
        let gindex = if gindex != 0 {
            state.gindex = gindex;
            gindex
        } else {
            self.next(state, steps);
            state.gindex
        };
        (if gindex != 0 { state.charcode } else { code }, gindex)
    }

    /// Searches the segments in table order for `code`, or with `next` for
    /// the first mapped code after it: the code found and its glyph, zero
    /// for none.
    fn linear<const NEXT: bool>(&self, code: u32, steps: &mut Visits) -> (u32, u32) {
        let n = self.segments;
        if n == 0 {
            return (code, 0);
        }
        let mut charcode = code + u32::from(NEXT);
        let mut gindex = 0;
        'segments: for i in 0..n {
            if NEXT && steps.spend(1).is_none() {
                return (code, 0);
            }
            let end = self.word(14 + 2 * i);
            let start = self.word(16 + 2 * n + 2 * i);
            if charcode < start {
                if NEXT {
                    charcode = start;
                } else {
                    break;
                }
            }
            while charcode <= end {
                if NEXT && steps.spend(1).is_none() {
                    return (code, 0);
                }
                let at = 16 + 6 * n + 2 * i;
                let mut delta = self.short(16 + 4 * n + 2 * i);
                let mut offset = self.word(at);
                self.last_fix(i, start, end, at, &mut delta, &mut offset);
                if offset == 0xffff {
                    continue 'segments;
                }
                if offset != 0 {
                    let r = at + offset as usize + 2 * (charcode - start) as usize;
                    if NEXT && r > self.table.len() {
                        continue 'segments;
                    }
                    gindex = self.array_glyph(r, delta);
                } else if NEXT {
                    let Some(glyph) = self.next_delta_glyph(&mut charcode, end, delta) else {
                        continue 'segments;
                    };
                    gindex = glyph;
                } else {
                    gindex = Self::delta_glyph(charcode, delta);
                }
                if NEXT && gindex == 0 {
                    if charcode >= 0xffff {
                        break 'segments;
                    }
                    charcode += 1;
                    continue;
                }
                break 'segments;
            }
        }
        (if NEXT { charcode } else { code }, gindex)
    }

    /// Searches the segments by bisection for `code`, or with `next` for the
    /// code after it: the code, its glyph, and the segment and end the search
    /// stopped at, from which stepping goes on.
    fn binary<const NEXT: bool>(&self, code: u32, steps: &mut Visits) -> (u32, u32, usize, u32) {
        let n = self.segments;
        if n == 0 {
            return (code, 0, 0, 0);
        }
        let n2 = 2 * n;
        let mut charcode = code + u32::from(NEXT);
        let mut gindex = 0;
        let (mut min, mut max) = (0, n);
        let (mut mid, mut end);
        // Reads segment `i`, leaving `p` at its offset word.
        let read = |i: usize, p: &mut usize| {
            *p = 14 + 2 * i;
            let end = self.word(*p);
            *p += 2 + n2;
            let start = self.word(*p);
            *p += n2;
            let delta = self.short(*p);
            *p += n2;
            (end, start, delta, self.word(*p))
        };
        loop {
            if NEXT && steps.spend(1).is_none() {
                return (code, 0, 0, 0);
            }
            mid = (min + max) >> 1;
            let mut p = 14 + 2 * mid;
            end = self.word(p);
            p += 2 + n2;
            let mut start = self.word(p);
            if charcode < start {
                max = mid;
            } else if charcode > end {
                min = mid + 1;
            } else {
                p += n2;
                let mut delta = self.short(p);
                p += n2;
                let mut offset = self.word(p);
                self.last_fix(mid, start, end, p, &mut delta, &mut offset);
                if self.order == SegmentOrder::Overlapping {
                    // The first segment holding the code, whose glyphs are
                    // not missing.
                    max = mid;
                    if offset == 0xffff {
                        mid = max + 1;
                    }
                    let mut i = max;
                    while i > 0 {
                        if NEXT && steps.spend(1).is_none() {
                            return (code, 0, 0, 0);
                        }
                        let old = p;
                        let mut q = 14 + 2 * (i - 1);
                        let prev_end = self.word(q);
                        if charcode > prev_end {
                            p = old;
                            break;
                        }
                        (end, start, delta, offset) = read(i - 1, &mut q);
                        p = q;
                        if offset != 0xffff {
                            mid = i - 1;
                        }
                        i -= 1;
                    }
                    if mid == max + 1 {
                        if i != max {
                            (end, start, delta, offset) = read(max, &mut p);
                        }
                        mid = max;
                        i = max + 1;
                        while i < n {
                            if NEXT && steps.spend(1).is_none() {
                                return (code, 0, 0, 0);
                            }
                            p = 14 + 2 * i;
                            let next_end = self.word(p);
                            p += 2 + n2;
                            let next_start = self.word(p);
                            if charcode < next_start {
                                break;
                            }
                            (end, start) = (next_end, next_start);
                            p += n2;
                            delta = self.short(p);
                            p += n2;
                            offset = self.word(p);
                            if offset != 0xffff {
                                mid = i;
                            }
                            i += 1;
                        }
                        i -= 1;
                        if mid == max {
                            mid = i;
                            break;
                        }
                    }
                    if mid != i {
                        (end, start, delta, offset) = read(mid, &mut p);
                    }
                } else if offset == 0xffff {
                    break;
                }
                if offset != 0 {
                    let r = p + offset as usize + 2 * charcode.wrapping_sub(start) as usize;
                    if NEXT && r > self.table.len() {
                        break;
                    }
                    gindex = self.array_glyph(r, delta);
                } else if NEXT {
                    gindex = self
                        .next_delta_glyph(&mut charcode, end, delta)
                        .unwrap_or(0);
                } else {
                    gindex = Self::delta_glyph(charcode, delta);
                }
                break;
            }
            if min >= max {
                break;
            }
        }
        (charcode, gindex, mid, end)
    }

    /// Moves the state to the first segment from `range` whose glyphs are
    /// not missing, or returns `false` past the last.
    fn set_range(&self, state: &mut SegmentState, mut range: usize, steps: &mut Visits) -> bool {
        let n = self.segments;
        while range < n {
            if steps.spend(1).is_none() {
                return false;
            }
            let mut p = 14 + 2 * range;
            state.end = self.word(p);
            p += 2 + 2 * n;
            state.start = self.word(p);
            p += 2 * n;
            state.delta = self.short(p);
            p += 2 * n;
            let mut offset = self.word(p);
            let (start, end) = (state.start, state.end);
            self.last_fix(range, start, end, p, &mut state.delta, &mut offset);
            if offset != 0xffff {
                state.values = (offset != 0).then_some(p + offset as usize);
                state.range = range;
                return true;
            }
            range += 1;
        }
        false
    }

    /// Moves the state to the code after its own that maps, from its segment
    /// on.
    fn next(&self, state: &mut SegmentState, steps: &mut Visits) {
        let mut charcode = state.charcode.wrapping_add(1);
        if charcode < state.start {
            charcode = state.start;
        }
        loop {
            let (end, delta) = (state.end, state.delta);
            'segment: {
                if charcode > end {
                    break 'segment;
                }
                if let Some(values) = state.values {
                    let mut p = values + 2 * (charcode - state.start) as usize;
                    if p > self.table.len() {
                        break 'segment;
                    }
                    loop {
                        if steps.spend(1).is_none() {
                            return;
                        }
                        let g = self.word(p);
                        p += 2;
                        if g != 0 {
                            let g = (g as i32).wrapping_add(delta) as u32 & 0xffff;
                            if g != 0 {
                                (state.charcode, state.gindex) = (charcode, g);
                                return;
                            }
                        }
                        charcode += 1;
                        if charcode > end {
                            break;
                        }
                    }
                } else {
                    loop {
                        if steps.spend(1).is_none() {
                            return;
                        }
                        let Some(g) = self.next_delta_glyph(&mut charcode, end, delta) else {
                            break 'segment;
                        };
                        if g != 0 {
                            (state.charcode, state.gindex) = (charcode, g);
                            return;
                        }
                        charcode += 1;
                        if charcode > end {
                            break;
                        }
                    }
                }
            }
            if !self.set_range(state, state.range + 1, steps) {
                break;
            }
            if charcode < state.start {
                charcode = state.start;
            }
        }
        (state.charcode, state.gindex) = (SegmentState::NO_CODE, 0);
    }
}

/// Format 2: the subheader of `code`: the first one for a single byte whose
/// key is zero, else the one its high byte's key names, but not the first;
/// `None` for codes above 0xFFFF.
fn high_byte_subheader(table: &[u8], code: u32) -> Option<usize> {
    if code >= 0x1_0000 {
        return None;
    }
    let (low, high) = ((code & 0xff) as usize, (code >> 8) as usize);
    let key = |byte: usize| usize::from(u16_at(table, 6 + 2 * byte).unwrap_or(0));
    if high == 0 {
        (key(low) == 0).then_some(518)
    } else {
        let sub = 518 + (key(high) & !7);
        (sub != 518).then_some(sub)
    }
}

/// A format 2 subheader.
#[derive(Clone, Copy, Debug)]
struct HighByteHeader {
    /// The first low byte it maps.
    first: u32,
    count: u32,
    delta: i32,
    /// `idRangeOffset`: zero for no glyph array.
    offset: usize,
    /// Where its glyph array starts in the subtable: the offset counts from
    /// the `idRangeOffset` word itself.
    array: usize,
}

impl HighByteHeader {
    fn at(table: &[u8], sub: usize) -> Self {
        let word = |at: usize| u16_at(table, sub + at).unwrap_or(0);
        let offset = usize::from(word(6));
        Self {
            first: u32::from(word(0)),
            count: u32::from(word(2)),
            delta: i32::from(word(4).cast_signed()),
            offset,
            array: sub + 6 + offset,
        }
    }

    /// The glyph at `position` of its array, the delta added, zero for none.
    fn glyph(&self, table: &[u8], position: u32) -> u16 {
        match u16_at(table, self.array + 2 * position as usize).unwrap_or(0) {
            0 => 0,
            glyph => (i32::from(glyph) + self.delta) as u16,
        }
    }
}

/// Format 2: the glyph of `code`, zero for none.
fn high_byte(table: &[u8], code: u32) -> u16 {
    let Some(sub) = high_byte_subheader(table, code) else {
        return 0;
    };
    let header = HighByteHeader::at(table, sub);
    let index = (code & 0xff).wrapping_sub(header.first);
    if index >= header.count || header.offset == 0 {
        return 0;
    }
    header.glyph(table, index)
}

/// Format 2: the first mapped code after `code` and its glyph, by a walk
/// through the subheaders. A subheader that lists low bytes past 0xFF maps
/// none there: they are not codes of its high byte.
fn high_byte_next(table: &[u8], code: u32, steps: &mut Visits) -> Option<(u32, u32)> {
    let mut code = code.checked_add(1)?;
    while code < 0x1_0000 {
        steps.spend(1)?;
        if let Some(sub) = high_byte_subheader(table, code) {
            let header = HighByteHeader::at(table, sub);
            let start = header.first;
            let end = (start + header.count).min(0x100);
            let low = code & 0xff;
            if low >= end && code <= 0xff {
                code = 0x100;
                continue;
            }
            if header.offset == 0 {
                // Only a malformed table has no glyphs for its first two-byte code.
                if code == 0x100 {
                    return None;
                }
            } else {
                for low in low.max(start)..end {
                    steps.spend(1)?;
                    let glyph = header.glyph(table, low - start);
                    if glyph != 0 {
                        return Some(((code & !0xff) + low, u32::from(glyph)));
                    }
                }
                if code <= 0xff {
                    // The first subheader has no more single-byte codes.
                    code = 0x100;
                    continue;
                }
            }
        }
        code = if code <= 0xff {
            code + 1
        } else {
            (code & !0xff) + 0x100
        };
    }
    None
}

/// A format 8 subtable from where its group count and groups lie as in
/// format 12: past the 8192 bytes of its `is32` bitmap.
fn mixed_groups(table: &[u8]) -> Option<&[u8]> {
    table.get(8192..)
}

/// Format 8: the first mapped code after `code` and its glyph, from group
/// `next` on, which it leaves at the group of that code: the groups ascend,
/// so none before it holds a later one. A group whose glyphs would overflow,
/// or whose next glyph is at or above the glyph count, is passed over for
/// the next one from the same code.
fn mixed_next(
    table: &[u8],
    code: u32,
    glyph_count: u32,
    next: &mut usize,
    steps: &mut Visits,
) -> Option<(u32, u32)> {
    let mut code = code.checked_add(1)?;
    let table = mixed_groups(table)?;
    let count = u32_at(table, 12)? as usize;
    while *next < count {
        steps.spend(1)?;
        let at = 16 + 12 * *next;
        let (start, end) = (u32_at(table, at)?, u32_at(table, at + 4)?);
        let first = u32_at(table, at + 8)?;
        code = code.max(start);
        while code <= end {
            steps.spend(1)?;
            match first.checked_add(code - start) {
                Some(0) => code = code.checked_add(1)?,
                Some(glyph) if glyph < glyph_count => return Some((code, glyph)),
                _ => break,
            }
        }
        *next += 1;
    }
    None
}

/// Formats 8, 12 and 13: binary search over sorted groups. Format 13 groups
/// map to one glyph, the `consecutive` ones to consecutive glyphs.
fn groups(table: &[u8], code: u32, consecutive: bool) -> Option<u32> {
    let count = usize::try_from(u32_at(table, 12)?).ok()?;
    let word = |at: usize| u32_at(table, at).unwrap_or(0);
    let found = bsearch(count, |g| {
        let (start, end) = (word(16 + 12 * g), word(20 + 12 * g));
        if code < start {
            std::cmp::Ordering::Greater
        } else if code > end {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Equal
        }
    });
    let Some(g) = found else {
        return Some(0);
    };
    let (start, glyph) = (word(16 + 12 * g), word(24 + 12 * g));
    if consecutive {
        glyph.checked_add(code - start)
    } else {
        Some(glyph)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CharEncoding, Charmap, CharmapKind, CmapFormat, SegmentOrder, Source, Subtable, parse,
    };
    use crate::GlyphId;
    use crate::compat::libass::text_charmap_among as text_charmap;
    use crate::name::Platform;
    use crate::sfnt::Table;
    use triergon_core::{Budget, Error, WorkBudget};

    fn words(values: &[u16]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_be_bytes()).collect()
    }

    /// A `cmap` with one Windows Unicode record pointing at `subtable`.
    fn cmap(subtable: &[u8]) -> Vec<u8> {
        let mut data = words(&[0, 1, 3, 1]);
        data.extend(12_u32.to_be_bytes());
        data.extend(subtable);
        data
    }

    fn charmaps(data: &[u8], glyphs: u32, work: u64) -> Vec<Charmap<'_>> {
        let budget = Budget::new(1 << 20).unwrap();
        let table = Table {
            offset: 0,
            len: data.len(),
        };
        let subtables = parse(data, table, &budget, &mut WorkBudget::new(10_000)).unwrap();
        subtables
            .list
            .as_slice()
            .iter()
            .map(|&s| Charmap::new(data, glyphs, Source::Table(s), work))
            .collect()
    }

    #[test]
    fn segment_delta_glyph_arrays_and_the_sentinel() {
        // Segments: 'A'..='C' delta +1; 'a'..='b' through the glyph array; 0xFFFF.
        let mut subtable = words(&[4, 0, 0, 6, 0, 0, 0]);
        subtable.extend(words(&[0x43, 0x62, 0xffff, 0]));
        subtable.extend(words(&[0x41, 0x61, 0xffff]));
        subtable.extend(words(&[1, 10, 1]));
        // idRangeOffset of segment 1 counts from its own word to the array after
        // the last idRangeOffset word: two words further on.
        subtable.extend(words(&[0, 4, 0]));
        subtable.extend(words(&[7, 0]));
        let data = cmap(&subtable);
        let [charmap] = charmaps(&data, 0x43, u64::MAX)[..] else {
            panic!("one charmap");
        };
        assert_eq!(charmap.platform(), Platform::Windows);
        assert_eq!(charmap.encoding(), CharEncoding::Unicode);
        assert_eq!(
            charmap.kind(),
            CharmapKind::Subtable(CmapFormat::SegmentDelta)
        );
        assert_eq!(charmap.glyph(0x41), Some(GlyphId(0x42)));
        assert_eq!(
            charmap.glyph(0x42),
            None,
            "glyph 0x43 is past the glyph count"
        );
        assert_eq!(charmap.glyph(0x61), Some(GlyphId(17)));
        assert_eq!(charmap.glyph(0x62), None);
        assert_eq!(charmap.glyph(0x1_0000), None);
        let pairs: Vec<_> = charmap.mappings().map(Result::unwrap).collect();
        assert_eq!(pairs, [(0x41, GlyphId(0x42)), (0x61, GlyphId(17))]);
        // The work runs out within the first `char_next`.
        let [limited] = charmaps(&data, 0x43, 1)[..] else {
            panic!()
        };
        let results: Vec<_> = limited.mappings().collect();
        assert_eq!(results.last(), Some(&Err(Error::Policy("font work"))));
    }

    /// A format 4 subtable of (start, end, delta) segments without glyph
    /// arrays.
    fn segments(segments: &[(u16, u16, u16)]) -> Vec<u8> {
        let n = segments.len() as u16;
        let mut subtable = words(&[4, 0, 0, 2 * n, 0, 0, 0]);
        subtable.extend(words(&segments.iter().map(|s| s.1).collect::<Vec<_>>()));
        subtable.extend(words(&[0]));
        subtable.extend(words(&segments.iter().map(|s| s.0).collect::<Vec<_>>()));
        subtable.extend(words(&segments.iter().map(|s| s.2).collect::<Vec<_>>()));
        subtable.extend(words(&vec![0; segments.len()]));
        subtable
    }

    #[test]
    fn format_4_searches_unsorted_segments_linearly_and_overlapping_ones_first() {
        // Unsorted: FreeType's linear search stops at the first segment that
        // starts past the code, so the later 'A'..='E' never maps it.
        let data = cmap(&segments(&[
            (0x50, 0x60, 1),
            (0x41, 0x45, 2),
            (0xffff, 0xffff, 1),
        ]));
        let [unsorted] = charmaps(&data, 0x100, u64::MAX)[..] else {
            panic!("one charmap");
        };
        assert_eq!(unsorted.glyph(0x42), None);
        assert_eq!(unsorted.glyph(0x55), Some(GlyphId(0x56)));
        let pairs: Vec<_> = unsorted.mappings().map(Result::unwrap).collect();
        assert_eq!(pairs.first(), Some(&(0x50, GlyphId(0x51))));
        assert!(pairs.iter().all(|&(code, _)| code >= 0x50), "{pairs:?}");
        // Overlapping in order: the first segment holding the code maps it.
        let data = cmap(&segments(&[
            (0x41, 0x48, 1),
            (0x45, 0x50, 100),
            (0xffff, 0xffff, 1),
        ]));
        let [overlapping] = charmaps(&data, 0x100, u64::MAX)[..] else {
            panic!("one charmap");
        };
        assert_eq!(overlapping.glyph(0x46), Some(GlyphId(0x47)));
        assert_eq!(overlapping.glyph(0x4a), Some(GlyphId(0x4a + 100)));
        // Stepping goes on through the next segment from where the first ends.
        let pairs: Vec<_> = overlapping.mappings().map(Result::unwrap).collect();
        let codes: Vec<u32> = pairs.iter().map(|&(code, _)| code).collect();
        assert_eq!(codes, (0x41..=0x50).collect::<Vec<_>>());
        assert_eq!(pairs[8], (0x49, GlyphId(0x49 + 100)));
    }

    #[test]
    fn each_step_is_charged_the_segments_and_groups_it_reads() {
        // Unsorted format 4: after U+F000, the next step reads every segment
        // from the first, 32 of them, before it finds nothing.
        let mut list = vec![(0xf000, 0xf000, 0x1001)];
        list.extend((0..30).map(|i| (0x20 + i, 0x20 + i, 0)));
        list.push((0xffff, 0xffff, 1));
        let data = cmap(&segments(&list));
        let all: Vec<_> = charmaps(&data, 0x100, u64::MAX)[0].mappings().collect();
        assert_eq!(all, [Ok((0xf000, GlyphId(1)))]);
        let limited: Vec<_> = charmaps(&data, 0x100, 10)[0].mappings().collect();
        assert_eq!(
            limited,
            [Ok((0xf000, GlyphId(1))), Err(Error::Policy("font work"))]
        );
        // Format 8: the first step reads 30 groups whose glyphs are past the
        // glyph count before the one that maps.
        let groups: Vec<(u32, u32, u32)> = (0..30)
            .map(|i| (0x100 + 2 * i, 0x100 + 2 * i, 1000))
            .chain([(0x200, 0x200, 5)])
            .collect();
        let data = cmap(&mixed(&groups));
        let all: Vec<_> = charmaps(&data, 100, u64::MAX)[0].mappings().collect();
        assert_eq!(all, [Ok((0x200, GlyphId(5)))]);
        let limited: Vec<_> = charmaps(&data, 100, 20)[0].mappings().collect();
        assert_eq!(limited, [Err(Error::Policy("font work"))]);
    }

    /// A format 8 subtable of (first, last, glyph) groups.
    fn mixed(groups: &[(u32, u32, u32)]) -> Vec<u8> {
        let mut subtable = words(&[8, 0]);
        subtable.extend((8208 + 12 * groups.len() as u32).to_be_bytes());
        subtable.extend([0; 4 + 8192]);
        subtable.extend((groups.len() as u32).to_be_bytes());
        for v in groups
            .iter()
            .flat_map(|&(first, last, glyph)| [first, last, glyph])
        {
            subtable.extend(v.to_be_bytes());
        }
        subtable
    }

    #[test]
    fn format_8_groups_are_each_read_once_in_a_walk() {
        // Glyph 0, a glyph past the count and an overflowing one end or skip
        // parts of their groups.
        let mut groups: Vec<_> = (0..300).map(|i| (4 * i, 4 * i + 1, 1 + i)).collect();
        groups.extend([
            (0x1000, 0x1001, 0),
            (0x1002, 0x1005, 998),
            (0x1_0000, 0x1_0002, u32::MAX - 1),
            (0x1_f600, 0x1_f600, 9),
        ]);
        let data = cmap(&mixed(&groups));
        // Each of the 604 steps costs a unit, the group it goes on in, a next
        // group at most and their codes; from the first group on it would
        // be 150 groups on average.
        let charmap = charmaps(&data, 1000, 604 * 5)[0];
        let pairs: Vec<_> = charmap.mappings().map(Result::unwrap).collect();
        let mapped: Vec<_> = (0..=0x1_ffff)
            .filter_map(|code| Some((code, charmap.glyph(code)?)))
            .collect();
        assert_eq!(pairs, mapped);
        assert_eq!(pairs.len(), 604);
        assert_eq!(
            pairs[600..],
            [
                (0x1001, GlyphId(1)),
                (0x1002, GlyphId(998)),
                (0x1003, GlyphId(999)),
                (0x1_f600, GlyphId(9)),
            ]
        );
    }

    #[test]
    fn format_2_steps_only_to_codes_of_the_high_byte() {
        // High bytes 1 and 2 have a subheader each: the first lists low bytes
        // 0xFE to 0x101, of which only two are bytes and the last of those has
        // no glyph, the second low byte 0.
        let mut keys = [0; 256];
        (keys[1], keys[2]) = (8, 16);
        let mut subtable = words(&[2, 0, 0]);
        subtable.extend(words(&keys));
        // The glyph arrays follow the three subheaders, at 542 and 550; each
        // offset counts from its own word, at 532 and 540.
        subtable.extend(words(&[0, 0, 0, 0]));
        subtable.extend(words(&[0xfe, 4, 0, 10]));
        subtable.extend(words(&[0, 1, 0, 10]));
        subtable.extend(words(&[1, 0, 3, 4, 5]));
        let length = subtable.len() as u16;
        subtable[2..4].copy_from_slice(&length.to_be_bytes());
        let data = cmap(&subtable);
        let charmap = charmaps(&data, 10, u64::MAX)[0];
        let pairs: Vec<_> = charmap.mappings().map(Result::unwrap).collect();
        assert_eq!(pairs, [(0x1fe, GlyphId(1)), (0x200, GlyphId(5))]);
        for (code, glyph) in pairs {
            assert_eq!(charmap.glyph(code), Some(glyph));
        }
    }

    #[test]
    fn coverage_and_many_to_one_groups() {
        let mut subtable = words(&[12, 0]);
        subtable.extend(40_u32.to_be_bytes());
        subtable.extend(0_u32.to_be_bytes());
        subtable.extend(2_u32.to_be_bytes());
        for value in [0x20_u32, 0x21, 5, 0x1_f600, 0x1_f600, 9] {
            subtable.extend(value.to_be_bytes());
        }
        let data = cmap(&subtable);
        let charmap = charmaps(&data, 100, u64::MAX)[0];
        assert_eq!(
            charmap.kind(),
            CharmapKind::Subtable(CmapFormat::SegmentedCoverage)
        );
        assert_eq!(charmap.glyph(0x21), Some(GlyphId(6)));
        assert_eq!(charmap.glyph(0x1_f600), Some(GlyphId(9)));
        assert_eq!(charmap.glyph(0x22), None);
        let mut many = data.clone();
        many[13] = 13;
        let charmap = charmaps(&many, 100, u64::MAX)[0];
        assert_eq!(
            (charmap.kind(), charmap.glyph(0x21)),
            (
                CharmapKind::Subtable(CmapFormat::ManyToOne),
                Some(GlyphId(5))
            )
        );
        // A group count beyond the table drops the subtable.
        let mut short = data;
        short[12 + 15] = 3;
        assert!(charmaps(&short, 100, u64::MAX).is_empty());
    }

    #[test]
    fn trimmed_byte_and_unsupported_subtables() {
        let data = cmap(&words(&[6, 14, 0, 0x30, 2, 4, 5]));
        let charmap = charmaps(&data, 10, u64::MAX)[0];
        assert_eq!(
            [0x2f, 0x30, 0x31, 0x32].map(|c| charmap.glyph(c)),
            [None, Some(GlyphId(4)), Some(GlyphId(5)), None]
        );
        assert_eq!(charmap.mappings().count(), 2);
        let mut bytes = words(&[0, 262, 0]);
        bytes.extend((0..=255_u8).map(|c| c / 2));
        let byte_table = cmap(&bytes);
        let charmap = charmaps(&byte_table, 200, u64::MAX)[0];
        assert_eq!(
            (charmap.kind(), charmap.glyph(0x41)),
            (
                CharmapKind::Subtable(CmapFormat::ByteEncoding),
                Some(GlyphId(0x20))
            )
        );
        assert!(charmaps(&cmap(&words(&[2, 0, 0])), 10, u64::MAX).is_empty());
        assert!(charmaps(&cmap(&words(&[0, 262, 0])), 10, u64::MAX).is_empty());
    }

    #[test]
    fn text_charmap_follows_libass_then_freetype() {
        use CmapFormat::{ByteEncoding, ManyToOne, SegmentDelta, SegmentedCoverage};
        let charmaps = |records: &[(u16, u16, CmapFormat)]| -> Vec<Charmap<'static>> {
            records
                .iter()
                .enumerate()
                .map(|(offset, &(platform, encoding, format))| {
                    let subtable = Subtable {
                        platform: Platform::from_id(platform),
                        encoding,
                        format,
                        order: SegmentOrder::Sorted,
                        offset,
                        end: 0,
                    };
                    Charmap::new(&[], 10, Source::Table(subtable), 0)
                })
                .collect()
        };
        let chosen = |records: &[(u16, u16, CmapFormat)]| {
            text_charmap(charmaps(records).into_iter()).map(|(index, _)| index)
        };
        // (3, 10) anywhere, then the first (3, 1), then the first other Windows one.
        let windows = [
            (0, 3, SegmentDelta),
            (3, 0, SegmentDelta),
            (3, 1, SegmentDelta),
            (3, 1, SegmentDelta),
            (3, 10, SegmentedCoverage),
            (3, 10, SegmentedCoverage),
        ];
        assert_eq!(chosen(&windows), Some(4));
        assert_eq!(chosen(&windows[..4]), Some(2));
        assert_eq!(chosen(&windows[..2]), Some(1));
        assert_eq!(
            chosen(&[(1, 0, ByteEncoding), (3, 5, SegmentDelta)]),
            Some(1)
        );
        // Without Windows subtables, FreeType's default: the last full-Unicode
        // one ((0, 6) only in format 13), else the last Unicode or ISO one.
        let unicode = [
            (0, 4, SegmentedCoverage),
            (0, 3, SegmentDelta),
            (0, 6, SegmentedCoverage),
            (2, 1, SegmentDelta),
            (1, 0, ByteEncoding),
        ];
        assert_eq!(chosen(&unicode), Some(0));
        assert_eq!(chosen(&unicode[1..]), Some(2));
        assert_eq!(chosen(&unicode[1..3]), Some(1));
        assert_eq!(chosen(&[(0, 3, SegmentDelta), (0, 6, ManyToOne)]), Some(1));
        // Otherwise the first subtable.
        assert_eq!(
            chosen(&[(1, 0, ByteEncoding), (1, 1, SegmentDelta)]),
            Some(0)
        );
        assert_eq!(chosen(&[]), None);
        // The charmap FreeType builds from glyph names is a Windows Unicode one;
        // an Adobe encoding charmap is neither.
        let budget = Budget::new(1 << 16).unwrap();
        let names: [Option<&[u8]>; 1] = [Some(b"A")];
        let map = crate::postscript::UnicodeMap::new(names.into_iter(), &budget)
            .unwrap()
            .unwrap();
        let encoding = crate::cff::Encoding {
            id: crate::cff::EncodingKind::Standard,
            glyphs: [0; 256],
        };
        let mut built = charmaps(&[(1, 0, ByteEncoding)]);
        built.extend([
            Charmap::new(&[], 10, Source::Names(&map), 0),
            Charmap::new(&[], 10, Source::Encoding(&encoding), 0),
        ]);
        assert_eq!(text_charmap(built.iter().copied()).map(|(i, _)| i), Some(1));
        built.remove(1);
        assert_eq!(text_charmap(built.iter().copied()).map(|(i, _)| i), Some(0));
    }
}
