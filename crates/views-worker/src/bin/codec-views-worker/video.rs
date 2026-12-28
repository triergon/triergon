//! Views of the H.264 and HEVC framers and decoders.

use std::sync::atomic::AtomicBool;

use triergon::framing::avc;
use triergon::framing::compat::nal::AccessUnitSplitter;
use triergon::framing::nal::{self, Codec, RawAccessUnit, RawAnnexBLimits, RawAnnexBReader};
use triergon::{Budget, Error, SourceId, Step, WorkBudget};
use triergon_codec_h264 as h264;
use triergon_codec_hevc as hevc;
use triergon_harness_protocol::{digest::fold_bytes, md5};
use triergon_harness_runner::Operation;
use triergon_pixel::letterbox::{Canvas, Scaler};
use triergon_pixel::{Picture, SampleAspectRatio};
use views_worker::{Result, Rows, Word, input, no_arguments, view, words};

use crate::decoded_output;

pub(super) mod session_clock;

pub(super) fn access_units<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let ["4096" | "whole"] = arguments else {
        return Err("usage: hevc-access-units FILE whole|4096".into());
    };
    view("hevc-access-units", move |rows| {
        for unit in AccessUnitSplitter::new(Codec::Hevc, input) {
            rows.row_as(1, &words![unit.len()], unit, || {
                let mut digest = 0;
                fold_bytes(&mut digest, unit);
                format!("1 {} {digest}", unit.len())
            })?;
        }
        Ok(())
    })
}

/// `video-h264-MODE` and `video-hevc-MODE`: the letterboxed pictures of a stream.
pub(super) fn command(command: &str, arguments: &[&str]) -> Result {
    let (codec, mode) = match command
        .strip_prefix("video-")
        .and_then(|name| name.split_once('-'))
    {
        Some(("h264", mode)) => (Codec::Avc, mode),
        Some(("hevc", mode)) => (Codec::Hevc, mode),
        _ => return Err("expected a video operation".into()),
    };
    decoded_output::serve(mode, arguments, |input, out| {
        let mut scaler = Scaler::default();
        let mut rgba = vec![0; Canvas::default().bytes()];
        let error = decode(input, codec, Feed::Nal, |picture| {
            scaler.letterbox(&picture.view(), &mut rgba)?;
            Ok(out.write(&rgba)?)
        })?;
        error.map_or(Ok(()), |error| Err(error.into()))
    })
}

#[derive(Clone, Copy)]
enum Feed {
    AccessUnit,
    Nal,
    Split,
}

pub(super) fn picture_properties<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let (proof, arguments) = report_refusal(arguments);
    let codec = match arguments {
        ["h264"] => Codec::Avc,
        ["hevc"] => Codec::Hevc,
        _ => return Err("expected h264 or hevc".into()),
    };
    view("picture-properties", move |rows| {
        pictures(input, codec, Feed::AccessUnit, proof, rows, properties)
    })
}

pub(super) fn nal_input<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let (proof, arguments) = report_refusal(arguments);
    let (codec, feed) = match arguments {
        ["h264", "nal"] => (Codec::Avc, Feed::Nal),
        ["h264", "nals-split"] => (Codec::Avc, Feed::Split),
        ["hevc", "nal"] => (Codec::Hevc, Feed::Nal),
        _ => return Err("expected h264|hevc and nal|nals-split".into()),
    };
    view("video-nal-input", move |rows| {
        pictures(input, codec, feed, proof, rows, |picture, _| {
            let mut fields = geometry(picture).to_vec();
            if let Some(pts) = picture.pts {
                fields.extend(words![1, pts]);
            }
            (1, fields)
        })
    })
}

/// Whether the words end with `--report-refusal`, which names an unsupported feature on
/// the result line, and the words before it.
fn report_refusal<'w, 'a>(arguments: &'w [&'a str]) -> (bool, &'w [&'a str]) {
    match arguments {
        [arguments @ .., "--report-refusal"] => (true, arguments),
        _ => (false, arguments),
    }
}

fn geometry(picture: &Picture) -> [u64; 4] {
    words![
        picture.width,
        picture.height,
        picture.bit_depth,
        picture.planes.len()
    ]
}

fn properties(picture: &Picture, codec: Codec) -> (u64, Vec<u64>) {
    let colour = picture.colour;
    let (num, den) = sar(picture.sar);
    let mut fields = geometry(picture).to_vec();
    fields.extend(words![
        num,
        den,
        colour.primaries,
        colour.transfer,
        colour.matrix,
        u64::from(codec == Codec::Hevc) + u64::from(colour.full_range),
        picture.field_coded
    ]);
    (4, fields)
}

