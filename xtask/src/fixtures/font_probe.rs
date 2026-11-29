//! Fixture writers and dump comparisons for authored font probes.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::process::{Stop, run_text};

const TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) struct Options {
    pub(crate) reference: String,
    pub(crate) candidate: Option<String>,
    pub(crate) record: bool,
    pub(crate) output: PathBuf,
    pub(crate) fonts: Option<PathBuf>,
    pub(crate) probes: Vec<PathBuf>,
}

pub(crate) fn options(
    args: &[String],
    usage: &str,
    output: PathBuf,
    fonts: Option<PathBuf>,
) -> Result<Options, String> {
    let mut o = Options {
        reference: String::new(),
        candidate: None,
        record: false,
        output,
        fonts,
        probes: Vec::new(),
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().cloned().ok_or_else(|| usage.to_owned());
        match arg.as_str() {
            "--reference" => o.reference = value()?,
            "--candidate" => o.candidate = Some(value()?),
            "--output" => o.output = PathBuf::from(value()?),
            "--fonts" if o.fonts.is_some() => o.fonts = Some(PathBuf::from(value()?)),
            "--record" => o.record = true,
            flag if flag.starts_with("--") => return Err(usage.into()),
            path => o.probes.extend(probe_files(Path::new(path))?),
        }
    }
    if o.reference.is_empty() || o.probes.is_empty() {
        return Err(usage.into());
    }
    Ok(o)
}

/// Assemble the probes and compare each worker dump to its reference and record.
pub(crate) fn check<D>(
    options: &Options,
    extension: &str,
    assemble: impl Fn(&str) -> Result<(D, Vec<u8>), String>,
    dump: impl Fn(&str, &Path, &D) -> Result<String, String>,
    compare: impl Fn(&str, &str, &str) -> Vec<String>,
    recorded_reference: impl Fn(&D, &str) -> Result<Option<&'static str>, String>,
) -> Result<(), String> {
    let Options {
        reference: worker,
        candidate,
        record,
        output,
        probes,
        ..
    } = options;
    fs::create_dir_all(output).map_err(|e| format!("{}: {e}", output.display()))?;
    let mut failed = Vec::new();
    for probe in probes {
        let name = probe
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("{}: not a probe name", probe.display()))?;
        let text = fs::read_to_string(probe).map_err(|e| format!("{}: {e}", probe.display()))?;
        let (description, bytes) = assemble(&text).map_err(|e| format!("{name}: {e}"))?;
        let font = output.join(format!("{name}.{extension}"));
        fs::write(&font, bytes).map_err(|e| format!("{}: {e}", font.display()))?;
        let mut reference = dump(worker, &font, &description)?;
        let path = probe.with_extension("dump");
        let mut differences = Vec::new();
        let mut note = "";
        if *record {
            fs::write(&path, &reference).map_err(|e| format!("{}: {e}", path.display()))?;
        } else {
            match fs::read_to_string(&path) {
                Ok(recorded) => {
                    let fallback = if recorded != reference {
                        recorded_reference(&description, worker)?
                    } else {
                        None
                    };
                    if let Some(message) = fallback {
                        note = message;
                        reference = recorded;
                    } else {
                        differences.extend(compare("record", &recorded, &reference));
                    }
                }
                Err(_) => differences.push(format!("no record {}", path.display())),
            }
        }
        if let Some(candidate) = candidate {
            differences.extend(compare(
                "reference",
                &reference,
                &dump(candidate, &font, &description)?,
            ));
        }
        if differences.is_empty() {
            println!("{name}: same{note}");
        } else {
            println!("{name}: differs");
            for line in &differences {
                println!("  {line}");
            }
            failed.push(name.to_owned());
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} probes differ: {}",
            failed.len(),
            failed.join(", ")
        ))
    }
}

