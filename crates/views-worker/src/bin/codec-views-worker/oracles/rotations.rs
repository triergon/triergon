use std::cell::RefCell;

use triergon::render::font::{Font, GlyphId, Limits, compat::libass};
use triergon::render::shape::{
    Metrics,
    compat::libass::{FaceRotations, GlyphRotations, SizedMetrics, rotates},
};
use triergon::{Budget, Bytes, WorkBudget};
use triergon_harness_runner::Operation;
use views_worker::{Result, Rows, number, require, view, words};

#[derive(Clone, Copy)]
enum First {
    Lower,
    Upper,
    Advance,
    Extents,
}

pub(crate) fn prepare<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let [size, pair, first] = arguments else {
        return Err("expected font size, alias pair and first lookup".into());
    };
    let size: i32 = number(size)?;
    require((1..=128).contains(&size), "font size out of range")?;
    let (lower, upper) = match *pair {
        "capital" => ('Ə', 'Ә'),
        "small" => ('ə', 'ә'),
        _ => return Err("unknown alias pair".into()),
    };
    let first = match *first {
        "lower" => First::Lower,
        "upper" => First::Upper,
        "advance" => First::Advance,
        "extents" => First::Extents,
        _ => return Err("unknown first lookup".into()),
    };
    view("libass-rotations", move |rows| {
        let budget = Budget::new(16 << 20)?;
        let data = Bytes::copy_from_slice(&budget, input)?;
        let font = Font::new(data, 0, &budget, Limits::default())?;
        let sized = libass::at_size(&font, size * 64)?;
        let mut work = WorkBudget::new(1 << 22);
        let metrics = SizedMetrics::new(sized, &mut work)?;
        let glyph = metrics.nominal_glyph(lower).ok_or("missing font alias")?;
        for code in [0, lower.into(), 0x2f0, 0x2f1, upper.into(), 0x10ffff] {
            rows.row(3, &words![0, code, rotates(code)])?;
        }
        let glyph_word = |glyph: Option<GlyphId>| glyph.map_or(0, |id| u64::from(id.0));
        let upper_glyph = glyph_word(metrics.nominal_glyph(upper));
        rows.row(3, &words![1, glyph.0, upper_glyph])?;

        let rotations = RefCell::new(GlyphRotations::new(&budget));
        let run_face = |key: u8, first: First, rows: &mut Rows<'_>| -> Result {
            let face = FaceRotations::new(&rotations, key);
            let mut work = WorkBudget::new(1 << 22);
            let metrics = SizedMetrics::new(sized, &mut work)?.rotating(&face);
            let nominal = |code: char, rows: &mut Rows<'_>| {
                let found = glyph_word(metrics.nominal_glyph(code));
                rows.row(3, &words![2, u32::from(code), found])
            };
            let advance = |rows: &mut Rows<'_>| -> Result {
                rows.row(3, &words![3, metrics.h_advance(glyph)?])
            };
            let extents = |rows: &mut Rows<'_>| -> Result {
                match metrics.extents(glyph)? {
                    None => rows.row(3, &[4, 0]),
                    Some(e) => {
                        let fields = words![4, 1, e.x_bearing, e.y_bearing, e.width, e.height];
                        rows.row(3, &fields)
                    }
                }
            };
            match first {
                First::Lower => nominal(lower, rows)?,
                First::Upper => nominal(upper, rows)?,
                First::Advance => advance(rows)?,
                First::Extents => extents(rows)?,
            }
            nominal(upper, rows)?;
            nominal(lower, rows)?;
            advance(rows)?;
            extents(rows)?;
            advance(rows)?;
            metrics.finish()?;
            rows.row(3, &[5])
        };
        run_face(0, first, rows)?;
        // A new handle to the same key must keep its earlier decision, and
        // a second key can start with a different one.
        run_face(0, First::Upper, rows)?;
        run_face(1, First::Upper, rows)
    })
}
