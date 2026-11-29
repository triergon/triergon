//! The sfnt container: collection header and table directory (OpenType "Font file"
//! and "Font collections").
//! The `fvar` header check is translated from FreeType 2.15.0 (see
//! `docs/provenance.md`).

use crate::read::{Reader, TRUNCATED, u32_at};
use crate::work::charge;
use triergon_core::{Error, Result, WorkBudget};

const TRUETYPE: u32 = 0x0001_0000;
const APPLE_TRUE: u32 = u32::from_be_bytes(*b"true");
const OTTO: u32 = u32::from_be_bytes(*b"OTTO");
const COLLECTION: u32 = u32::from_be_bytes(*b"ttcf");
const TABLE_RECORD: usize = 16;

/// The outline technology a face declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Flavor {
    /// `glyf` and `loca`.
    TrueType,
    /// `CFF ` or `CFF2`.
    Cff,
}

/// A table's byte range in the file. Collection faces locate tables relative to
/// the start of the file, as standalone fonts do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Table {
    pub(crate) offset: usize,
    pub(crate) len: usize,
}

impl Table {
    pub(crate) fn bytes(self, data: &[u8]) -> &[u8] {
        // The directory validates these ranges. A missing range supplies no table bytes.
        data.get(self.offset..self.offset + self.len)
            .unwrap_or_default()
    }
}

/// The tables this crate reads, and the directory records for looking up others.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Tables {
    /// The face's table records, 16 bytes each.
    pub(crate) records: Table,
    pub(crate) head: Option<Table>,
    pub(crate) hhea: Option<Table>,
    pub(crate) hmtx: Option<Table>,
    pub(crate) vhea: Option<Table>,
    pub(crate) vmtx: Option<Table>,
    /// The extended `HHEA`, `HMTX`, `VHEA` and `VMTX`, with 32-bit record
    /// counts, which are read where the lower-case header is missing.
    pub(crate) extended_hhea: Option<Table>,
    pub(crate) extended_hmtx: Option<Table>,
    pub(crate) extended_vhea: Option<Table>,
    pub(crate) extended_vmtx: Option<Table>,
    pub(crate) maxp: Option<Table>,
    pub(crate) os2: Option<Table>,
    pub(crate) name: Option<Table>,
    pub(crate) cmap: Option<Table>,
    pub(crate) glyf: Option<Table>,
    pub(crate) loca: Option<Table>,
    pub(crate) cff: Option<Table>,
    pub(crate) cff2: Option<Table>,
    pub(crate) kern: Option<Table>,
    pub(crate) post: Option<Table>,
    pub(crate) fpgm: Option<Table>,
    pub(crate) prep: Option<Table>,
    pub(crate) fvar: Option<Table>,
    /// The bytes from `loca` to the next table that starts after it, or to the
    /// end of the file: a short `loca` is read that far.
    pub(crate) loca_room: usize,
}

impl Tables {
    fn slot(&mut self, tag: [u8; 4]) -> Option<&mut Option<Table>> {
        Some(match &tag {
            b"head" => &mut self.head,
            b"hhea" => &mut self.hhea,
            b"hmtx" => &mut self.hmtx,
            b"vhea" => &mut self.vhea,
            b"vmtx" => &mut self.vmtx,
            b"HHEA" => &mut self.extended_hhea,
            b"HMTX" => &mut self.extended_hmtx,
            b"VHEA" => &mut self.extended_vhea,
            b"VMTX" => &mut self.extended_vmtx,
            b"maxp" => &mut self.maxp,
            b"OS/2" => &mut self.os2,
            b"name" => &mut self.name,
            b"cmap" => &mut self.cmap,
            b"glyf" => &mut self.glyf,
            b"loca" => &mut self.loca,
            b"CFF " => &mut self.cff,
            b"CFF2" => &mut self.cff2,
            b"kern" => &mut self.kern,
            b"post" => &mut self.post,
            b"fpgm" => &mut self.fpgm,
            b"prep" => &mut self.prep,
            b"fvar" => &mut self.fvar,
            _ => return None,
        })
    }
}

fn table_records(bytes: &[u8]) -> impl Iterator<Item = ([u8; 4], u32, u32)> + '_ {
    bytes.as_chunks::<TABLE_RECORD>().0.iter().map(
        |&[a, b, c, d, _, _, _, _, o0, o1, o2, o3, n0, n1, n2, n3]| {
            (
                [a, b, c, d],
                u32::from_be_bytes([o0, o1, o2, o3]),
                u32::from_be_bytes([n0, n1, n2, n3]),
            )
        },
    )
}

/// The first nonempty table `tag` among `records` that lies inside `data`.
pub(crate) fn find(data: &[u8], records: Table, tag: [u8; 4]) -> Option<Table> {
    table_records(records.bytes(data))
        .filter(|&(name, _, _)| name == tag)
        .find_map(|(_, offset, len)| {
            let offset = usize::try_from(offset).ok()?;
            let len = usize::try_from(len).ok()?;
            (len > 0 && offset.checked_add(len)? <= data.len()).then_some(Table { offset, len })
        })
}

