//! Font measurement worker: every face of a font file read through triergon-font,
//! in the order of `harness/reference_font.h`. Reading the file, printing and process
//! startup are outside the timed loop.
#![deny(unsafe_code)]
#![cfg_attr(not(test), no_main)]

mod record;
mod store;

use record::{Dump, Kind, Sink, Style};
use std::error::Error;
use std::io::{self, BufWriter, Write};
use std::process::ExitCode;
use triergon_core::{Budget, Bytes, WorkBudget};
use triergon_font::compat::libass::{self, Synthesis};
use triergon_font::{Font, GlyphId, Limits, Load, NameRecord, Outline, OutlineFormat, SizedFont};
use triergon_harness_runner::{Invocation, Mode as RunMode, Totals, measure};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const MAX_INPUT: u64 = 64 << 20;
const USAGE: &str = "usage: font-worker OPERATION-fold FILE [MODE HEIGHT]
       | OPERATION-bench FILE ITERATIONS [MODE HEIGHT]
       | OPERATION-memory FILE [MODE HEIGHT] | OPERATION-dump FILE [MODE HEIGHT]
  OPERATION is font (no MODE or HEIGHT) or font-sized, with MODE outlines, advances,
  vertical or default and HEIGHT in 26.6 pixels, or several heights separated by
  commas, requested in turn";

/// The most heights one operation requests in turn.
const MAX_HEIGHTS: usize = 64;

/// What one operation reads from every face.
enum Operation {
    /// Face data and unscaled outlines.
    Faces,
    /// What a face reads at each of the heights, requested in turn on the same
    /// face as libass resizes one.
    Sized(Mode, Vec<i32>),
}

/// What a `font-sized` operation reads at a size.
#[derive(Clone, Copy)]
enum Mode {
    /// What libass obtains with hinting off: size metrics, kerning, and every
    /// glyph's unhinted outline and advance with its synthetic styles, each
    /// outline with its orientation.
    Outlines,
    /// The default-load (hinted) advance of every glyph.
    Advances,
    /// The vertical advances of every glyph, unhinted and of the default load.
    Vertical,
    /// The default-load metrics and outline of every glyph.
    Default,
}

impl Operation {
    const fn name(&self) -> &'static str {
        match self {
            Self::Faces => "font-outlines",
            Self::Sized(Mode::Outlines, _) => "font-sized-outlines",
            Self::Sized(Mode::Advances, _) => "font-sized-advances",
            Self::Sized(Mode::Vertical, _) => "font-sized-vertical",
            Self::Sized(Mode::Default, _) => "font-sized-default",
        }
    }
}

/// The ASCII form of a family or style name.
fn ascii(record: NameRecord<'_>) -> String {
    record.ascii().collect()
}

/// The PostScript form of a name, absent when nothing of it remains.
fn postscript(record: NameRecord<'_>) -> Option<String> {
    let text: String = record.postscript().collect();
    (!text.is_empty()).then_some(text)
}

/// One operation: parse every face of `file` and read what `operation` covers.
fn read(file: &Bytes, budget: &Budget, operation: &Operation, sink: &mut impl Sink) -> Result<()> {
    let faces = Font::face_count(file.as_ref())?;
    for index in 0..faces {
        let Ok(font) = Font::new(file.clone(), index, budget, Limits::default()) else {
            sink.rejected(Kind::FACE_ERROR, &[index.into()])?;
            continue;
        };
        let Operation::Sized(mode, heights) = operation else {
            face(&font, &mut Outline::new(budget), sink)?;
            continue;
        };
        sink.line(Kind::SIZED_FACE, &[index.into()])?;
        for &height in heights {
            if heights.len() > 1 {
                sink.line(Kind::REQUEST, &[height.into()])?;
            }
            let Ok(sized) = libass::at_size(&font, height) else {
                sink.rejected(Kind::SIZE_ERROR, &[height.into()])?;
                continue;
            };
            let measured = match mode {
                Mode::Outlines => {
                    scaled(&font, &sized, height, budget, sink)?;
                    continue;
                }
                Mode::Advances => hinted(&font, &sized, sink),
                Mode::Vertical => vertical(&font, &sized, &mut Outline::new(budget), sink),
                Mode::Default => default(&font, &sized, &mut Outline::new(budget), sink),
            };
            measured.map_err(|e| format!("face {index} at {height}: {e}"))?;
        }
    }
    Ok(())
}

