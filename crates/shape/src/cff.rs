//! Glyph extents of CFF and CFF2 charstrings as HarfBuzz's OpenType font
//! functions report them (`hb_font_get_glyph_extents` at units per em).
//!
//! The tables are read as Adobe's Technical Note #5176 (*The Compact Font
//! Format Specification*) and the OpenType specification's CFF2 chapter lay
//! them out, and the charstrings run as Technical Note #5177 (*The Type 2
//! Charstring Format*) defines them. Where HarfBuzz settles what the
//! specifications leave open, or departs from them, the rule names the probe
//! under `harness/shape/probes` that shows it (`cargo xtask shape probe`).
//!
//! `triergon-font`'s charstring reader gives FreeType's outlines and box,
//! which differ: it computes in 16.16, allows 48 operands in CFF, 16 nested
//! calls and any number of operations within the work budget; this one
//! computes in `f64` and allows 513 operands, 10 nested calls and 200,000
//! operations.

mod charstring;
mod table;

use charstring::Run;
use table::{Charset, Index, Program, charge_dict, dict_find, fd_select, offset};
use triergon_core::checked::u16_at;
use triergon_core::{Error, Result, WorkBudget};
use triergon_font::{Font, GlyphId, OutlineFormat};

/// A CFF or CFF2 table's parts that do not depend on the glyph, read once
/// for a face, whose glyphs' extents it then gives.
pub(crate) struct Face<'a> {
    table: &'a [u8],
    version: Version<'a>,
    charstrings: Index<'a>,
    global: Index<'a>,
    privates: Privates<'a>,
    /// The face's limit on nested subroutine calls.
    depth: u32,
}

/// What a CFF table has that a CFF2 one does not, and the reverse.
#[derive(Clone, Copy)]
enum Version<'a> {
    /// CFF, with a name-keyed table's charset, for the accented form of
    /// `endchar`.
    Cff { charset: Option<Charset<'a>> },
    /// CFF2, with its ItemVariationStore.
    Cff2 { store: Option<&'a [u8]> },
}

impl Version<'_> {
    const fn is_cff2(self) -> bool {
        matches!(self, Self::Cff2 { .. })
    }
}

/// Where a glyph's Private DICT is: the one of a name-keyed CFF table, or
/// the Font DICT FDSelect gives the glyph (Font DICT 0 in a CFF2 table
/// without FDSelect).
enum Privates<'a> {
    One([i64; 2]),
    FdArray {
        select: Option<usize>,
        fonts: Index<'a>,
    },
}

impl std::fmt::Debug for Face<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Face")
            .field("cff2", &self.version.is_cff2())
            .field("glyphs", &self.charstrings.index.len())
            .finish_non_exhaustive()
    }
}

impl<'a> Face<'a> {
    /// The face's CFF or CFF2 table, `None` for a TrueType face, a face
    /// without the table, or a table it cannot read.
    pub(crate) fn new(font: &'a Font) -> Option<Self> {
        let (tag, cff2) = match font.outline_format() {
            OutlineFormat::Cff => (*b"CFF ", false),
            OutlineFormat::Cff2 => (*b"CFF2", true),
            OutlineFormat::TrueType => return None,
        };
        Self::read(font.table(tag)?, cff2, font.limits().depth)
    }

