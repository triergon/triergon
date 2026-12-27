//! Bidi levels and OpenType shaping at the drawn size.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use std::cell::RefCell;
use std::ops::Range;

use triergon_core::{Budget, BudgetVec, Result, WorkBudget};
use triergon_font::GlyphId;
use triergon_font::compat::libass;
use triergon_raster::{Vector, pixels_26_6, round_ties_even_i32};
use triergon_shape::bidi::{BaseDirection, BidiClass, Level, Resolver, reorder_line};
use triergon_shape::compat::libass::{FaceRotations, GlyphRotations, SizedMetrics};
use triergon_shape::{Buffer, Direction, Face, Language, Plan};

use super::fonts::Library;
use super::items::{Itemised, find_runs, language_code};
use super::plans::{Features, PlanKey, Plans};
use super::text::{Char, Text};
use super::vertical::VerticalFonts;
use super::wrap::Line;
use crate::{Encoding, Info, charge};

#[derive(Clone, Copy, Debug)]
pub(super) struct Shaping<'a> {
    /// The text is shaped and reordered as a whole, each paragraph in the
    /// direction found from its text, rather than run by run from left to
    /// right: for `\fe-1`.
    pub(super) whole_text: bool,
    pub(super) kerning: bool,
    pub(super) language: Option<&'a [u8]>,
}

impl<'a> Shaping<'a> {
    pub(super) fn new(encoding: Encoding, info: &'a Info) -> Self {
        Self {
            whole_text: encoding.charset().is_none(),
            kerning: info.kerning,
            language: info.language(),
        }
    }

    fn base(&self) -> BaseDirection {
        if self.whole_text {
            BaseDirection::Auto
        } else {
            BaseDirection::LeftToRight
        }
    }
}

/// One glyph of a cluster, in drawn-size 26.6 units scaled by its
/// character's scale.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ShapedGlyph {
    pub(super) id: GlyphId,
    pub(super) offset: Vector,
    pub(super) advance: Vector,
}

/// One character's glyphs in shaping order.
#[derive(Clone, Debug)]
pub(super) struct Cluster {
    /// Its glyphs in [`Shaped::glyphs`]: always one at least, its own glyph
    /// from the character map when shaping gave it none.
    pub(super) glyphs: Range<usize>,
    /// The sum of the glyphs' advances.
    pub(super) advance: Vector,
    pub(super) face: u16,
    /// Drawings are visible. Characters absorbed by a ligature or hidden
    /// by shaping are excluded.
    pub(super) visible: bool,
}

/// An event's shaped text. The renderer reuses its storage.
#[derive(Debug)]
pub(super) struct Shaped {
    pub(super) clusters: BudgetVec<Cluster>,
    pub(super) glyphs: BudgetVec<ShapedGlyph>,
    pub(super) bidi: Bidi,
}

impl Shaped {
    pub(super) fn new(budget: &Budget) -> Self {
        Self {
            clusters: BudgetVec::new(budget),
            glyphs: BudgetVec::new(budget),
            bidi: Bidi {
                classes: BudgetVec::new(budget),
                levels: BudgetVec::new(budget),
                directions: BudgetVec::new(budget),
            },
        }
    }

    pub(super) fn glyphs(&self, cluster: &Cluster) -> &[ShapedGlyph] {
        &self.glyphs[cluster.glyphs.clone()]
    }
}

#[derive(Debug)]
pub(super) struct Bidi {
    classes: BudgetVec<BidiClass>,
    levels: BudgetVec<Level>,
    directions: BudgetVec<Direction>,
}

/// The characters of context a shaping call reads on either side of its item:
/// the five HarfBuzz reads, as `triergon-shape` keeps them.
const CONTEXT: usize = 5;
/// Work units charged per shaping call beyond its characters: sizing the
/// face and finding the plan.
const RUN_UNITS: usize = 16;

#[derive(Debug)]
pub(super) struct Shaper {
    budget: Budget,
    /// libass's glyph metrics cache for `@` fonts, which it never cuts:
    /// whether each glyph's metrics are rotated, for the renderer's life.
    rotations: RefCell<GlyphRotations<RotationKey>>,
    vertical_fonts: VerticalFonts,
    buffer: Buffer,
    resolver: Resolver,
    plans: Plans,
    text: BudgetVec<char>,
    items: BudgetVec<Itemised>,
    /// The glyphs shaping gave each character of the item being shaped,
    /// then where its cluster's next one goes.
    counts: BudgetVec<usize>,
}