fn face(font: &Font, outline: &mut Outline, sink: &mut impl Sink) -> io::Result<()> {
    let metrics = font.vertical_metrics();
    let style = font.style();
    let face = [
        font.index().into(),
        font.glyph_count().into(),
        font.units_per_em().into(),
        metrics.ascender.into(),
        metrics.descender.into(),
        metrics.height.into(),
        // Read as a signed 16-bit value, as the reference worker folds it.
        font.horizontal_header().advance_max.cast_signed().into(),
        style.bold.into(),
        style.italic.into(),
    ];
    sink.line(Kind::FACE, &face)?;
    for (kind, name) in [
        (Kind::FAMILY, font.family_name().map(ascii)),
        (Kind::STYLE_NAME, font.style_name().map(ascii)),
        (
            Kind::POSTSCRIPT,
            font.postscript_name().and_then(postscript),
        ),
    ] {
        sink.begin(kind, &[])?;
        sink.text(name.as_deref())?;
        sink.end()?;
    }
    let weight = font.os2().map_or(0, |o| o.weight_class);
    sink.line(Kind::WEIGHT, &[weight.into()])?;
    for name in font.names() {
        let (platform, id) = (name.platform.id(), name.name_id.id());
        let keys = [platform, name.encoding_id, name.language.0, id].map(i64::from);
        sink.begin(Kind::NAME, &keys)?;
        sink.bytes(name.bytes)?;
        sink.end()?;
    }
    for charmap in font.charmaps() {
        sink.begin(Kind::CHARMAP, &[])?;
        sink.charmap(Some(charmap))?;
        sink.end()?;
        for mapping in charmap.mappings() {
            let Ok((code, glyph)) = mapping else {
                sink.rejected(Kind::MAP_ERROR, &[])?;
                break;
            };
            sink.line(Kind::MAP, &[code.into(), glyph.0.into()])?;
        }
    }
    sink.begin(Kind::TEXT_CHARMAP, &[])?;
    sink.charmap(libass::text_charmap(font))?;
    sink.end()?;
    kerning(font, |left, right| font.kerning(left, right), sink)?;
    for glyph in font.glyphs() {
        // The `hmtx` advance, -1 when it cannot be read.
        let advance = font.advance(glyph).map_or(-1, i64::from);
        let index = glyph.0.into();
        let Ok(loaded) = font.outline_into(glyph, outline) else {
            sink.rejected(Kind::GLYPH_ERROR, &[index])?;
            continue;
        };
        sink.begin(Kind::GLYPH, &[index, advance, loaded.advance.into()])?;
        sink.outline(outline)?;
        sink.end()?;
    }
    Ok(())
}

/// The nonzero kerning of every pair the `kern` subtables list, once, in glyph
/// order.
fn kerning(
    font: &Font,
    value: impl Fn(GlyphId, GlyphId) -> i32,
    sink: &mut impl Sink,
) -> io::Result<()> {
    let mut pairs: Vec<(GlyphId, GlyphId)> = font.kerning_pairs().collect();
    pairs.sort_unstable();
    pairs.dedup();
    for (left, right) in pairs {
        let value = value(left, right);
        if value != 0 {
            sink.line(Kind::KERN, &[left.0.into(), right.0.into(), value.into()])?;
        }
    }
    Ok(())
}