    fn read(table: &'a [u8], cff2: bool, depth: u32) -> Option<Self> {
        let header = usize::from(*table.get(2)?);
        if cff2 {
            let top = table.get(header..header + usize::from(u16_at(table, 3)?))?;
            let (global, _) = Index::read(table, header + top.len(), true)?;
            let (charstrings, _) = Index::read(table, offset(dict_find(top, 17)?[1])?, true)?;
            let select = match dict_find(top, 0x0C25) {
                Some(v) => Some(offset(v[1])?),
                None => None,
            };
            let (fonts, _) = Index::read(table, offset(dict_find(top, 0x0C24)?[1])?, true)?;
            let store = match dict_find(top, 24) {
                Some(v) => {
                    let at = offset(v[1])?;
                    let len = usize::from(u16_at(table, at)?);
                    Some(table.get(at + 2..at + 2 + len)?)
                }
                None => None,
            };
            return Some(Self {
                table,
                version: Version::Cff2 { store },
                charstrings,
                global,
                privates: Privates::FdArray { select, fonts },
                depth,
            });
        }
        let (_, at) = Index::read(table, header, false)?;
        let (tops, at) = Index::read(table, at, false)?;
        let (_, at) = Index::read(table, at, false)?;
        let (global, _) = Index::read(table, at, false)?;
        let top = tops.get(0)?;
        let (charstrings, _) = Index::read(table, offset(dict_find(top, 17)?[1])?, false)?;
        let cid = dict_find(top, 0x0C1E).is_some();
        let privates = if cid {
            Privates::FdArray {
                select: Some(offset(dict_find(top, 0x0C25)?[1])?),
                fonts: Index::read(table, offset(dict_find(top, 0x0C24)?[1])?, false)?.0,
            }
        } else {
            Privates::One(dict_find(top, 18)?)
        };
        let charset = (!cid).then(|| Charset {
            table,
            at: dict_find(top, 15).map_or(0, |v| v[1]),
            glyphs: charstrings.index.len(),
        });
        Some(Self {
            table,
            version: Version::Cff { charset },
            charstrings,
            global,
            privates,
            depth,
        })
    }

    /// The extents HarfBuzz's OpenType font functions give `glyph` of a CFF or
    /// CFF2 face, in font units: x bearing, y bearing (the top), width and height
    /// (zero or negative).
    ///
    /// The box holds every point the charstring draws, control points included:
    /// the current point when a line or curve starts and each point it adds, so a
    /// moveto counts only once something is drawn from it. Coordinates are kept
    /// unrounded; each side is rounded half up, the bearings being the rounded
    /// left and top and the size the difference of the rounded sides, each
    /// saturating at the 32-bit range, and an axis over which the box has no
    /// extent gives a zero bearing and size. The FontMatrix does not apply.
    /// probe: cff-box, cff2-box, cff-matrix, cff-huge
    ///
    /// `Ok(None)` is a glyph HarfBuzz gives no extents for: one outside the
    /// face, a table it cannot read, or a charstring that fails, as the probes
    /// under `harness/shape/probes` show each failure. A charstring that draws
    /// nothing gives `Some([0; 4])`.
    ///
    /// # Errors
    ///
    /// `Policy` when the charstring or its charset or font dictionary lookup
    /// exceeds `work`, or its subroutine calls nest deeper
    /// than the face's [`Limits`](triergon_font::Limits) depth.
    pub(crate) fn extents(
        &self,
        glyph: GlyphId,
        work: &mut WorkBudget,
    ) -> Result<Option<[i32; 4]>> {
        match self.draw(glyph.0, work) {
            Ok(extents) => Ok(Some(extents)),
            Err(Fault::Glyph) => Ok(None),
            Err(Fault::Limit(error)) => Err(error),
        }
    }

    fn draw(&self, glyph: u16, work: &mut WorkBudget) -> Step<[i32; 4]> {
        let program = self.program(glyph, work)?;
        let charstring = program
            .charstrings
            .get(u32::from(glyph))
            .ok_or(Fault::Glyph)?;
        Run::new(&program, self.depth, work).extents(charstring)
    }

    /// The parts `glyph`'s charstring runs with: the face's, and the local
    /// subroutines and `vsindex` of its Private DICT.
    fn program(&self, glyph: u16, work: &mut WorkBudget) -> Step<Program<'a>> {
        let private = match self.privates {
            Privates::One(private) => private,
            Privates::FdArray { select, fonts } => {
                let fd = match select {
                    Some(at) => fd_select(self.table, at, glyph, self.version.is_cff2(), work)?,
                    None => 0,
                };
                let dict = fonts.get(fd).ok_or(Fault::Glyph)?;
                charge_dict(work, dict)?;
                dict_find(dict, 18).ok_or(Fault::Glyph)?
            }
        };
        let (local, vsindex) = Program::private(self.table, private, self.version.is_cff2(), work)?;
        Ok(Program {
            version: self.version,
            charstrings: self.charstrings,
            global: self.global,
            local,
            vsindex,
        })
    }
}

/// [`Face::extents`] of glyph `glyph` of the CFF (or, with `cff2`, CFF2) table
/// `table`, with calls nesting at most `depth` deep.
#[cfg(test)]
fn table_extents(
    table: &[u8],
    cff2: bool,
    glyph: u16,
    depth: u32,
    work: &mut WorkBudget,
) -> Result<Option<[i32; 4]>> {
    Face::read(table, cff2, depth).map_or(Ok(None), |face| face.extents(GlyphId(glyph), work))
}