/// The font description, face and size of a cached glyph rotation.
type RotationKey = (u32, u32, u64);

/// Whether a code point affects the shaping of its neighbours across runs:
/// ZWNJ and ZWJ.
const fn is_shaping_control(symbol: u32) -> bool {
    matches!(symbol, 0x200c | 0x200d)
}

/// A code point as a `char`, U+FFFD for what is not a scalar value, as
/// HarfBuzz reads UTF-32.
fn scalar(symbol: u32) -> char {
    char::from_u32(symbol).unwrap_or('\u{fffd}')
}

impl Shaper {
    pub(super) fn new(budget: &Budget) -> Self {
        Self {
            budget: budget.clone(),
            rotations: RefCell::new(GlyphRotations::new(budget)),
            vertical_fonts: VerticalFonts::new(budget),
            buffer: Buffer::new(budget),
            resolver: Resolver::new(budget),
            plans: Plans::new(budget),
            text: BudgetVec::new(budget),
            items: BudgetVec::new(budget),
            counts: BudgetVec::new(budget),
        }
    }

    /// Shapes `text` into `out`: its clusters, and the bidi levels its lines
    /// are later reordered by.
    pub(super) fn shape(
        &mut self,
        text: &Text,
        library: &mut Library,
        shaping: &Shaping<'_>,
        work: &mut WorkBudget,
        out: &mut Shaped,
    ) -> Result<()> {
        find_runs(text, library, shaping.whole_text, work, &mut self.items)?;
        self.text.clear();
        self.text.try_reserve_exact(text.chars().len())?;
        for c in text.chars() {
            self.text.try_push(scalar(c.symbol)).map_err(|e| e.error)?;
        }
        self.resolve_levels(text, shaping, &mut out.bidi)?;
        out.clusters.clear();
        out.glyphs.clear();
        out.clusters.try_reserve_exact(text.chars().len())?;
        let chars = text.chars();
        let mut i = 0;
        while i < chars.len() {
            if chars[i].drawing.is_some() {
                // A drawing is drawn as itself: one glyph, sized by its outline.
                out.glyphs
                    .try_push(ShapedGlyph::default())
                    .map_err(|e| e.error)?;
                let cluster = Cluster {
                    glyphs: out.glyphs.len() - 1..out.glyphs.len(),
                    advance: Vector::default(),
                    face: self.items[i].face,
                    visible: true,
                };
                out.clusters.try_push(cluster).map_err(|e| e.error)?;
                i += 1;
                continue;
            }
            let item = self.item(chars, &out.bidi.levels, i);
            let direction = out.bidi.levels[i].direction();
            let base = self.shape_item(text, library, shaping, item.clone(), direction, work)?;
            self.push_clusters(text, item.clone(), base, out)?;
            i = item.end;
        }
        super::fit(&mut out.bidi.classes)?;
        super::fit(&mut out.bidi.levels)?;
        super::fit(&mut out.bidi.directions)?;
        super::fit(&mut out.clusters)?;
        super::fit(&mut out.glyphs)?;
        super::fit(&mut self.text)?;
        super::fit(&mut self.items)?;
        super::fit(&mut self.counts)
    }

    /// The bidi classes, and the levels resolved one paragraph at a time;
    /// without whole-text layout, each style run and each letter-spaced
    /// character is a paragraph.
    fn resolve_levels(
        &mut self,
        text: &Text,
        shaping: &Shaping<'_>,
        bidi: &mut Bidi,
    ) -> Result<()> {
        let len = self.text.len();
        bidi.classes.clear();
        bidi.levels.clear();
        bidi.directions.clear();
        bidi.classes.try_reserve_exact(len)?;
        bidi.levels.try_reserve_exact(len)?;
        for &c in self.text.as_slice() {
            bidi.classes
                .try_push(BidiClass::of(c))
                .map_err(|e| e.error)?;
            bidi.levels
                .try_push(Level::default())
                .map_err(|e| e.error)?;
        }
        let chars = text.chars();
        let mut start = 0;
        for i in 0..len {
            let ends = i == len - 1
                || bidi.classes[i] == BidiClass::B
                || (!shaping.whole_text
                    && (chars[i + 1].starts_run || text.style(&chars[i]).spacing != 0.0));
            if ends {
                let direction = self.resolver.resolve(
                    &bidi.classes[start..=i],
                    None,
                    shaping.base(),
                    &mut bidi.levels.as_mut_slice()[start..=i],
                )?;
                if shaping.whole_text {
                    bidi.directions.try_push(direction).map_err(|e| e.error)?;
                }
                start = i + 1;
            }
        }
        Ok(())
    }