/// The tables of advances and side bearings, which are kept when they run
/// past the end of the file.
fn is_metrics(tag: &[u8; 4]) -> bool {
    matches!(tag, b"hmtx" | b"HMTX" | b"vmtx" | b"VMTX")
}

/// The number of faces in `data`: the collection's count, or one for a single font.
pub(crate) fn face_count(data: &[u8]) -> Result<u32> {
    let mut r = Reader::new(data);
    match r.u32()? {
        COLLECTION => {
            r.skip(4)?; // majorVersion, minorVersion
            let count = r.u32()?;
            if count == 0 {
                return Err(Error::Invalid("empty font collection"));
            }
            if u64::from(count) > ((data.len() - r.offset()) / size_of::<u32>()) as u64 {
                return Err(TRUNCATED);
            }
            Ok(count)
        }
        TRUETYPE | APPLE_TRUE | OTTO => Ok(1),
        _ => Err(Error::Unsupported("font file signature")),
    }
}

/// The directory offset of face `index`.
fn face_offset(data: &[u8], index: u32) -> Result<usize> {
    let count = face_count(data)?;
    if index >= count {
        return Err(Error::Invalid("face index outside the font file"));
    }
    if u32_at(data, 0) != Some(COLLECTION) {
        return Ok(0);
    }
    let at = usize::try_from(index)
        .ok()
        .and_then(|i| i.checked_mul(4)?.checked_add(12))
        .ok_or(Error::Overflow)?;
    let offset = u32_at(data, at).ok_or(TRUNCATED)?;
    usize::try_from(offset).map_err(|_| Error::Overflow)
}

/// Reads the table directory of face `index`.
///
/// A table whose range starts beyond the file is absent. One that ends beyond it is
/// absent too, except the metrics tables (`hmtx`, `vmtx` and their extended
/// forms), which keep the whole records that exist.
pub(crate) fn directory(
    data: &[u8],
    index: u32,
    work: &mut WorkBudget,
) -> Result<(Flavor, Tables)> {
    let mut r = Reader::at(data, face_offset(data, index)?)?;
    let signature = r.u32()?;
    let count = usize::from(r.u16()?);
    r.skip(6)?; // searchRange, entrySelector, rangeShift
    charge(work, count)?;
    let records_at = r.offset();
    let records = r.take(count.checked_mul(TABLE_RECORD).ok_or(Error::Overflow)?)?;
    let mut tables = Tables {
        records: Table {
            offset: records_at,
            len: records.len(),
        },
        ..Tables::default()
    };
    for (tag, offset, len) in table_records(records) {
        let offset = usize::try_from(offset).map_err(|_| Error::Overflow)?;
        let len = usize::try_from(len).map_err(|_| Error::Overflow)?;
        let Some(slot) = tables.slot(tag) else {
            continue;
        };
        if slot.is_some() || offset > data.len() {
            continue;
        }
        // A table past the end of the file is dropped, except the metrics
        // tables, cut to a multiple of four bytes; the first table of a tag
        // with a nonzero length counts.
        let available = data.len() - offset;
        let len = if len <= available {
            len
        } else if is_metrics(&tag) {
            available & !3
        } else {
            continue;
        };
        if len > 0 {
            *slot = Some(Table { offset, len });
        }
    }
    if let Some(loca) = tables.loca {
        let starts = table_records(records).filter_map(|(tag, offset, len)| {
            let offset = usize::try_from(offset).ok()?;
            let len = usize::try_from(len).ok()?;
            let kept = offset <= data.len() && (len <= data.len() - offset || is_metrics(&tag));
            kept.then_some(offset)
        });
        tables.loca_room = starts
            .filter_map(|start| start.checked_sub(loca.offset).filter(|&gap| gap > 0))
            .min()
            .unwrap_or(data.len() - loca.offset);
    }
    let flavor = match signature {
        TRUETYPE | APPLE_TRUE if tables.glyf.is_some() => Flavor::TrueType,
        OTTO | TRUETYPE if tables.cff.is_some() || tables.cff2.is_some() => Flavor::Cff,
        TRUETYPE | APPLE_TRUE | OTTO => return Err(Error::Invalid("face has no outlines")),
        _ => return Err(Error::Unsupported("sfnt version")),
    };
    Ok((flavor, tables))
}