/// Why a charstring stopped short: it fails the glyph, or it exceeded the
/// caller's bounds.
enum Fault {
    Glyph,
    Limit(Error),
}

type Step<T> = std::result::Result<T, Fault>;

#[cfg(test)]
mod tests {
    use super::table::{Index, Program, fd_select};
    use super::{Fault, table_extents};
    use triergon_core::{Error, WorkBudget};

    /// A CFF2 INDEX with one-byte offsets.
    fn index(objects: &[&[u8]]) -> Vec<u8> {
        let mut out = (objects.len() as u32).to_be_bytes().to_vec();
        out.extend(&cff_index(objects)[2..]);
        out
    }

    /// A CFF INDEX with one-byte offsets.
    fn cff_index(objects: &[&[u8]]) -> Vec<u8> {
        let mut out = (objects.len() as u16).to_be_bytes().to_vec();
        if objects.is_empty() {
            return out;
        }
        out.push(1);
        let mut offset = 1;
        out.push(offset);
        for object in objects {
            offset += object.len() as u8;
            out.push(offset);
        }
        for object in objects {
            out.extend_from_slice(object);
        }
        out
    }

    /// A DICT integer in the five-byte form.
    fn int(value: i32) -> Vec<u8> {
        let mut out = vec![29];
        out.extend(value.to_be_bytes());
        out
    }

    /// A CFF2 table of `glyphs` with local subroutines `local`.
    fn cff2(glyphs: &[&[u8]], local: &[&[u8]]) -> Vec<u8> {
        let top_len = 5 + 1 + 5 + 2;
        let global = index(&[]);
        let charstrings_at = 5 + top_len + global.len();
        let charstrings = index(glyphs);
        let fd_array_at = charstrings_at + charstrings.len();
        let private_len = if local.is_empty() { 0 } else { 6 };
        let font_dict = [int(private_len), int(0), vec![18]].concat();
        let fd_array_len = index(&[&font_dict]).len();
        let private_at = (fd_array_at + fd_array_len) as i32;
        let font_dict = [int(private_len), int(private_at), vec![18]].concat();
        let mut out = vec![2, 0, 5];
        out.extend((top_len as u16).to_be_bytes());
        out.extend(int(charstrings_at as i32));
        out.push(17);
        out.extend(int(fd_array_at as i32));
        out.extend([12, 36]);
        out.extend(global);
        out.extend(charstrings);
        out.extend(index(&[&font_dict]));
        if !local.is_empty() {
            out.extend(int(private_len));
            out.push(19);
            out.extend(index(local));
        }
        out
    }

    /// A name-keyed CFF table of `glyphs`, glyph g after .notdef named by
    /// string ID `sids[g - 1]`, with local subroutines `local`.
    fn cff(glyphs: &[&[u8]], sids: &[u16], local: &[&[u8]]) -> Vec<u8> {
        let fixed = 4 + cff_index(&[b"a"]).len() + 3 + 25 + 2 + 2;
        let charstrings = cff_index(glyphs);
        let mut charset = vec![0];
        charset.extend(sids.iter().flat_map(|sid| sid.to_be_bytes()));
        let charstrings_at = fixed as i32;
        let charset_at = charstrings_at + charstrings.len() as i32;
        let private_at = charset_at + charset.len() as i32;
        let private = [int(6), vec![19]].concat();
        let top = [
            int(charstrings_at),
            vec![17],
            int(charset_at),
            vec![15],
            int(private.len() as i32),
            int(private_at),
            vec![18],
        ]
        .concat();
        let mut out = vec![1, 0, 4, 1];
        out.extend(cff_index(&[b"a"]));
        out.extend(cff_index(&[&top]));
        out.extend([0, 0, 0, 0]);
        assert_eq!(out.len(), fixed);
        out.extend(charstrings);
        out.extend(charset);
        out.extend(private);
        out.extend(cff_index(local));
        out
    }

    fn run(table: &[u8], glyph: u16) -> Option<[i32; 4]> {
        table_extents(table, true, glyph, 16, &mut WorkBudget::new(1 << 20)).unwrap()
    }

