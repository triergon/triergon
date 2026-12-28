//! The operations over the faces of a font file: texts shaped and glyph extents.

use crate::Result;
use crate::parse::item;
use crate::record::{Record, Records};
use triergon_core::{Budget, Bytes, WorkBudget};
use triergon_font::compat::libass;
use triergon_font::{Font, Limits};
use triergon_shape::compat::libass::SizedMetrics;
use triergon_shape::{
    Buffer, Direction, Face, Feature, Language, Metrics, OtMetrics, Plan, Scale, Script,
};

/// The font functions a shape operation shapes with.
#[derive(Clone, Copy)]
pub(crate) enum Functions {
    /// HarfBuzz's own, at units per em.
    OpenType,
    /// libass's, at a 26.6 pixel height.
    Libass(i32),
}

/// The font functions, segment properties and features of a shape operation,
/// and its texts.
pub(crate) struct Settings {
    pub(crate) functions: Functions,
    pub(crate) direction: Direction,
    pub(crate) script: Script,
    pub(crate) language: String,
    pub(crate) features: Vec<Feature>,
    pub(crate) texts: Vec<String>,
}

/// The budget of a face's font functions: the comparison measures answers, not
/// work.
fn unbounded() -> WorkBudget {
    WorkBudget::new(u64::MAX)
}

pub(crate) fn shape_text(
    file: &Bytes,
    budget: &Budget,
    settings: &Settings,
    sink: &mut impl Records,
) -> Result<()> {
    let faces = Font::face_count(file.as_ref()).unwrap_or(0);
    let mut buffer = Buffer::new(budget);
    for index in 0..faces {
        let Ok(font) = Font::new(file.clone(), index, budget, Limits::default()) else {
            sink.record(Record::FaceError(index))?;
            continue;
        };
        let mut work = unbounded();
        match settings.functions {
            Functions::OpenType => {
                sink.record(Record::Face(index))?;
                let scale = Scale::units(font.units_per_em());
                let metrics = OtMetrics::new(&font, scale, &mut work);
                shape_texts(&font, &metrics, budget, settings, &mut buffer, sink)?;
            }
            Functions::Libass(height) => {
                let Ok(metrics) = libass::at_size(&font, height)
                    .and_then(|sized| SizedMetrics::new(sized, &mut work))
                else {
                    sink.record(Record::FaceError(index))?;
                    continue;
                };
                sink.record(Record::Face(index))?;
                shape_texts(&font, &metrics, budget, settings, &mut buffer, sink)?;
            }
        }
    }
    Ok(())
}

/// Every text of the operation shaped as one run with `font` and `metrics`.
fn shape_texts(
    font: &Font,
    metrics: &dyn Metrics,
    budget: &Budget,
    settings: &Settings,
    buffer: &mut Buffer,
    sink: &mut impl Records,
) -> Result<()> {
    let face = Face::new(font);
    let plan = Plan::new(
        &face,
        settings.direction,
        settings.script,
        &Language::new(&settings.language),
        &settings.features,
        budget,
    )
    .ok();
    for (t, argument) in settings.texts.iter().enumerate() {
        let Some((text, item)) = item(argument) else {
            sink.record(Record::TextError(t))?;
            continue;
        };
        let Some(plan) = &plan else {
            sink.record(Record::ShapeError(t))?;
            continue;
        };
        let length = item.len();
        if triergon_shape::shape(&face, metrics, plan, &text, item, buffer).is_err() {
            sink.record(Record::ShapeError(t))?;
            continue;
        }
        sink.record(Record::Text(buffer.len()))?;
        for (glyph, p) in buffer.glyphs() {
            sink.record(Record::Glyph {
                id: glyph.id.0,
                cluster: glyph.cluster,
                x_advance: p.x_advance,
                y_advance: p.y_advance,
                x_offset: p.x_offset,
                y_offset: p.y_offset,
            })?;
        }
        sink.count(buffer.len(), length);
    }
    Ok(())
}

/// Every glyph's extents through [`OtMetrics`] at units per em, the font
/// functions `shape` uses, for every face of the file.
pub(crate) fn shape_extents(file: &Bytes, budget: &Budget, sink: &mut impl Records) -> Result<()> {
    let faces = Font::face_count(file.as_ref()).unwrap_or(0);
    for index in 0..faces {
        let Ok(font) = Font::new(file.clone(), index, budget, Limits::default()) else {
            sink.record(Record::FaceError(index))?;
            continue;
        };
        sink.record(Record::Face(index))?;
        sink.record(Record::Glyphs(font.glyph_count()))?;
        let mut work = unbounded();
        let metrics = OtMetrics::new(&font, Scale::units(font.units_per_em()), &mut work);
        for glyph in font.glyphs() {
            let record = match metrics.extents(glyph) {
                Ok(extents) => Record::Extents {
                    id: glyph.0,
                    extents: extents.map(|e| [e.x_bearing, e.y_bearing, e.width, e.height]),
                },
                Err(_) => Record::ExtentsError(glyph.0),
            };
            sink.record(record)?;
        }
        sink.count(usize::from(font.glyph_count()), 0);
    }
    Ok(())
}