/// The axis count of an `fvar` table whose header is valid, which gives the
/// face a design vector at the default instance; zero for none. The header
/// is valid with version 1.0, 20-byte axis records, 1 to 0x3FFE axes, at most
/// 0x7EFF instances of 4 or 6 bytes plus four per axis, and arrays inside the
/// table.
pub(crate) fn fvar_axes(data: &[u8], fvar: Option<Table>) -> u16 {
    let Some(bytes) = fvar.map(|t| t.bytes(data)).filter(|b| b.len() >= 20) else {
        return 0;
    };
    let mut r = Reader::new(bytes);
    let header = (|| {
        let version = r.u32()?;
        let offset = r.u16()?;
        r.skip(2)?;
        Ok::<_, Error>((version, offset, r.u16()?, r.u16()?, r.u16()?, r.u16()?))
    })();
    let Ok((version, offset, axes, axis_size, instances, instance_size)) = header else {
        return 0;
    };
    let [axes_n, instances_n, instance_size_n] = [axes, instances, instance_size].map(usize::from);
    if version != 0x0001_0000
        || axis_size != 20
        || !(1..=0x3ffe).contains(&axes)
        || (instance_size_n != 4 + 4 * axes_n && instance_size_n != 6 + 4 * axes_n)
        || instances > 0x7eff
    {
        return 0;
    }
    let end = usize::from(offset) + 20 * axes_n + instance_size_n * instances_n;
    if end <= bytes.len() { axes } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::{Flavor, Table, directory, face_count, fvar_axes};
    use triergon_core::{Error, WorkBudget};

    fn font(signature: &[u8; 4], tables: &[(&[u8; 4], u32, u32)]) -> Vec<u8> {
        let mut data = signature.to_vec();
        data.extend((tables.len() as u16).to_be_bytes());
        data.extend([0; 6]);
        for (tag, offset, len) in tables {
            data.extend(*tag);
            data.extend([0; 4]);
            data.extend(offset.to_be_bytes());
            data.extend(len.to_be_bytes());
        }
        data
    }

    #[test]
    fn tables_outside_the_file_are_absent_except_a_short_hmtx() {
        let mut data = font(
            b"\0\x01\0\0",
            &[
                (b"glyf", 92, 0),
                (b"glyf", 92, 4),
                (b"hmtx", 102, 8),
                (b"name", 102, 8),
                (b"zzzz", 0, 1),
            ],
        );
        data.extend([0; 16]);
        let (flavor, tables) = directory(&data, 0, &mut WorkBudget::new(100)).unwrap();
        assert_eq!(flavor, Flavor::TrueType);
        // The empty first `glyf` does not count; `hmtx` keeps whole records.
        assert_eq!(tables.glyf.unwrap().len, 4);
        assert_eq!(tables.hmtx.unwrap().len, 4);
        assert!(tables.name.is_none());
        // Lookups by tag skip the empty first record the same way.
        assert_eq!(super::find(&data, tables.records, *b"glyf").unwrap().len, 4);
        assert!(super::find(&data, tables.records, *b"name").is_none());
        assert!(super::find(&data, tables.records, *b"GSUB").is_none());
    }

    #[test]
    fn a_collection_count_requires_one_offset_per_face() {
        let data = b"ttcf\0\x01\0\0\0\0\0\x02\0\0\0\x10";
        assert_eq!(face_count(data), Err(crate::read::TRUNCATED));
    }

    #[test]
    fn collections_count_and_locate_faces() {
        let face = font(b"OTTO", &[(b"CFF ", 0, 4)]);
        let mut data = b"ttcf\0\x01\0\0\0\0\0\x02".to_vec();
        data.extend(20_u32.to_be_bytes());
        data.extend(20_u32.to_be_bytes());
        data.extend(&face);
        assert_eq!(face_count(&data), Ok(2));
        assert_eq!(
            directory(&data, 1, &mut WorkBudget::new(100)).unwrap().0,
            Flavor::Cff
        );
        assert_eq!(
            directory(&data, 2, &mut WorkBudget::new(100)).unwrap_err(),
            Error::Invalid("face index outside the font file")
        );
        assert_eq!(
            face_count(b"wOFF"),
            Err(Error::Unsupported("font file signature"))
        );
        assert!(directory(&data, 0, &mut WorkBudget::new(0)).is_err());
    }

    #[test]
    fn fvar_gives_its_axes_only_with_a_header_freetype_accepts() {
        // Version 1.0, axes at 16, two axes of 20 bytes, one instance of
        // 4 + 4 × 2 bytes, then the arrays.
        let header = |version: u32, axis_size: u16, instance_size: u16| {
            let mut fvar = version.to_be_bytes().to_vec();
            for v in [16_u16, 2, 2, axis_size, 1, instance_size] {
                fvar.extend(v.to_be_bytes());
            }
            fvar.resize(16 + 40 + usize::from(instance_size), 0);
            fvar
        };
        let axes = |fvar: &[u8]| {
            let table = Table {
                offset: 0,
                len: fvar.len(),
            };
            fvar_axes(fvar, Some(table))
        };
        assert_eq!(axes(&header(0x0001_0000, 20, 12)), 2);
        assert_eq!(axes(&header(0x0001_0000, 20, 14)), 2);
        assert_eq!(axes(&header(0x0002_0000, 20, 12)), 0);
        assert_eq!(axes(&header(0x0001_0000, 16, 12)), 0);
        assert_eq!(axes(&header(0x0001_0000, 20, 13)), 0);
        // Arrays past the table's end, and a table shorter than 20 bytes.
        assert_eq!(axes(&header(0x0001_0000, 20, 12)[..60]), 0);
        assert_eq!(axes(&header(0x0001_0000, 20, 12)[..19]), 0);
        assert_eq!(fvar_axes(&[], None), 0);
        let mut oversized = header(0x0001_0000, 20, 12);
        oversized[4..6].fill(0xff);
        oversized[8..16].fill(0xff);
        assert_eq!(axes(&oversized), 0);
    }
}