fn scaled(
    font: &Font,
    sized: &SizedFont<'_>,
    height: i32,
    budget: &Budget,
    sink: &mut impl Sink,
) -> io::Result<()> {
    let metrics = sized.metrics();
    let (ascent, descent) = libass::ascent_descent(sized);
    let (x_scale, y_scale) = libass::harfbuzz_scale(sized);
    let size = [
        height.into(),
        metrics.x_ppem.into(),
        metrics.y_ppem.into(),
        metrics.x_scale,
        metrics.y_scale,
        metrics.ascender,
        metrics.descender,
        metrics.height,
        metrics.max_advance,
        ascent.into(),
        descent.into(),
        x_scale.into(),
        y_scale.into(),
        libass::embolden_strength(sized).into(),
        (font.outline_format() == OutlineFormat::Cff).into(),
    ];
    sink.begin(Kind::SIZE, &size)?;
    sink.band("underline", libass::underline(sized))?;
    sink.band("strikeout", libass::strikeout(sized))?;
    sink.end()?;
    kerning(font, |left, right| sized.kerning(left, right), sink)?;
    let (mut outline, mut styled) = (Outline::new(budget), Outline::new(budget));
    for glyph in font.glyphs() {
        let index = glyph.0.into();
        let Ok(metrics) = sized.outline_into(glyph, &mut outline) else {
            sink.rejected(Kind::GLYPH_ERROR, &[index])?;
            continue;
        };
        sink.begin(Kind::SCALED_GLYPH, &[index, metrics.advance.into()])?;
        sink.oriented(&outline)?;
        sink.end()?;
        for style in Style::ALL {
            let synthesis = Synthesis {
                oblique: !matches!(style, Style::Bold),
                embolden: !matches!(style, Style::Oblique),
            };
            // `synthesize` answers `false` where it refuses to embolden: an
            // outline without an orientation.
            let applied = styled.copy_from(&outline).is_ok()
                && matches!(libass::synthesize(sized, &mut styled, synthesis), Ok(true));
            sink.begin(Kind::styled(style), &[index])?;
            if applied {
                sink.oriented(&styled)?;
            } else {
                sink.error(1)?;
            }
            sink.end()?;
        }
    }
    Ok(())
}

/// What the default load gives for `glyph`, absent where it fails. What the
/// crate cannot give (`Unsupported`) ends the operation with an error naming
/// `what`: it is not a value to compare.
fn supported<T>(loaded: triergon_core::Result<T>, glyph: GlyphId, what: &str) -> Result<Option<T>> {
    match loaded {
        Ok(value) => Ok(Some(value)),
        Err(triergon_core::Error::Unsupported(why)) => {
            Err(format!("glyph {}: {what} unsupported: {why}", glyph.0).into())
        }
        Err(_) => Ok(None),
    }
}

/// The default-load advances.
fn hinted(font: &Font, sized: &SizedFont<'_>, sink: &mut impl Sink) -> Result<()> {
    for glyph in font.glyphs() {
        let advance = supported(sized.default_advance(glyph), glyph, "hinted advance")?;
        sink.begin(Kind::HINTED, &[glyph.0.into()])?;
        match advance {
            Some(advance) => sink.numbers(&[advance.into()])?,
            None => sink.error(1)?,
        }
        sink.count();
        sink.end()?;
    }
    Ok(())
}

/// The vertical advances: of the unhinted load where the glyph's outline
/// loads, and of the default load.
fn vertical(
    font: &Font,
    sized: &SizedFont<'_>,
    outline: &mut Outline,
    sink: &mut impl Sink,
) -> Result<()> {
    for glyph in font.glyphs() {
        let unhinted = sized.outline_into(glyph, outline).ok();
        let hinted = supported(
            sized.default_vertical_advance(glyph),
            glyph,
            "hinted vertical advance",
        )?;
        sink.begin(Kind::VERTICAL, &[glyph.0.into()])?;
        match unhinted {
            Some(m) => {
                let advances = [m.linear_vertical_advance, m.vertical_advance];
                sink.numbers(&advances.map(i64::from))?;
            }
            None => sink.error(2)?,
        }
        match hinted {
            Some(advance) => sink.numbers(&[advance.into()])?,
            None => sink.error(1)?,
        }
        sink.count();
        sink.end()?;
    }
    Ok(())
}