/// A probe file, or the `.probe` files of a directory in name order.
fn probe_files(path: &Path) -> Result<Vec<PathBuf>, String> {
    if !path.is_dir() {
        return Ok(vec![path.to_path_buf()]);
    }
    let entries = fs::read_dir(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut files = Vec::new();
    for entry in entries {
        let file = entry.map_err(|e| e.to_string())?.path();
        if file.extension().is_some_and(|e| e == "probe") {
            files.push(file);
        }
    }
    files.sort();
    Ok(files)
}

/// The first line a worker wrote to `stderr`, with the path of the assembled
/// `font` (under the run's output directory) given as its file name, so
/// records compare wherever they were made.
fn first_error(stderr: &str, font: &Path) -> String {
    let line = stderr.lines().next().unwrap_or("").trim();
    match font.file_name() {
        Some(name) => line.replace(&font.display().to_string(), &name.to_string_lossy()),
        None => line.to_owned(),
    }
}

pub(crate) fn run_dump(worker: &str, font: &Path, argv: &[String]) -> Result<String, String> {
    match run_text(argv, TIMEOUT) {
        Ok(done) if done.code == 0 => Ok(done.stdout),
        Ok(done) => Ok(format!(
            "{}exit {} {}\n",
            done.stdout,
            done.code,
            first_error(&done.stderr, font)
        )),
        Err(Stop::Timeout(_)) => Err(format!(
            "{worker}: {} timed out after {TIMEOUT:?}",
            font.display()
        )),
        Err(Stop::Fatal(message)) => Err(format!("{worker}: {message}")),
    }
}

/// The lines in which `actual` differs from `expected`.
pub(crate) fn differences(
    expected_name: &str,
    expected: &str,
    actual: &str,
    extra: impl Fn(&str, &str) -> Option<String>,
) -> Vec<String> {
    let (a, b): (Vec<&str>, Vec<&str>) = (expected.lines().collect(), actual.lines().collect());
    let width = expected_name.len();
    let mut out = Vec::new();
    for i in 0..a.len().max(b.len()) {
        match (a.get(i), b.get(i)) {
            (Some(x), Some(y)) if x == y => {}
            (Some(x), Some(y)) => {
                out.push(format!("{expected_name}: {x}"));
                out.push(format!("{:width$}  {y}", "got"));
                if let Some(extra) = extra(x, y) {
                    out.push(format!("{:width$}  {extra}", ""));
                }
            }
            (Some(x), None) => out.push(format!("missing: {x}")),
            (None, Some(y)) => out.push(format!("extra: {y}")),
            (None, None) => {}
        }
    }
    out
}

/// The font file: the table directory, then each table padded to four bytes,
/// with every checksum and `head`'s checksum adjustment.
pub(crate) fn sfnt(flavor: [u8; 4], mut tables: Vec<([u8; 4], Vec<u8>)>) -> Vec<u8> {
    tables.sort_by_key(|t| t.0);
    let count = tables.len();
    let mut search = 1_usize;
    let mut selector = 0_u16;
    while search * 2 <= count {
        search *= 2;
        selector += 1;
    }
    let mut out = Vec::new();
    out.extend(flavor);
    out.extend((count as u16).to_be_bytes());
    out.extend(((16 * search) as u16).to_be_bytes());
    out.extend(selector.to_be_bytes());
    out.extend(((16 * (count - search)) as u16).to_be_bytes());
    let mut offset = 12 + 16 * count;
    let mut head_at = None;
    for (tag, data) in &tables {
        if tag == b"head" {
            head_at = Some(offset);
        }
        out.extend(tag);
        out.extend(checksum(data).to_be_bytes());
        out.extend((offset as u32).to_be_bytes());
        out.extend((data.len() as u32).to_be_bytes());
        offset += data.len().next_multiple_of(4);
    }
    for (_, data) in &tables {
        out.extend(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    if let Some(at) = head_at {
        let adjustment = 0xB1B0_AFBA_u32.wrapping_sub(checksum(&out));
        out[at + 8..at + 12].copy_from_slice(&adjustment.to_be_bytes());
    }
    out
}

/// The sum of the big-endian 32-bit words of `data`, zero padded.
pub(crate) fn checksum(data: &[u8]) -> u32 {
    data.chunks(4).fold(0_u32, |sum, chunk| {
        let mut word = [0; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

/// The four Windows BMP names for a regular face.
pub(crate) fn name(family: &str) -> Vec<u8> {
    let records: [(u16, String); 4] = [
        (1, family.to_owned()),
        (2, "Regular".into()),
        (4, format!("{family} Regular")),
        (6, format!("{}-Regular", family.replace(' ', ""))),
    ];
    let mut strings = Vec::new();
    let mut t = Vec::new();
    t.extend([0, 0]);
    t.extend((records.len() as u16).to_be_bytes());
    t.extend(((6 + 12 * records.len()) as u16).to_be_bytes());
    for (id, text) in records {
        let utf16: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        t.extend([0, 3, 0, 1, 0x04, 0x09]); // Windows, Unicode BMP, English (US)
        t.extend(id.to_be_bytes());
        t.extend((utf16.len() as u16).to_be_bytes());
        t.extend((strings.len() as u16).to_be_bytes());
        strings.extend(utf16);
    }
    t.extend(strings);
    t
}

/// Version 3.0 of `post`, with underline metrics and no glyph names.
pub(crate) fn post((position, thickness): (i16, i16)) -> Vec<u8> {
    let mut t = vec![0, 3, 0, 0]; // version 3.0: no glyph names
    t.extend([0; 4]); // italicAngle
    t.extend(position.to_be_bytes()); // underlinePosition
    t.extend(thickness.to_be_bytes()); // underlineThickness
    t.extend([0; 20]); // isFixedPitch, memory hints
    t
}

/// Version 0.5 of `maxp`, which carries only the glyph count.
pub(crate) fn short_maxp(glyphs: u16) -> Vec<u8> {
    let mut t = vec![0, 0, 0x50, 0];
    t.extend(glyphs.to_be_bytes());
    t
}
