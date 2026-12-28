//! Views of the audio codecs' frame headers, features and channel layouts.

use std::fmt::Display;
use std::io::Read;
use std::sync::atomic::AtomicBool;

use triergon::framing::{ac3 as framing, dts, run_build};
use triergon::{
    AnyReader, Blocking, Budget, ContainerReader, Error, MediaKind, PacketInfo, SourceCapabilities,
    SourceFormat, SourceId, Step, WorkBudget, open,
};
use triergon_codec::{AudioFrame, DownmixLevels, SurroundEncoding, native_order, vorbis_order};
use triergon_codec_aac::{AdtsHeader, adts};
use triergon_codec_ac3::{self as ac3, DownmixInfo, DownmixType, FrameInfo, Syntax};
use triergon_harness_protocol::digest::fold_bytes;
use triergon_harness_runner::Operation;
use triergon_session::TrackDecoder;
use views_worker::{Result, Rows, input, no_arguments, view, words};

pub(super) fn adts_sync<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    no_arguments(arguments)?;
    view("adts-sync", move |rows| {
        let mut from = 0;
        while let Some((offset, header)) = adts::find_frame(input, from) {
            from = offset + header.frame_length;
            let packet = &input[offset..from.min(input.len())];
            let fields = words![
                offset,
                header.frame_length,
                header.profile,
                header.frequency_index,
                header.channel_config,
                packet.len()
            ];
            rows.row_as(1, &fields, packet, || {
                let mut digest = 0;
                fold_bytes(&mut digest, packet);
                let [offset, length, profile, rate, channels, size] = fields;
                format!("1 {offset} {length} {profile} {rate} {channels} {size} {digest}")
            })?;
        }
        Ok(())
    })
}

pub(super) fn ac3_header<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    no_arguments(arguments)?;
    view("ac3-frame-header", move |rows| {
        let mut pos = 0;
        while pos < input.len() {
            let rest = &input[pos..];
            if !rest.starts_with(&[0x0b, 0x77]) {
                pos += 1;
                continue;
            }
            let header = match ac3::parse_header(rest) {
                Ok(header) => header,
                Err(error) => return rows.refusal(&words![pos], error),
            };
            let extent = framing::probe_header(rest)
                .map_or(header.frame_bytes, |observed| observed.frame_bytes);
            let fields = words![
                pos,
                header.syntax == Syntax::Eac3,
                header.bsid,
                header.frame_bytes,
                header.sample_rate,
                header.num_blocks,
                header.acmod,
                header.lfeon,
                extent.min(rest.len())
            ];
            rows.row(3, &fields)?;
            pos += extent;
        }
        Ok(())
    })
}

pub(super) fn ac3_features<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    no_arguments(arguments)?;
    view("ac3-features", move |rows| {
        let mut decoder = ac3::Decoder::new();
        let mut frame = AudioFrame::default();
        let mut offset = 0;
        while offset < input.len() {
            let bytes = &input[offset..];
            let header = match ac3::parse_header(bytes) {
                Ok(header) => header,
                Err(error) => return rows.refusal(&words![offset], error),
            };
            let packet = &bytes[..header.frame_bytes.min(bytes.len())];
            frame.clear();
            let f = match decoder.decode(packet, &mut frame) {
                Ok(info) => info.features,
                Err(error) => return rows.refusal(&words![offset], error),
            };
            let fields = words![
                offset,
                f.coupling,
                f.phase_flags,
                f.rematrix,
                f.block_switch,
                f.dither,
                f.delta_ba,
                f.dynrng,
                f.spx,
                f.spx_atten,
                f.aht,
                f.gaq,
                f.tpnp,
                f.frame_expstr,
                f.skip_fields,
                f.ecpl,
                f.overrun
            ];
            rows.row(4, &fields)?;
            offset += packet.len();
        }
        Ok(())
    })
}

