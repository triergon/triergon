//! HarfBuzz's built-in font functions over fonts built in memory.

#[path = "../../font/tests/support/mod.rs"]
mod support;

use triergon_core::{Error, WorkBudget};
use triergon_font::{Font, GlyphId, Limits};
use triergon_shape::{Metrics, OtMetrics, Scale};

#[test]
fn the_charstrings_run_for_extents_spend_the_callers_work() {
    let (budget, bytes) = support::bytes(&support::font(b"OTTO", &support::cff_tables()));
    let font = Font::new(bytes, 0, &budget, Limits::default()).unwrap();
    let scale = Scale::units(font.units_per_em());
    let glyph = GlyphId(1);

    let mut work = WorkBudget::new(1 << 20);
    let extents = OtMetrics::new(&font, scale, &mut work).extents(glyph);
    assert!(matches!(extents, Ok(Some(_))));
    let spent = work.spent();
    assert!(spent > 0);

    // Work for one reading of the glyph is not work for two.
    let mut work = WorkBudget::new(spent);
    let metrics = OtMetrics::new(&font, scale, &mut work);
    assert_eq!(metrics.extents(glyph), extents);
    assert!(matches!(metrics.extents(glyph), Err(Error::Policy(_))));
}
