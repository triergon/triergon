//! Shaping measurement worker: text shaped with every face of a font file, bidi
//! resolved and Unicode properties read through triergon-shape, in the order of
//! `harness/reference_shape.h`. Reading the file, printing and process startup are
//! outside the timed loop.
#![deny(unsafe_code)]
#![cfg_attr(not(test), no_main)]

mod bidi;
mod fonts;
mod parse;
mod record;
mod unicode;

use bidi::{shape_bidi, shape_simple};
use fonts::{Functions, Settings, shape_extents, shape_text};
use parse::decimal;
use record::Records;
use std::error::Error;
use std::io::{self, BufWriter, Write};
use std::process::ExitCode;
use triergon_core::{Budget, Bytes};
use triergon_harness_runner::records::Dump;
use triergon_harness_runner::{Invocation, Mode as RunMode, Totals, measure};
use triergon_shape::bidi::BaseDirection;
use triergon_shape::{Direction, Script};
use unicode::shape_unicode;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const MAX_INPUT: u64 = 64 << 20;
const USAGE: &str = "usage: shape-worker OPERATION-fold FILE ARGUMENT...
       | OPERATION-bench FILE ITERATIONS ARGUMENT...
       | OPERATION-memory FILE ARGUMENT... | OPERATION-dump FILE ARGUMENT...
  OPERATION: shape (DIRECTION SCRIPT LANGUAGE FEATURES TEXT...),
  shape-libass (SIZE DIRECTION SCRIPT LANGUAGE FEATURES TEXT...), bidi (BASE BRACKETS),
  simple (BASE), unicode or extents";

/// What one operation does with its file.
enum Operation {
    /// Shape every text with every face of the font file.
    Shape(Settings),
    /// Resolve and reorder every line of the text file.
    Bidi(BaseDirection, bool),
    /// libass's simple shaping of every line of the text file.
    Simple(BaseDirection),
    /// The properties of every code point of the file's ranges.
    Unicode,
    /// Every glyph's extents from every face of the font file.
    Extents,
}

impl Operation {
    const fn name(&self) -> &'static str {
        match self {
            Self::Shape(settings) => match settings.functions {
                Functions::OpenType => "shape-text",
                Functions::Libass(_) => "shape-libass",
            },
            Self::Bidi(..) => "shape-bidi",
            Self::Simple(_) => "shape-simple",
            Self::Unicode => "shape-unicode",
            Self::Extents => "shape-extents",
        }
    }
}

fn read(
    file: &Bytes,
    budget: &Budget,
    operation: &Operation,
    sink: &mut impl Records,
) -> Result<()> {
    match operation {
        Operation::Shape(settings) => shape_text(file, budget, settings, sink),
        Operation::Bidi(base, brackets) => {
            shape_bidi(file.as_ref(), budget, *base, *brackets, sink)
        }
        Operation::Simple(base) => shape_simple(file.as_ref(), budget, *base, sink),
        Operation::Unicode => shape_unicode(file.as_ref(), sink),
        Operation::Extents => shape_extents(file, budget, sink),
    }
}

fn parse(args: &[String]) -> Result<(Invocation<'_>, Operation)> {
    let (mode, rest) = args.split_first().ok_or(USAGE)?;
    let (operation, action) = mode.rsplit_once('-').ok_or(USAGE)?;
    let invocation = Invocation::parse_mode(action, rest, Some("dump"), || USAGE)?;
    let arguments = invocation.arguments;
    let operation = match (operation, arguments) {
        ("shape", arguments) => Operation::Shape(shape_settings(Functions::OpenType, arguments)?),
        ("shape-libass", [size, arguments @ ..]) => {
            let height = decimal(size.as_bytes())
                .and_then(|h| i32::try_from(h).ok())
                .filter(|&h| h > 0)
                .ok_or(USAGE)?;
            Operation::Shape(shape_settings(Functions::Libass(height), arguments)?)
        }
        ("bidi", [base, brackets]) if matches!(brackets.as_str(), "0" | "1") => {
            Operation::Bidi(parse::base(base).ok_or(USAGE)?, brackets == "1")
        }
        ("simple", [base]) => Operation::Simple(parse::base(base).ok_or(USAGE)?),
        ("unicode", []) => Operation::Unicode,
        ("extents", []) => Operation::Extents,
        _ => return Err(USAGE.into()),
    };
    Ok((invocation, operation))
}

/// `DIRECTION SCRIPT LANGUAGE FEATURES TEXT...`.
fn shape_settings(functions: Functions, arguments: &[String]) -> Result<Settings> {
    let [direction, script, language, features, texts @ ..] = arguments else {
        return Err(USAGE.into());
    };
    let direction = match direction.as_str() {
        "ltr" => Direction::LeftToRight,
        "rtl" => Direction::RightToLeft,
        _ => return Err(USAGE.into()),
    };
    let script = parse::tag(script.as_bytes()).ok_or(USAGE)?;
    if language.is_empty() {
        return Err(USAGE.into());
    }
    Ok(Settings {
        functions,
        direction,
        script: Script::from_iso15924(script),
        language: language.clone(),
        features: parse::features(features).ok_or(USAGE)?,
        texts: texts.to_vec(),
    })
}

fn run(args: &[String]) -> Result<()> {
    let (invocation, operation) = parse(args)?;
    invocation.check_iterations(|| USAGE)?;
    let Invocation {
        mode: action, path, ..
    } = invocation;
    let size = std::fs::metadata(path)?.len();
    if size > MAX_INPUT {
        return Err("input exceeds the size bound".into());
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
    triergon_harness_runner::command(Some("shape-worker"), 1, run)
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