pub(super) fn ac3_frame_info<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let ["ac3" | "eac3"] = arguments else {
        return Err("expected ac3 or eac3".into());
    };
    view("ac3-frame-info", move |rows| {
        ac3_layouts(input, rows, frame_info)
    })
}

pub(super) fn layouts<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let run: fn(&[u8], &mut Rows<'_>) -> Result = match arguments {
        ["aac"] => aac_layouts,
        ["ac3" | "eac3"] => |input, rows| ac3_layouts(input, rows, |_, _, _| Ok(())),
        ["dts"] => dts_layouts,
        ["mp1" | "mp2" | "mp3"] => mpeg_audio_layouts,
        ["flac" | "opus" | "vorbis"] => |input, rows| {
            let pool = Budget::new(FILE_POOL_BYTES)?;
            file_layouts(open(input, &pool), rows)
        },
        _ => return Err("unknown audio layout lane".into()),
    };
    view("codec-layouts", move |rows| run(input, rows))
}

const FILE_POOL_BYTES: usize = 256 << 20;

fn aac_layouts(input: &[u8], rows: &mut Rows<'_>) -> Result {
    let mut decoder = triergon_codec_aac::Decoder::new();
    let extent = |rest: &[u8]| Some(AdtsHeader::parse(rest).ok()?.frame_length);
    unit_layouts(input, rows, extent, |unit, frame| {
        decoder.decode(unit, frame)
    })
}

fn dts_layouts(input: &[u8], rows: &mut Rows<'_>) -> Result {
    let mut decoder = triergon_codec_dca::Decoder::new();
    // The standalone extension case exercises the decoder's refusal.
    let extension = input.starts_with(&[0x64, 0x58, 0x20, 0x25]);
    let extent = |rest: &[u8]| {
        if extension {
            Some(rest.len())
        } else {
            Some(dts::probe_core_header(rest).ok()?.frame_bytes)
        }
    };
    unit_layouts(input, rows, extent, |unit, frame| {
        decoder.decode(unit, frame).map(drop)
    })
}

fn unit_layouts<E: Display>(
    input: &[u8],
    rows: &mut Rows<'_>,
    extent: impl Fn(&[u8]) -> Option<usize>,
    mut decode: impl FnMut(&[u8], &mut AudioFrame) -> std::result::Result<(), E>,
) -> Result {
    let mut frame = AudioFrame::default();
    let mut refused = None;
    for unit in units(input, extent) {
        frame.clear();
        match decode(unit, &mut frame) {
            Ok(()) => layout(rows, &frame, None)?,
            Err(error) => {
                refused.get_or_insert(error);
            }
        }
    }
    report_refused(refused, rows)
}

/// Report the first refusal of a stream that gave no layout. The layouts of a stream that
/// gave some stand alone.
fn report_refused(first: Option<impl Display>, rows: &mut Rows<'_>) -> Result {
    match first {
        Some(error) if rows.outcome.packets == 0 => rows.refusal(&[], error),
        _ => Ok(()),
    }
}

