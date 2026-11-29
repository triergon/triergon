use std::{
    ffi::OsString,
    io::{Read, Write},
    sync::atomic::AtomicBool,
};

use triergon::framing::ac3 as framing;
use triergon::{
    AnyReader, Blocking, Budget, Bytes, ContainerReader, Error, InputWindow, MediaKind, PacketInfo,
    SourceCapabilities, SourceFormat, SourceId, Step, WorkBudget, open, run_build,
};
use triergon_codec::{AudioFrame, DownmixLevels, SurroundEncoding, native_order, vorbis_order};
use triergon_codec_ac3::{self as ac3, DownmixInfo, DownmixType, FrameInfo, Syntax};
use triergon_session::TrackDecoder;

use triergon_codec_aac::{AdtsHeader, adts};
use triergon_harness_protocol::digest::fold_bytes;

use triergon_harness_runner::{Operation, Totals};

pub(super) fn operation<'a>(
    prefix: &str,
    input: &'a [u8],
    arguments: &[OsString],
) -> Result<Operation<'a>, String> {
    match prefix {
        "adts-sync-" if arguments.is_empty() => Ok(adts_sync(input)),
        "ac3-features-" if arguments.is_empty() => Ok(ac3_tools(input)),
        "ac3-header-" if arguments.is_empty() => Ok(ac3_header(input)),
        "ac3-frame-info-" if matches!(arguments, [lane] if lane == "ac3" || lane == "eac3") => {
            Ok(audio_operation(input, Lane::Ac3Info))
        }
        "layouts-" => {
            let [lane] = arguments else {
                return Err("layouts requires a codec lane".into());
            };
            let lane = match lane.to_str() {
                Some("aac") => Lane::Aac,
                Some("ac3" | "eac3") => Lane::Ac3,
                Some("dts") => Lane::Dts,
                Some("mp1" | "mp2" | "mp3") => Lane::File(Some(SourceFormat::MpegAudio)),
                Some("flac" | "opus" | "vorbis") => Lane::File(None),
                _ => return Err("unknown audio layout lane".into()),
            };
            Ok(audio_operation(input, lane))
        }
        _ => Err(format!("usage: {prefix} operation is unavailable")),
    }
}

fn adts_sync(input: &[u8]) -> Operation<'_> {
    Operation {
        name: "adts-sync",
        run: Box::new(move |work, mut trace| {
            let mut from = 0;
            while let Some((offset, header)) = adts::find_frame(input, from) {
                from = offset + header.frame_length;
                let packet = &input[offset..from.min(input.len())];
                let fields = [
                    offset as u64,
                    header.frame_length as u64,
                    u64::from(header.profile),
                    u64::from(header.frequency_index),
                    u64::from(header.channel_config),
                    packet.len() as u64,
                ];
                work.record_custom(&mut trace, 1, &fields, packet, |trace| {
                    let mut digest = 0;
                    fold_bytes(&mut digest, packet);
                    let [offset, length, profile, rate, channels, size] = fields;
                    writeln!(
                        trace,
                        "1 {offset} {length} {profile} {rate} {channels} {size} {digest}"
                    )
                })?;
            }
            Ok(())
        }),
    }
}

fn ac3_header(input: &[u8]) -> Operation<'_> {
    Operation {
        name: "ac3-frame-header",
        run: Box::new(move |work, mut trace| {
            let mut pos = 0;
            while pos < input.len() {
                let rest = &input[pos..];
                if !rest.starts_with(&[0x0b, 0x77]) {
                    pos += 1;
                    continue;
                }
                let header = match ac3::parse_header(rest) {
                    Ok(header) => header,
                    Err(error) => {
                        return views_worker::refusal(work, &mut trace, &[pos as u64], error);
                    }
                };
                let extent = framing::probe_header(rest)
                    .map_or(header.frame_bytes, |observed| observed.frame_bytes);
                let fields = [
                    pos as u64,
                    u64::from(header.syntax == Syntax::Eac3),
                    u64::from(header.bsid),
                    header.frame_bytes as u64,
                    u64::from(header.sample_rate),
                    header.num_blocks as u64,
                    u64::from(header.acmod),
                    u64::from(header.lfeon),
                    extent.min(rest.len()) as u64,
                ];
                work.record_trace(&mut trace, 3, &fields, &[])?;
                pos += extent;
            }
            Ok(())
        }),
    }
}

#[derive(Clone, Copy)]
enum Lane {
    Ac3Info,
    Ac3,
    Aac,
    Dts,
    File(Option<SourceFormat>),
}