/// The default-load metrics and outlines.
fn default(
    font: &Font,
    sized: &SizedFont<'_>,
    outline: &mut Outline,
    sink: &mut impl Sink,
) -> Result<()> {
    for glyph in font.glyphs() {
        let mut work = WorkBudget::new(Limits::default().work);
        let load = sized.load(glyph, Load::Default, outline, &mut work);
        let loaded = supported(load, glyph, "default load")?;
        sink.begin(Kind::DEFAULT, &[glyph.0.into()])?;
        if let Some(m) = loaded {
            let box_metrics = [m.bearing_x, m.bearing_y, m.width, m.height];
            sink.numbers(&[m.advance, m.vertical_advance].map(i64::from))?;
            sink.numbers(&box_metrics.map(i64::from))?;
            sink.outline(outline)?;
        } else {
            sink.error(1)?;
            sink.count();
        }
        sink.end()?;
    }
    Ok(())
}

/// A height, or several separated by commas.
fn heights(text: &str) -> Result<Vec<i32>> {
    let heights = text
        .split(',')
        .map(str::parse)
        .collect::<std::result::Result<Vec<i32>, _>>()?;
    if heights.len() > MAX_HEIGHTS {
        return Err(USAGE.into());
    }
    Ok(heights)
}

fn parse(args: &[String]) -> Result<(Invocation<'_>, Operation)> {
    let (mode, rest) = args.split_first().ok_or(USAGE)?;
    let (operation, action) = mode.rsplit_once('-').ok_or(USAGE)?;
    let invocation = Invocation::parse_mode(action, rest, Some("dump"), || USAGE)?;
    let arguments = invocation.arguments;
    let operation = match (operation, arguments) {
        ("font", []) => Operation::Faces,
        ("font-sized", [mode, height]) => {
            let mode = match mode.as_str() {
                "outlines" => Mode::Outlines,
                "advances" => Mode::Advances,
                "vertical" => Mode::Vertical,
                "default" => Mode::Default,
                _ => return Err(USAGE.into()),
            };
            Operation::Sized(mode, heights(height)?)
        }
        _ => return Err(USAGE.into()),
    };
    Ok((invocation, operation))
}

fn run(args: &[String]) -> Result<()> {
    if args.first().is_some_and(|mode| mode.starts_with("store-")) {
        return store::run(args);
    }
    let (invocation, operation) = parse(args)?;
    invocation.check_iterations(|| USAGE)?;
    let Invocation {
        mode: action, path, ..
    } = invocation;
    let size = std::fs::metadata(path)?.len();
    if size > MAX_INPUT {
        return Err("input exceeds the font size bound".into());
    }
    let budget = Budget::new(1 << 30)?;
    let file = Bytes::try_from_vec(&budget, std::fs::read(path)?).map_err(|e| e.error)?;
    if action == RunMode::Trace {
        let mut dump = Dump(BufWriter::new(io::stdout().lock()));
        read(&file, &budget, &operation, &mut dump)?;
        return Ok(dump.0.flush()?);
    }
    measure(&invocation, operation.name(), Some(&budget), || {
        let mut work = Totals::default();
        read(std::hint::black_box(&file), &budget, &operation, &mut work)?;
        Ok(work)
    })
}

#[cfg_attr(test, allow(dead_code))]
fn worker_main() -> ExitCode {
    triergon_harness_runner::command(Some("font-worker"), 1, run)
}

/// C's entry point, the one exception to the worker's `deny(unsafe_code)`
/// (`triergon-worker-entry`).
#[cfg(not(test))]
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
extern "C" fn main(
    _argc: std::ffi::c_int,
    _argv: *const *const std::ffi::c_char,
) -> std::ffi::c_int {
    triergon_worker_entry::enter(worker_main)
}