    /// `n` as a one-byte charstring number.
    const fn n(v: i8) -> u8 {
        (v as i16 + 139) as u8
    }

    #[test]
    fn an_index_finds_its_objects() {
        let data = index(&[b"ab", b"", b"c"]);
        let (index, end) = Index::read(&data, 0, true).unwrap();
        assert_eq!(end, data.len());
        assert_eq!(index.get(0), Some(&b"ab"[..]));
        assert_eq!(index.get(1), Some(&b""[..]));
        assert_eq!(index.get(2), Some(&b"c"[..]));
        assert_eq!(index.get(3), None);
    }

    #[test]
    fn the_box_holds_control_points_and_rounds_each_side_half_up() {
        let curve = [n(0), n(0), 21, n(0), n(100), n(100), n(0), n(0), n(-100), 8];
        // From (0.5, -1.5) a line of (100.25, 2.5).
        let line = [
            255, 0, 0, 0x80, 0, 255, 0xFF, 0xFE, 0x80, 0, 21, 255, 0, 100, 0x40, 0, 255, 0, 2,
            0x80, 0, 5,
        ];
        let table = cff2(&[&[], &curve, &line, &[n(10), n(10), 21]], &[]);
        assert_eq!(run(&table, 0), Some([0; 4]));
        assert_eq!(run(&table, 1), Some([0, 100, 100, -100]));
        assert_eq!(run(&table, 2), Some([1, 1, 100, -2]));
        assert_eq!(run(&table, 3), Some([0; 4]));
        assert_eq!(run(&table, 4), None);
    }

    #[test]
    fn an_axis_without_extent_is_zero() {
        let table = cff2(&[&[n(100), n(50), 21, n(50), 6]], &[]);
        assert_eq!(run(&table, 0), Some([100, 0, 50, 0]));
    }

    #[test]
    fn unknown_operators_clear_the_stack_and_too_few_moveto_operands_fail() {
        // 10 20 add 30 40 rlineto from (100, 100); then rmoveto with one operand.
        let add = [n(100), n(100), 21, n(10), n(20), 12, 10, n(30), n(40), 5];
        let table = cff2(&[&add, &[n(1), 21]], &[]);
        assert_eq!(run(&table, 0), Some([100, 140, 30, -40]));
        assert_eq!(run(&table, 1), None);
    }

    #[test]
    fn hvcurveto_takes_its_final_delta_as_the_probes_show() {
        // Five operands: one curve and its final delta; ten: two curves.
        let five = [n(0), n(0), 21, n(10), n(10), n(10), n(10), n(5), 31];
        let ten = [
            n(0),
            n(0),
            21,
            n(10),
            n(10),
            n(10),
            n(10),
            n(10),
            n(10),
            n(10),
            n(10),
            n(5),
            n(5),
            31,
            n(0),
            n(-100),
            5,
        ];
        let table = cff2(&[&five, &ten], &[]);
        assert_eq!(run(&table, 0), Some([0, 20, 25, -20]));
        // The curves end at (40, 40); the line down then shows the end point.
        assert_eq!(run(&table, 1), Some([0, 40, 40, -100]));
    }

    #[test]
    fn subroutines_nest_ten_deep() {
        // Local k calls k + 1 (k < 11); local 11 draws.
        let mut local: Vec<Vec<u8>> = (0..11).map(|k| vec![n(k + 1 - 107), 10]).collect();
        local.push(vec![n(10), n(10), 5]);
        let local: Vec<&[u8]> = local.iter().map(Vec::as_slice).collect();
        let ten = [n(0), n(0), 21, n(2 - 107), 10];
        let eleven = [n(0), n(0), 21, n(1 - 107), 10];
        let table = cff2(&[&ten, &eleven], &local);
        assert_eq!(run(&table, 0), Some([0, 10, 10, -10]));
        assert_eq!(run(&table, 1), None);
        let limited = table_extents(&table, true, 0, 3, &mut WorkBudget::new(1 << 20));
        assert!(matches!(limited, Err(Error::Policy(_))));
    }