fn audio_operation(input: &[u8], lane: Lane) -> Operation<'_> {
    let info = matches!(lane, Lane::Ac3Info);
    Operation {
        name: if info {
            "ac3-frame-info"
        } else {
            "codec-layouts"
        },
        run: Box::new(move |work, mut trace| {
            let mut frame = AudioFrame::default();
            match lane {
                Lane::Ac3 | Lane::Ac3Info => {
                    let mut decoder = ac3::Decoder::new();
                    audio_frames(
                        input,
                        |rest| ac3::access_unit_len(rest).ok(),
                        |packet| {
                            frame.clear();
                            match decoder.decode(packet, &mut frame) {
                                Ok(decoded) => {
                                    if info {
                                        frame_info(work, &mut trace, &decoded, packet)?;
                                    }
                                    layout(
                                        work,
                                        &mut trace,
                                        &frame,
                                        decoded.downmix.as_ref().map(DownmixInfo::levels),
                                    )?;
                                    if let Some(mix) = decoded.downmix {
                                        downmix(work, &mut trace, &mix)?;
                                    }
                                }
                                Err(error) => views_worker::refusal(work, &mut trace, &[], error)?,
                            }
                            Ok(())
                        },
                    )?;
                }
                Lane::Aac => {
                    let mut decoder = triergon_codec_aac::Decoder::new();
                    audio_frames(
                        input,
                        |rest| {
                            AdtsHeader::parse(rest)
                                .ok()
                                .map(|header| header.frame_length)
                        },
                        |packet| {
                            frame.clear();
                            match decoder.decode(packet, &mut frame) {
                                Ok(()) => layout(work, &mut trace, &frame, None),
                                Err(error) => views_worker::refusal(work, &mut trace, &[], error),
                            }
                        },
                    )?;
                }
                Lane::Dts => {
                    let mut decoder = triergon_codec_dca::Decoder::new();
                    let mut decode = |packet: &[u8]| {
                        frame.clear();
                        match decoder.decode(packet, &mut frame) {
                            Ok(()) => layout(work, &mut trace, &frame, None),
                            Err(error) => views_worker::refusal(work, &mut trace, &[], error),
                        }
                    };
                    if input.starts_with(&[0x64, 0x58, 0x20, 0x25]) {
                        // The standalone extension case exercises the decoder's refusal.
                        decode(input)?;
                    } else {
                        audio_frames(input, dts_extent, decode)?;
                    }
                }
                Lane::File(format) => file_layouts(input, format, &mut frame, work, &mut trace)?,
            }
            Ok(())
        }),
    }
}

fn dts_extent(input: &[u8]) -> Option<usize> {
    triergon::framing::dts::probe_core_header(input)
        .ok()
        .map(|header| header.frame_bytes)
}

fn audio_frames(
    input: &[u8],
    extent: impl Fn(&[u8]) -> Option<usize>,
    mut receive: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut rest = input;
    while !rest.is_empty() {
        if let Some(length) = extent(rest) {
            let (packet, tail) = rest.split_at(length.min(rest.len()));
            receive(packet)?;
            rest = tail;
        } else {
            rest = &rest[1..];
        }
    }
    Ok(())
}

fn file_layouts(
    input: &[u8],
    format: Option<SourceFormat>,
    frame: &mut AudioFrame,
    work: &mut Totals,
    trace: &mut Option<&mut dyn Write>,
) -> Result<(), String> {
    let pool = Budget::new(256 << 20).map_err(|error| error.to_string())?;
    if let Some(format) = format {
        let capabilities = SourceCapabilities {
            length: None,
            random_access: false,
        };
        let reader = AnyReader::of(format, &pool, SourceId(1), capabilities)
            .map(|reader| Blocking::sequential(reader, input, &pool));
        read_file_layouts(reader, frame, work, trace)
    } else {
        read_file_layouts(open(input, &pool), frame, work, trace)
    }
}

fn read_file_layouts(
    input: Result<Blocking<AnyReader, impl Read>, Error>,
    frame: &mut AudioFrame,
    work: &mut Totals,
    trace: &mut Option<&mut dyn Write>,
) -> Result<(), String> {
    let mut input = match input {
        Ok(input) => input,
        Err(error) => return views_worker::refusal(work, trace, &[], error),
    };
    let mut decoder = None;
    loop {
        let packet = match input.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(error) => {
                views_worker::refusal(work, trace, &[], error)?;
                break;
            }
        };
        if decoder.is_none() {
            let reader = input.reader();
            let track = (0..reader.track_count())
                .filter_map(|index| reader.track(index))
                .find(|track| track.kind() == MediaKind::Audio);
            let Some(track) = track else {
                return views_worker::refusal(
                    work,
                    trace,
                    &[],
                    Error::Invalid("audio track absent"),
                );
            };
            let codec = match TrackDecoder::new(track) {
                Ok(codec) => codec,
                Err(error) => return views_worker::refusal(work, trace, &[], error),
            };
            decoder = Some((track.id(), codec));
        }
        if let Some((id, codec)) = &mut decoder
            && packet.track() == *id
        {
            frame.clear();
            match codec.decode(&packet, frame) {
                Ok(decoded) => layout(work, trace, frame, decoded.downmix)?,
                Err(error) => views_worker::refusal(work, trace, &[], error)?,
            }
        }
    }
    if let Some((_, decoder)) = &mut decoder {
        frame.clear();
        match decoder.flush(frame) {
            Ok(()) => layout(work, trace, frame, None)?,
            Err(error) => views_worker::refusal(work, trace, &[], error)?,
        }
    }
    Ok(())
}