    /// The item starting at character `start`: the characters after it of
    /// its shape run and bidi level, up to a drawing.
    fn item(&self, chars: &[Char], levels: &[Level], start: usize) -> Range<usize> {
        let (run, level) = (self.items[start].run, levels[start]);
        let mut end = start + 1;
        while end < chars.len() && self.items[end].run == run && levels[end] == level {
            end += 1;
        }
        start..end
    }

    /// Shapes the characters of `item` into the buffer, reading the context
    /// libass hands HarfBuzz around it; the index in the text of the
    /// buffer's character 0.
    fn shape_item(
        &mut self,
        text: &Text,
        library: &Library,
        shaping: &Shaping<'_>,
        item: Range<usize>,
        direction: Direction,
        work: &mut WorkBudget,
    ) -> Result<usize> {
        let chars = text.chars();
        let len = chars.len();
        let first = &chars[item.start];
        let font = library.get(first.font);
        let itemised = self.items[item.start];
        let face_font = &font.faces()[usize::from(itemised.face)];
        let script = itemised.script;
        let language = language_code(shaping.language, script);
        let desc = font.description();
        let features = Features {
            vertical: desc.vertical,
            kerning: shaping.kerning,
            ligatures: text.style(first).spacing == 0.0,
        };
        let context = if shaping.whole_text {
            0..len
        } else {
            let joins = |at: usize| !chars[at].starts_run;
            let lead = usize::from(
                item.start > 0
                    && joins(item.start)
                    && is_shaping_control(chars[item.start - 1].symbol),
            );
            let trail = usize::from(
                item.end < len && joins(item.end) && is_shaping_control(chars[item.end].symbol),
            );
            item.start - lead..item.end + trail
        };
        // A call shapes the item and reads at most `CONTEXT` characters of
        // the context on either side (HarfBuzz's buffer context), however
        // much of the text is handed to it.
        let read = item.len()
            + (item.start - context.start).min(CONTEXT)
            + (context.end - item.end).min(CONTEXT);
        charge(work, read.saturating_add(RUN_UNITS))?;
        // The run's glyphs share the size their outlines load at, and the
        // face reads them through the charmap it has selected.
        let sized = libass::at_size(&face_font.font, pixels_26_6(text.style(first).size))?;
        let rotations = if desc.vertical {
            let id = self
                .vertical_fonts
                .id(desc.family, desc.weight, desc.slant, work)?;
            let size = text.style(first).size.to_bits();
            Some(FaceRotations::new(
                &self.rotations,
                (id, face_font.uid, size),
            ))
        } else {
            None
        };
        let mut metrics = SizedMetrics::with_charmap(sized, face_font.charmap(), work)?;
        if let Some(rotations) = &rotations {
            metrics = metrics.rotating(rotations);
        }
        let shaper_face = Face::new(&face_font.font);
        let key = PlanKey {
            face: face_font.uid,
            direction,
            script,
            language,
            features,
        };
        let plan = self.plans.get_or_build(key, || {
            Plan::new(
                &shaper_face,
                direction,
                script,
                &Language::new(language),
                &features.plan(),
                &self.budget,
            )
        })?;
        let base = context.start;
        triergon_shape::shape(
            &shaper_face,
            &metrics,
            plan,
            &self.text[context],
            item.start - base..item.end - base,
            &mut self.buffer,
        )?;
        Ok(base)
    }

