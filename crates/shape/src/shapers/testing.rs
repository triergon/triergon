//! A font and buffer for testing shaper steps in isolation.

use super::syllabic::Machine;
use crate::buffer::{Buffer, ShaperProps, UnicodeProps};
use crate::metrics::{Extents, Metrics, Scale, Scaled};
use crate::ot::apply::{Apply, Stage};
use crate::ot::gdef::Gdef;
use crate::ot::layout::LayoutTable;
use crate::tag::Direction;
use crate::unicode::GeneralCategory;
use triergon_core::{Budget, Result};
use triergon_font::GlyphId;

/// Maps the listed characters, each to a glyph of its own with the given advance.
#[derive(Debug)]
pub(crate) struct TestFont(pub(crate) &'static [(u32, i32)]);

impl TestFont {
    fn index(&self, c: u32) -> Option<usize> {
        self.0.iter().position(|&(u, _)| u == c)
    }
}

impl Metrics for TestFont {
    fn scale(&self) -> Scale {
        Scale::units(1000)
    }

    fn nominal_glyph(&self, c: char) -> Option<GlyphId> {
        self.index(u32::from(c))
            .and_then(|i| u16::try_from(i + 1).ok())
            .map(GlyphId)
    }

    fn variation_glyph(&self, _c: char, _selector: char) -> Option<GlyphId> {
        None
    }

    fn h_advance(&self, glyph: GlyphId) -> Result<i32> {
        Ok(usize::from(glyph.0)
            .checked_sub(1)
            .and_then(|g| self.0.get(g))
            .map_or(0, |&(_, advance)| advance))
    }

    fn extents(&self, _glyph: GlyphId) -> Result<Option<Extents>> {
        Ok(None)
    }
}

pub(crate) fn scaled(font: &TestFont) -> Scaled<'_> {
    Scaled::new(font, 1000)
}

/// A buffer holding `text` as one item.
pub(crate) fn text_buffer(budget: &Budget, text: &[u32]) -> Buffer {
    let chars: Vec<char> = text.iter().filter_map(|&c| char::from_u32(c)).collect();
    let mut buffer = Buffer::new(budget);
    buffer
        .load(&chars, 0..chars.len())
        .expect("test text loads");
    buffer
}

/// The work `step` charges on `buffer` in a substitution pass at its first
/// glyph.
pub(crate) fn charged<'a>(
    buffer: &mut Buffer,
    step: impl FnOnce(&mut Apply<'a, '_>) -> Result<()>,
) -> u64 {
    buffer.clear_output();
    let before = buffer.work().remaining();
    let table = LayoutTable::new(Stage::Substitute, None);
    let (gdef, font) = (Gdef::default(), TestFont(&[]));
    let font = scaled(&font);
    let direction = Direction::LeftToRight;
    let mut ctx = Apply::new(Stage::Substitute, table, &gdef, buffer, &font, direction);
    step(&mut ctx).expect("work for the step");
    before - buffer.work().remaining()
}

/// The letters A, B, C and so on, each with the shaper values `props` gives it.
pub(super) fn shaped_letters(
    budget: &Budget,
    props: impl ExactSizeIterator<Item = ShaperProps>,
) -> Buffer {
    let text: Vec<u32> = (0x41..).take(props.len()).collect();
    let mut buffer = text_buffer(budget, &text);
    for (info, props) in buffer.infos_mut().iter_mut().zip(props) {
        info.shaper = props;
    }
    buffer
}

/// Nonspacing marks, each with its modified combining class.
pub(super) fn marks(budget: &Budget, marks: &[(u32, u8)]) -> Buffer {
    let text: Vec<u32> = marks.iter().map(|&(mark, _)| mark).collect();
    let mut buffer = text_buffer(budget, &text);
    for (info, &(_, class)) in buffer.infos_mut().iter_mut().zip(marks) {
        info.unicode = UnicodeProps::new(GeneralCategory::NonSpacingMark);
        info.set_combining_class(class);
    }
    buffer
}

/// The buffer's characters as text.
pub(super) fn letters(buffer: &Buffer) -> String {
    let char = |glyph| char::from_u32(glyph).expect("a character");
    buffer.infos().iter().map(|info| char(info.glyph)).collect()
}

/// The characters (or glyphs) and clusters of the buffer.
pub(super) fn contents(buffer: &Buffer) -> Vec<(u32, u32)> {
    buffer
        .infos()
        .iter()
        .map(|i| (i.glyph, i.cluster))
        .collect()
}

pub(super) fn syllables<C: Copy, S: Copy>(
    machine: &Machine,
    mut text: &[C],
    code: impl Fn(C) -> u8,
    kinds: &[S],
) -> Vec<(usize, S)> {
    let mut out = Vec::new();
    while !text.is_empty() {
        let found = machine.longest(text.iter().copied().map(&code));
        let (len, kind) = found.expect("every category matches a rule");
        out.push((len, kinds[usize::from(kind)]));
        text = &text[len..];
    }
    out
}