fn frame_info(
    work: &mut Totals,
    trace: &mut Option<&mut dyn Write>,
    info: &FrameInfo,
    packet: &[u8],
) -> Result<(), String> {
    let header = framing::probe_header(packet).map_err(|error| error.to_string())?;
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
        )
        .map_err(|error| error.to_string())?,
    };
    let service = if mode == 7 && info.acmod > 1 { 8 } else { mode };
    work.record_trace(
        trace,
        4,
        &[
            u64::from(info.syntax == Syntax::Eac3),
            u64::from(info.bsid),
            u64::from(info.acmod),
            u64::from(info.lfeon),
            u64::from(info.dialnorm),
            u64::from(info.sample_rate),
            info.samples as u64,
            info.substreams as u64,
            u64::from(info.crc_ok),
            u64::from(info.concealed.is_some()),
            u64::from(service),
            matrix,
        ],
        &[],
    )
}

fn eac3_modes(input: &[u8]) -> triergon::Result<(u8, u64)> {
    // The E-AC-3 BSI exposes service and matrix signaling separately from
    // the decoded downmix coefficients.
    let pool = Budget::new(64 << 10)?;
    let source = SourceId(0);
    let end = SourceCapabilities {
        length: Some(input.len() as u64),
        random_access: false,
    };
    let mut reader = framing::Ac3FrameReader::new(
        &pool,
        source,
        end,
        framing::Ac3StreamSelection::Eac3Only,
        framing::Ac3FrameLimits {
            maximum_frame_bytes: 4096,
            maximum_frames: 1,
            maximum_input_window: 4096,
        },
    )?;
    let token = reader.request().token;
    let data = Bytes::copy_from_slice(&pool, input)?;
    reader.provide_owned(InputWindow::new(source, token, 0, data)?)?;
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

fn encoding(encoding: SurroundEncoding) -> u64 {
    match encoding {
        SurroundEncoding::None => 0,
        SurroundEncoding::Dolby => 1,
        SurroundEncoding::ProLogicII => 2,
    }
}

fn layout(
    work: &mut Totals,
    trace: &mut Option<&mut dyn Write>,
    frame: &AudioFrame,
    levels: Option<DownmixLevels>,
) -> Result<(), String> {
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
    let mut fields = vec![
        u64::from(frame.sample_rate),
        layout.channels() as u64,
        order,
        mask,
    ];
    for speaker in layout.speakers() {
        fields.push(if order == 0 {
            u64::MAX
        } else {
            *speaker as u64
        });
    }
    fields.push(name.len() as u64);
    work.record_trace(trace, 4, &fields, name.as_bytes())?;

    for coded in [Some(layout.speakers()), vorbis_order(layout.channels())] {
        let mut fields = Vec::new();
        if let Some((ordered, permutations)) = coded.and_then(native_order) {
            fields.push(ordered.channels() as u64);
            fields.extend(
                permutations[..ordered.channels()]
                    .iter()
                    .map(|&plane| u64::from(plane)),
            );
        } else {
            fields.push(0);
        }
        work.record_trace(trace, 3, &fields, &[])?;
    }
    if let Some(levels) = levels {
        work.record_trace(
            trace,
            3,
            &[
                gain(f64::from(levels.center)),
                gain(f64::from(levels.surround)),
                gain(f64::from(levels.lfe)),
                encoding(levels.encoding),
            ],
            &[],
        )?;
    }
    Ok(())
}

fn downmix(
    work: &mut Totals,
    trace: &mut Option<&mut dyn Write>,
    info: &DownmixInfo,
) -> Result<(), String> {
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
    work.record_trace(trace, 3, &fields, &[])
}

fn ac3_tools(input: &[u8]) -> Operation<'_> {
    Operation {
        name: "ac3-features",
        run: Box::new(move |work, mut trace| {
            let mut decoder = ac3::Decoder::new();
            let mut frame = AudioFrame::default();
            let mut offset = 0;
            while offset < input.len() {
                let bytes = &input[offset..];
                let header = match ac3::parse_header(bytes) {
                    Ok(header) => header,
                    Err(error) => {
                        return views_worker::refusal(work, &mut trace, &[offset as u64], error);
                    }
                };
                let packet = &bytes[..header.frame_bytes.min(bytes.len())];
                frame.clear();
                let info = match decoder.decode(packet, &mut frame) {
                    Ok(info) => info,
                    Err(error) => {
                        return views_worker::refusal(work, &mut trace, &[offset as u64], error);
                    }
                };
                let f = info.features;
                let flags = [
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
                    f.overrun,
                ];
                let mut fields = [0; 17];
                fields[0] = offset as u64;
                for (out, flag) in fields[1..].iter_mut().zip(flags) {
                    *out = u64::from(flag);
                }
                work.record_trace(&mut trace, 4, &fields, &[])?;
                offset += packet.len();
            }
            Ok(())
        }),
    }
}
