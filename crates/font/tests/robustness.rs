//! Mutated fonts must produce errors, never panics or unbounded work. The real
//! corpus is mutated through the font worker by `cargo xtask fuzz --contract`.

mod support;

use support::{
    Rng, bytes, cff_tables, cff2_tables, collection, exercise, font, instructed_tables, mutate,
    truetype_tables,
};
use triergon_core::WorkBudget;
use triergon_font::compat::libass::at_size;
use triergon_font::{Font, GlyphId, Limits, Load, Outline};

#[test]
fn mutated_fonts_never_panic() {
    let seeds = [
        font(
            b"\0\x01\0\0",
            &truetype_tables(400, 0, "Test Sans", "Regular"),
        ),
        font(b"\0\x01\0\0", &instructed_tables()),
        font(b"OTTO", &cff_tables()),
        font(b"OTTO", &cff2_tables()),
        collection(&[
            (
                b"\0\x01\0\0",
                truetype_tables(700, 0x20, "Test Sans", "Bold"),
            ),
            (b"OTTO", cff_tables()),
        ]),
    ];
    let limits = Limits {
        work: 1 << 16,
        ..Limits::default()
    };
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for seed in &seeds {
        // Each seed loads whole, so that mutations reach past its headers.
        let (budget, data) = bytes(seed);
        let face = Font::new(data, 0, &budget, Limits::default()).unwrap();
        let mut outline = Outline::new(&budget);
        let mut work = WorkBudget::new(Limits::default().work);
        let sized = at_size(&face, 16 * 64).unwrap();
        for glyph in (1..face.glyph_count()).map(GlyphId) {
            let loaded = sized.load(glyph, Load::Default, &mut outline, &mut work);
            assert!(loaded.is_ok(), "{loaded:?}");
        }
        exercise(seed, limits);
        for round in 0..3000 {
            let mut data = seed.clone();
            mutate(&mut data, &mut rng, round);
            if round % 3 == 0 {
                mutate(&mut data, &mut rng, round + 1);
            }
            exercise(&data, limits);
        }
    }
}