fn ac3_layouts(
    input: &[u8],
    rows: &mut Rows<'_>,
    describe: impl Fn(&mut Rows<'_>, &FrameInfo, &[u8]) -> Result,
) -> Result {
    let mut decoder = ac3::Decoder::new();
    let mut frame = AudioFrame::default();
    let mut refused = None;
    for unit in units(input, |rest| ac3::access_unit_len(rest).ok()) {
        frame.clear();
        let decoded = match decoder.decode(unit, &mut frame) {
            Ok(decoded) => decoded,
            Err(error) => {
                refused.get_or_insert(error);
                continue;
            }
        };
        describe(rows, &decoded, unit)?;
        let levels = decoded.downmix.as_ref().map(DownmixInfo::levels);
        layout(rows, &frame, levels)?;
        if let Some(mix) = decoded.downmix {
            downmix(rows, &mix)?;
        }
    }
    report_refused(refused, rows)
}

/// The units of `input` whose length `extent` reads, skipping bytes that start none.
fn units(input: &[u8], extent: impl Fn(&[u8]) -> Option<usize>) -> impl Iterator<Item = &[u8]> {
    let mut rest = input;
    std::iter::from_fn(move || {
        while !rest.is_empty() {
            if let Some(length) = extent(rest) {
                let (unit, tail) = rest.split_at(length.min(rest.len()));
                rest = tail;
                return Some(unit);
            }
            rest = &rest[1..];
        }
        None
    })
}

fn mpeg_audio_layouts(input: &[u8], rows: &mut Rows<'_>) -> Result {
    let pool = Budget::new(FILE_POOL_BYTES)?;
    let capabilities = SourceCapabilities {
        length: None,
        random_access: false,
    };
    let reader = AnyReader::of(SourceFormat::MpegAudio, &pool, SourceId(1), capabilities);
    file_layouts(
        reader.map(|reader| Blocking::sequential(reader, input, &pool)),
        rows,
    )
}

fn file_layouts(
    input: triergon::Result<Blocking<AnyReader, impl Read>>,
    rows: &mut Rows<'_>,
) -> Result {
    let mut input = match input {
        Ok(input) => input,
        Err(error) => return rows.refusal(&[], error),
    };
    let mut frame = AudioFrame::default();
    let mut decoder = None;
    let mut refused = None;
    loop {
        let packet = match input.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(error) => {
                refused.get_or_insert(error);
                break;
            }
        };
        if decoder.is_none() {
            let reader = input.reader();
            let track = (0..reader.track_count())
                .filter_map(|index| reader.track(index))
                .find(|track| track.kind() == MediaKind::Audio)
                .ok_or(Error::Invalid("audio track absent"));
            match track.and_then(|track| Ok((track.id(), TrackDecoder::new(track)?))) {
                Ok(opened) => decoder = Some(opened),
                Err(error) => return rows.refusal(&[], error),
            }
        }
        if let Some((id, codec)) = &mut decoder
            && packet.track() == *id
        {
            frame.clear();
            match codec.decode(&packet, &mut frame) {
                Ok(decoded) => layout(rows, &frame, decoded.downmix)?,
                Err(error) => {
                    refused.get_or_insert(error);
                }
            }
        }
    }
    if let Some((_, decoder)) = &mut decoder {
        frame.clear();
        match decoder.flush(&mut frame) {
            Ok(()) => layout(rows, &frame, None)?,
            Err(error) => {
                refused.get_or_insert(error);
            }
        }
    }
    report_refused(refused, rows)
}

fn frame_info(rows: &mut Rows<'_>, info: &FrameInfo, packet: &[u8]) -> Result {
    let header = framing::probe_header(packet)?;
    let (mode, matrix) = match header.details {
        framing::Ac3FrameDetails::Ac3 {
            bsmod,
            surround_mode,
            ..
        } => (bsmod, u64::from(surround_mode == Some(2))),
        framing::Ac3FrameDetails::Eac3 { .. } => eac3_modes(
            packet
                .get(..header.frame_bytes)
                .ok_or("short E-AC-3 independent syncframe")?,
        )?,
    };
    let service = if mode == 7 && info.acmod > 1 { 8 } else { mode };
    rows.row(
        4,
        &words![
            info.syntax == Syntax::Eac3,
            info.bsid,
            info.acmod,
            info.lfeon,
            info.dialnorm,
            info.sample_rate,
            info.samples,
            info.substreams,
            info.crc_ok,
            info.concealed.is_some(),
            service,
            matrix
        ],
    )
}