    #[test]
    fn blend_keeps_the_defaults_and_vsindex_follows_its_rules() {
        // Without a store k = 0: 10 20 2 blend leaves 10 20.
        let blend = [n(0), n(0), 21, n(10), n(20), n(2), 16, 5];
        let twice = [n(0), 15, n(0), 15];
        let table = cff2(&[&blend, &twice, &[n(1), 16]], &[]);
        assert_eq!(run(&table, 0), Some([0, 20, 10, -20]));
        assert_eq!(run(&table, 1), None);
        assert_eq!(run(&table, 2), None);
    }

    #[test]
    fn cff_charstrings_end_with_endchar_and_accent_through_the_charset() {
        // 1: A (SID 34), x 100..500, y 0..600; 2: acute (SID 125), x and y
        // 100..200; 3: A with the acute moved by (50, 20); 4: an accent the
        // charset lacks (code 197); 5: no endchar; 6: a subroutine without
        // return; 7: a subroutine that returns.
        let a = [
            n(100),
            n(0),
            21,
            247,
            92,
            248,
            236,
            247,
            92,
            252,
            236,
            5,
            14,
        ];
        let acute = [n(100), n(100), 21, n(100), n(100), 5, 14];
        let table = cff(
            &[
                &[14],
                &a,
                &acute,
                &[n(50), n(20), n(65), 247, 86, 14],
                &[n(50), n(20), n(65), 247, 89, 14],
                &[n(10), n(10), 21],
                &[n(10), n(10), 21, n(-107), 10, 14],
                &[n(10), n(10), 21, n(-106), 10, 14],
            ],
            &[34, 125, 391, 392, 393, 394, 395],
            &[&[n(5), n(5), 5], &[n(5), n(5), 5, 11]],
        );
        let cff_run =
            |glyph| table_extents(&table, false, glyph, 16, &mut WorkBudget::new(1 << 20)).unwrap();
        assert_eq!(cff_run(0), Some([0; 4]));
        assert_eq!(cff_run(1), Some([100, 600, 400, -600]));
        assert_eq!(cff_run(2), Some([100, 200, 100, -100]));
        assert_eq!(cff_run(3), Some([100, 600, 400, -600]));
        assert_eq!(cff_run(4), None);
        assert_eq!(cff_run(5), None);
        assert_eq!(cff_run(6), None);
        assert_eq!(cff_run(7), Some([10, 15, 5, -5]));
    }

    #[test]
    fn work_is_bounded() {
        let table = cff2(&[&[n(1); 40]], &[]);
        let result = table_extents(&table, true, 0, 16, &mut WorkBudget::new(10));
        assert!(matches!(result, Err(Error::Policy(_))));
    }

    #[test]
    fn private_dictionary_reads_reserve_their_input_size() {
        let dict = [139, 22];
        let mut work = WorkBudget::new(3);
        assert!(matches!(
            Program::private(&dict, [2, 0], true, &mut work),
            Err(Fault::Limit(Error::Policy("charstring work")))
        ));
        assert_eq!(work.spent(), 2);
        assert!(matches!(
            Program::private(&dict, [2, 0], true, &mut WorkBudget::new(4)),
            Ok((None, 0))
        ));
    }

    #[test]
    fn font_dictionary_selection_charges_each_range() {
        let data = [3, 0, 2, 0, 0, 1, 0, 10, 2, 0, 20];
        let mut limited = WorkBudget::new(1);
        assert!(matches!(
            fd_select(&data, 0, 15, false, &mut limited),
            Err(Fault::Limit(Error::Policy("charstring work")))
        ));
        assert_eq!(limited.spent(), 1);
        assert!(matches!(
            fd_select(&data, 0, 15, false, &mut WorkBudget::new(2)),
            Ok(2)
        ));
        let wide = [4, 0, 0, 0, 1, 0, 0, 0, 10, 1, 2, 0, 0, 0, 20];
        assert!(matches!(
            fd_select(&wide, 0, 15, true, &mut WorkBudget::new(1)),
            Ok(258)
        ));
    }

    #[test]
    fn malformed_tables_give_no_extents() {
        let table = cff2(&[&[n(10), n(10), 21, n(5), n(5), 5]], &[]);
        for len in 0..table.len() {
            let _ = table_extents(&table[..len], true, 0, 16, &mut WorkBudget::new(1 << 20));
        }
        assert_eq!(run(&table[..3], 0), None);
        assert_eq!(
            table_extents(&table, false, 0, 16, &mut WorkBudget::new(1 << 20)).unwrap(),
            None
        );
    }
}
