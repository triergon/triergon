//! Views of the container and elementary readers.

use triergon::elementary::{self, Kind};
use triergon::ogg::page::{PageHeader, write_page};
use triergon::{Error, Probed, SourceFormat};
use triergon_harness_runner::Operation;
use views_worker::{Result, view, words};

/// Evaluates `$run` with `$Format` as the elementary format called `$name`.
macro_rules! with_format {
    ($name:expr, $Format:ident => $run:expr) => {
        match $name {
            "flac" => with_format!(@ triergon::elementary::Flac, $Format => $run),
            "mp3" => with_format!(@ triergon::elementary::MpegAudio, $Format => $run),
            "aac" => with_format!(@ triergon::elementary::Adts, $Format => $run),
            "ac3" | "eac3" => with_format!(@ triergon::elementary::Ac3, $Format => $run),
            _ => return Err("unknown elementary format".into()),
        }
    };
    (@ $format:ty, $Format:ident => $run:expr) => {{
        type $Format = $format;
        $run
    }};
}

pub(super) mod decode;
pub(super) mod flac_integer;
pub(super) mod metadata;
pub(super) mod metadata_wire;
pub(super) mod packets;
mod tags;

pub(super) fn media_probe<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let [family, length] = arguments else {
        return Err("media-probe takes elementary|container and a prefix length or whole".into());
    };
    let length = match *length {
        "whole" => input.len(),
        length => length
            .parse::<usize>()
            .map_err(|_| "invalid prefix length")?
            .min(input.len()),
    };
    // A whole input is decided with the bytes it has; a shorter prefix may also answer
    // that more bytes are wanted.
    let whole = length == input.len();
    let probe: fn(&[u8], bool) -> [u64; 2] = match *family {
        "elementary" => probe_elementary,
        "container" => probe_container,
        _ => return Err("unknown probe family".into()),
    };
    view("media-probe", move |rows| {
        rows.row(3, &probe(&input[..length], whole))
    })
}

fn probe_elementary(prefix: &[u8], whole: bool) -> [u64; 2] {
    match elementary::probe(prefix) {
        Some(Kind::Flac) => [1, 0],
        Some(Kind::MpegAudio) => [2, 0],
        Some(Kind::Adts) => [3, 0],
        Some(Kind::Ac3) => [4, 0],
        None => [0, u64::from(!whole)],
    }
}

fn probe_container(prefix: &[u8], whole: bool) -> [u64; 2] {
    let probed = if whole {
        triergon::probe_whole(prefix).map_or(Probed::Unrecognised, Probed::Format)
    } else {
        triergon::probe(prefix)
    };
    match probed {
        Probed::Format(SourceFormat::Matroska) => [5, 0],
        Probed::Format(SourceFormat::Isobmff) => [6, 0],
        Probed::Format(SourceFormat::Ogg) => [7, 0],
        Probed::Format(SourceFormat::Ts | SourceFormat::M2ts) => [8, 0],
        Probed::Need(_) => [0, 1],
        // The elementary family reports the elementary formats.
        Probed::Format(_) | Probed::Unrecognised => [0, 0],
    }
}

pub(super) fn elementary_metadata<'a>(
    input: &'a [u8],
    arguments: &[&str],
) -> Result<Operation<'a>> {
    let (format, wire) = match arguments {
        [format] => (*format, false),
        [format, "wire"] => (*format, true),
        _ => return Err("elementary-metadata takes a format and optional wire mode".into()),
    };
    if wire {
        let run = with_format!(format, F => metadata_wire::run::<F>);
        return view("elementary-metadata", move |rows| run(input, rows));
    }
    let run = with_format!(format, F => metadata::elementary::<F>);
    let family = format.to_owned();
    view("elementary-metadata", move |rows| run(input, &family, rows))
}

pub(super) fn ogg_pages<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let ([] | ["wire"]) = arguments else {
        return Err("ogg-pages takes an optional wire mode".into());
    };
    view("ogg-pages", move |rows| {
        let mut input = input;
        let mut rewritten = Vec::new();
        while !input.is_empty() {
            let header = match PageHeader::parse(input) {
                Ok(header) => header,
                Err(error) => return rows.refusal(&[], error),
            };
            let Some(page) = input.get(..header.page_len()) else {
                return rows.refusal(&[], Error::Truncated);
            };
            let lacing = header.lacing(page);
            rewritten.clear();
            write_page(
                header.flags,
                header.granule,
                header.serial,
                header.sequence,
                lacing,
                &page[header.header_len()..],
                &mut rewritten,
            );
            let fields = words![
                page[4],
                header.flags,
                header.granule,
                header.serial,
                header.sequence,
                header.crc,
                header.crc_ok(page),
                lacing.len()
            ];
            rows.row_with(3, &fields, lacing)?;
            rows.row_with(1, &words![rewritten.len()], &rewritten)?;
            input = &input[header.page_len()..];
        }
        Ok(())
    })
}