fn eac3_modes(unit: &[u8]) -> triergon::Result<(u8, u64)> {
    // The E-AC-3 BSI exposes service and matrix signaling separately from
    // the decoded downmix coefficients.
    let pool = Budget::new(64 << 10)?;
    let mut reader = framing::Ac3FrameReader::new(
        &pool,
        SourceId(0),
        input::capabilities(unit, false),
        framing::Ac3StreamSelection::Eac3Only,
        framing::Ac3FrameLimits {
            maximum_frame_bytes: 4096,
            maximum_frames: 1,
            maximum_input_window: 4096,
        },
    )?;
    let window = input::window(&pool, unit, &reader.request(), unit.len())?;
    reader.provide_owned(window.ok_or(Error::Truncated)?)?;
    let cancel = AtomicBool::new(false);
    let mut work = WorkBudget::new(32 << 10);
    let Step::Ready(frame) = reader.step(&mut work, &cancel)? else {
        return Err(Error::Invalid(
            "E-AC-3 frame was not ready after a full response",
        ));
    };
    let limits = framing::Eac3BsiLimits {
        maximum_bsi_bits: 4096 * 8,
        maximum_frame_bytes: 4096,
    };
    let mut parser = framing::Eac3BsiParser::new(&pool, frame, limits)?;
    let bsi = run_build(|work| parser.step(work, &cancel))?
        .ok_or(Error::Invalid("E-AC-3 parser produced no BSI"))?;
    let facts = bsi.facts();
    let matrix = match (
        facts.surround_mode,
        facts.headphone_mode,
        facts.surround_ex_mode,
    ) {
        (_, Some(2), _) => 6,
        (Some(2), _, _) => 1,
        (_, _, Some(2)) => 5,
        (_, _, Some(3)) => 4,
        _ => 0,
    };
    Ok((facts.bitstream_mode.unwrap_or(0), matrix))
}

fn gain(level: f64) -> u64 {
    (level * 100_000.0).round() as u64
}

fn layout(rows: &mut Rows<'_>, frame: &AudioFrame, levels: Option<DownmixLevels>) -> Result {
    if frame.samples_per_channel == 0 {
        return Ok(());
    }
    let layout = &frame.layout;
    let mask = layout.mask();
    let order = if mask == 0 {
        0
    } else if layout.speakers().windows(2).all(|pair| pair[0] < pair[1]) {
        1
    } else {
        2
    };
    let name = layout.name();
    let mut fields = words![frame.sample_rate, layout.channels(), order, mask].to_vec();
    fields.extend(layout.speakers().iter().map(
        |&speaker| {
            if order == 0 { u64::MAX } else { speaker as u64 }
        },
    ));
    fields.push(name.len() as u64);
    rows.row_with(4, &fields, name.as_bytes())?;

    for coded in [Some(layout.speakers()), vorbis_order(layout.channels())] {
        let mut fields = vec![0];
        if let Some((ordered, permutations)) = coded.and_then(native_order) {
            let planes = &permutations[..ordered.channels()];
            fields = words![planes.len()].to_vec();
            fields.extend(planes.iter().map(|&plane| u64::from(plane)));
        }
        rows.row(3, &fields)?;
    }
    if let Some(levels) = levels {
        let encoding = match levels.encoding {
            SurroundEncoding::None => 0,
            SurroundEncoding::Dolby => 1,
            SurroundEncoding::ProLogicII => 2,
        };
        let [center, surround, lfe] =
            [levels.center, levels.surround, levels.lfe].map(|level| gain(f64::from(level)));
        rows.row(3, &[center, surround, lfe, encoding])?;
    }
    Ok(())
}

fn downmix(rows: &mut Rows<'_>, info: &DownmixInfo) -> Result {
    let mode = match info.preferred_downmix_type {
        DownmixType::Unknown => 0,
        DownmixType::LoRo => 1,
        DownmixType::LtRt => 2,
        DownmixType::DplII => 3,
    };
    let fields = [
        mode,
        gain(info.center_mix_level),
        gain(info.center_mix_level_ltrt),
        gain(info.surround_mix_level),
        gain(info.surround_mix_level_ltrt),
        gain(info.lfe_mix_level),
    ];
    rows.row(3, &fields)
}