/// One row for each decoded picture, its kind and words from `describe` and its payload
/// the digests of its planes. A refusal is a row only when no picture came before it.
fn pictures(
    input: &[u8],
    codec: Codec,
    feed: Feed,
    proof: bool,
    rows: &mut Rows<'_>,
    describe: impl Fn(&Picture, Codec) -> (u64, Vec<u64>),
) -> Result {
    let mut scratch = Vec::new();
    let error = decode(input, codec, feed, |picture| {
        let hashes: [[u8; 16]; 3] = std::array::from_fn(|index| {
            scratch.clear();
            picture.planes[index].write_raw(&mut scratch);
            md5::digest(&scratch)
        });
        let payload = hashes.as_flattened();
        let (kind, mut fields) = describe(&picture, codec);
        fields.push(payload.len() as u64);
        rows.row_with(kind, &fields, payload)
    })?;
    let Some(error) = error else { return Ok(()) };
    // The result line names an unsupported feature, on request; the trace any other error.
    match error {
        Error::Unsupported(detail) if proof => rows.outcome.unsupported = Some(detail),
        Error::Unsupported(_) => {}
        error => rows.reason(error),
    }
    if rows.outcome.packets == 0 {
        rows.row(8, &[])?;
    }
    Ok(())
}

fn units(
    input: &[u8],
    codec: Codec,
    mut receive: impl FnMut(RawAccessUnit) -> Result,
) -> Result<Option<Error>> {
    let caps = input::capabilities(input, false);
    let pool = Budget::new(32 << 20)?;
    let mut reader =
        RawAnnexBReader::new(&pool, codec, SourceId(0), caps, RawAnnexBLimits::default())?;
    let mut work = WorkBudget::new(64 << 10);
    let cancel = AtomicBool::new(false);
    loop {
        match reader.step(&mut work, &cancel) {
            Ok(Step::Ready(unit)) => receive(unit)?,
            Ok(Step::NeedInput(request)) => {
                match input::window(&pool, input, &request, usize::MAX)? {
                    Some(window) => reader.provide_owned(window)?,
                    None => reader.finish(request.source, request.token)?,
                }
            }
            Ok(Step::Yield) => work = WorkBudget::new(64 << 10),
            Ok(Step::End(_)) => return Ok(None),
            Ok(Step::Backpressure(never)) => match never {},
            Err(error @ (Error::Allocation | Error::Backpressure(_))) => return Err(error.into()),
            Err(error) => {
                eprintln!("framing: {error}");
                return Ok(Some(error));
            }
        }
    }
}

fn drain(
    mut receive: impl FnMut() -> Option<Picture>,
    output: &mut impl FnMut(Picture) -> Result,
) -> Result {
    while let Some(picture) = receive() {
        output(picture)?;
    }
    Ok(())
}

fn avc_slice(nal: &nal::NalUnit<nal::AnnexBPrefix>) -> bool {
    const PARTITION_A: u8 = 2;
    matches!(
        nal.facts().header,
        nal::NalHeader::Avc {
            nal_unit_type: avc::SLICE | PARTITION_A | avc::IDR,
            ..
        }
    )
}

fn send_avc_chunks(
    decoder: &mut h264::Decoder,
    input: &[u8],
    unit: &RawAccessUnit,
    ordinal: i64,
    seed: &mut u32,
) -> std::result::Result<(), h264::DecodeError> {
    let mut start = unit.range.start as usize;
    let mut arrived = start;
    let end = unit.range.end as usize;
    let mut nals = unit.nals().iter().peekable();
    let mut pts = Some(ordinal);
    while arrived < end {
        *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        arrived = (arrived + 1 + (*seed as usize >> 16) % 4096).min(end);
        let mut chunk_end = start;
        let mut chunk_pts = None;
        while let Some(nal) = nals.peek() {
            let facts = nal.facts();
            let nal_end =
                facts.payload_offset as usize + facts.payload_length + facts.trailing_zero_bytes;
            if nal_end > arrived {
                break;
            }
            if chunk_pts.is_none() && avc_slice(nal) {
                chunk_pts = pts.take();
            }
            nals.next();
            chunk_end = nal_end;
        }
        if arrived == end {
            chunk_end = end;
        }
        if chunk_end > start {
            decoder.send_nals(&input[start..chunk_end], chunk_pts)?;
            start = chunk_end;
        }
    }
    Ok(())
}

fn record_first_error<E: Into<Error>>(
    first: &mut Option<Error>,
    result: std::result::Result<(), E>,
) {
    if let Err(error) = result
        && first.is_none()
    {
        *first = Some(error.into());
    }
}