    /// The clusters of `item`'s characters from the shaped buffer, whose
    /// character 0 is the text's `base`: each character's glyphs in the
    /// order shaping gave them, or its own glyph when it gave none.
    fn push_clusters(
        &mut self,
        text: &Text,
        item: Range<usize>,
        base: usize,
        out: &mut Shaped,
    ) -> Result<()> {
        let counts = &mut self.counts;
        counts.clear();
        counts.try_resize(item.len(), 0)?;
        let in_item = |cluster: u32| {
            (base + cluster as usize)
                .checked_sub(item.start)
                .filter(|&k| k < item.len())
        };
        for (glyph, _) in self.buffer.glyphs() {
            if let Some(k) = in_item(glyph.cluster) {
                counts[k] += 1;
            }
        }
        // Each character's cluster starts where the last ended; `counts`
        // then holds where its next glyph goes.
        let first = out.glyphs.len();
        let total: usize = counts.iter().map(|&n| n.max(1)).sum();
        // The event's glyphs grow item by item, geometrically, so the copies
        // stay linear in them.
        out.glyphs.try_reserve(total)?;
        let needed = first + total;
        out.glyphs.try_resize(needed, ShapedGlyph::default())?;
        let mut at = first;
        for (k, count) in counts.as_mut_slice().iter_mut().enumerate() {
            let itemised = self.items[item.start + k];
            let len = (*count).max(1);
            out.glyphs[at] = ShapedGlyph {
                id: itemised.glyph,
                ..ShapedGlyph::default()
            };
            out.clusters
                .try_push(Cluster {
                    glyphs: at..at + len,
                    advance: Vector::default(),
                    face: itemised.face,
                    visible: *count > 0,
                })
                .map_err(|e| e.error)?;
            *count = at;
            at += len;
        }
        for (shaped, position) in self.buffer.glyphs() {
            let Some(k) = in_item(shaped.cluster) else {
                continue;
            };
            let [sx, sy] = text.style(&text.chars()[item.start + k]).scale;
            let glyph = ShapedGlyph {
                id: shaped.id,
                offset: Vector::new(
                    round_ties_even_i32(f64::from(position.x_offset) * sx),
                    round_ties_even_i32(f64::from(-position.y_offset) * sy),
                ),
                advance: Vector::new(
                    round_ties_even_i32(f64::from(position.x_advance) * sx),
                    round_ties_even_i32(f64::from(-position.y_advance) * sy),
                ),
            };
            let cluster = &mut out.clusters[item.start + k];
            cluster.advance.x = cluster.advance.x.wrapping_add(glyph.advance.x);
            cluster.advance.y = cluster.advance.y.wrapping_add(glyph.advance.y);
            out.glyphs[counts[k]] = glyph;
            counts[k] += 1;
        }
        Ok(())
    }
}

impl Bidi {
    /// The character shown at each position into `order`, each line
    /// reordered on its own and, without whole-text layout, each run and
    /// letter-spaced character within it; `starts_run` tells where runs
    /// start once lines are trimmed. The levels are reordered in `levels`, a
    /// copy.
    pub(super) fn visual_order(
        &self,
        text: &Text,
        lines: &[Line],
        starts_run: impl Fn(usize) -> bool,
        shaping: &Shaping<'_>,
        levels: &mut BudgetVec<Level>,
        order: &mut BudgetVec<u32>,
    ) -> Result<()> {
        let chars = text.chars();
        levels.clear();
        levels.try_extend_from_slice(&self.levels)?;
        order.clear();
        // An event holds fewer characters than `u32` counts: each is
        // charged to the budget as many bytes.
        order.try_extend_with(chars.len(), |i| i as u32)?;
        let mut paragraph = 0;
        for line in lines {
            let mut start = line.chars.start;
            for i in line.chars.clone() {
                let class = self.classes[i];
                let ends = i + 1 == line.chars.end
                    || class == BidiClass::B
                    || (!shaping.whole_text
                        && (starts_run(i + 1) || text.style(&chars[i]).spacing != 0.0));
                if !ends {
                    continue;
                }
                let direction = if shaping.whole_text {
                    self.directions
                        .get(paragraph)
                        .copied()
                        .unwrap_or(Direction::LeftToRight)
                } else {
                    Direction::LeftToRight
                };
                reorder_line(
                    &self.classes[start..=i],
                    direction,
                    &mut levels.as_mut_slice()[start..=i],
                    &mut order.as_mut_slice()[start..=i],
                )?;
                start = i + 1;
                if shaping.whole_text && class == BidiClass::B {
                    paragraph += 1;
                }
            }
        }
        Ok(())
    }
}