fn decode(
    input: &[u8],
    codec: Codec,
    feed: Feed,
    mut output: impl FnMut(Picture) -> Result,
) -> Result<Option<Error>> {
    let mut error = None;
    let mut pts = 0_i64;
    if codec == Codec::Avc {
        let mut decoder = h264::Decoder::new();
        let mut seed = 0x7769_6e64_u32;
        let framing = units(input, codec, |unit| {
            if error.is_some() {
                return Ok(());
            }
            let data = &input[unit.range.start as usize..unit.range.end as usize];
            let result = match feed {
                Feed::AccessUnit => decoder.send(data, Some(pts)),
                Feed::Nal => {
                    let mut timestamp = Some(pts);
                    unit.nals().iter().try_for_each(|nal| {
                        let nal_pts = if avc_slice(nal) {
                            timestamp.take()
                        } else {
                            None
                        };
                        decoder.send_nal(nal.bytes().as_ref(), nal_pts)
                    })
                }
                Feed::Split => send_avc_chunks(&mut decoder, input, &unit, pts, &mut seed),
            };
            error = result.err().map(Into::into);
            pts += 1;
            drain(|| decoder.receive(), &mut output)
        })?;
        error = error.or(framing);
        decoder.flush();
        drain(|| decoder.receive(), &mut output)?;
    } else {
        let mut decoder = hevc::Decoder::new();
        if matches!(feed, Feed::AccessUnit) {
            for unit in AccessUnitSplitter::new(Codec::Hevc, input) {
                record_first_error(&mut error, decoder.send(unit, Some(pts)));
                pts += 1;
                drain(|| decoder.receive(), &mut output)?;
            }
        } else {
            let framing = units(input, codec, |unit| {
                for nal in unit.nals() {
                    record_first_error(
                        &mut error,
                        decoder.send_nal(nal.bytes().as_ref(), Some(pts)),
                    );
                }
                pts += 1;
                drain(|| decoder.receive(), &mut output)
            })?;
            error = error.or(framing);
        }
        decoder.flush();
        drain(|| decoder.receive(), &mut output)?;
    }
    Ok(error)
}

fn sar(sar: Option<SampleAspectRatio>) -> (u64, u64) {
    let Some(sar) = sar else { return (0, 0) };
    let (num, den) = (sar.width.get(), sar.height.get());
    if let Ok(base) = triergon::TimeBase::new(u64::from(num), u64::from(den)) {
        (base.numerator(), base.denominator())
    } else {
        (0, 0)
    }
}

/// Numbered sets of stream facts: a row with the size of the set, then one for each member.
struct Facts<'r, 'o> {
    rows: &'r mut Rows<'o>,
    sets: u64,
}

impl Facts<'_, '_> {
    fn pairs(&mut self, pairs: impl IntoIterator<Item = (impl Word, impl Word)>) -> Result {
        let pairs: Vec<_> = pairs
            .into_iter()
            .map(|(first, second)| (first.word(), second.word()))
            .collect();
        self.rows.row(3, &words![self.sets, pairs.len()])?;
        for (first, second) in pairs {
            self.rows.row(3, &[self.sets, first, second])?;
        }
        self.sets += 1;
        Ok(())
    }

    fn values(&mut self, values: impl IntoIterator<Item = impl Word>) -> Result {
        self.pairs(values.into_iter().map(|value| (value, false)))
    }

    /// A set of its own for each flag.
    fn flags<const N: usize>(&mut self, flags: [bool; N]) -> Result {
        flags.into_iter().try_for_each(|flag| self.values([flag]))
    }
}

pub(super) fn inspect<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    no_arguments(arguments)?;
    view("h264-stream-inspection", move |rows| {
        let features = h264::inspect::inspect(input);
        let mut facts = Facts { rows, sets: 0 };
        facts.values(features.profiles)?;
        facts.values(features.constraint_flags)?;
        facts.values(features.chroma_format_idc)?;
        facts.values(features.bit_depth)?;
        facts.pairs(features.sizes)?;
        facts.values(features.cabac)?;
        facts.values(features.frame_mbs_only)?;
        facts.flags([features.mbaff_sps, features.field_pics, features.mbaff_pics])?;
        facts.values(features.slice_types.into_iter().map(|kind| match kind {
            "B" => 0_u8,
            "I" => 1,
            "P" => 2,
            "SI" => 3,
            "SP" => 4,
            _ => 255,
        }))?;
        facts.flags([
            features.fmo,
            features.redundant_pic_cnt_present,
            features.redundant_slices,
            features.weighted_explicit,
            features.weighted_implicit,
            features.transform_8x8,
            features.scaling_matrices,
        ])?;
        facts.values(features.poc_types)?;
        facts.flags([
            features.constrained_intra_pred,
            features.direct_spatial,
            features.direct_temporal,
            features.ref_list_mods,
        ])?;
        facts.values(features.mmco_ops)?;
        facts.flags([features.long_term_idr, features.multi_slice])?;
        facts.values(features.nal_types)?;
        facts.flags([features.gaps_allowed, features.lossless, features.crop])?;
        facts.values([features.max_slices_per_pic])?;
        facts.pairs(features.bitstream_restriction)?;
        facts.flags([!features.errors.is_empty()])?;
        if rows.tracing() {
            for error in &features.errors {
                eprintln!("{error}");
            }
        }
        Ok(())
    })
}
