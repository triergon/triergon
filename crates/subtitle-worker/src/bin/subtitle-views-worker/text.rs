use super::context;
use std::ffi::OsString;
use std::io::{Cursor, Write};
use std::sync::atomic::AtomicBool;
use triergon::{
    AnyPacket, AnyReader, Budget, Bytes, CodecId, ContainerReader, Error, PacketInfo, SourceId,
    Time, TimeBase, TrackId, WorkBudget,
};
use triergon_subtitles::PacketClock;
use triergon_subtitles::text::{
    Addition, Cue, Encoding, Extractor, Format, Input, Limits, RawClock, Status, Timing,
};

use triergon_harness_runner::{Operation, Totals};

pub(super) struct Records<'a, 'b> {
    pub work: &'a mut Totals,
    pub trace: Option<&'b mut dyn Write>,
}

impl Records<'_, '_> {
    pub fn row(&mut self, kind: u64, words: &[u64], payload: &[u8]) -> Result<(), String> {
        self.work
            .record_trace(&mut self.trace, kind, words, payload)
    }

    pub fn refused(&mut self) -> Result<(), String> {
        self.row(8, &[], &[])
    }
}

pub(super) fn packet_input(payload: Bytes, format: Format) -> Input {
    Input {
        format,
        encoding: match format {
            Format::OpaqueAss => Encoding::Opaque,
            Format::Tx3g => Encoding::Tx3gInBand,
            Format::Utf8Packet | Format::MatroskaWebVtt => Encoding::Utf8,
        },
        payload,
        codec_id: None,
        codec_private: None,
        charset_label: None,
        addition: None,
        timing: Timing::unknown(),
        source_id: SourceId(1),
        generation: 0,
        sequence: 0,
        configuration_epoch: 0,
        container_position: None,
    }
}

pub(super) fn operation<'a>(
    prefix: &str,
    input: &'a [u8],
    arguments: &[OsString],
) -> Result<Operation<'a>, String> {
    if prefix == "renderer-context-" && arguments.is_empty() {
        return Ok(context::operation(input));
    }
    let [mode, format, rest @ ..] = arguments else {
        return Err(format!("usage: {prefix} raw|mkv|mov FORMAT [SOURCE FACTS]"));
    };
    let format = match format.to_str() {
        Some("ass") => Format::OpaqueAss,
        Some("utf8") => Format::Utf8Packet,
        Some("vtt") => Format::MatroskaWebVtt,
        Some("tx3g") => Format::Tx3g,
        _ => return Err("invalid extraction format".into()),
    };
    let mode = mode.to_str().ok_or("invalid extraction mode")?;
    let pool = Budget::new(128 * 1024 * 1024).map_err(|error| error.to_string())?;
    let run: triergon_harness_runner::Action<'a> = match mode {
        "raw" => {
            let (sample, limits) = raw_sample(&pool, input, format, rest)?;
            Box::new(move |work, trace| {
                let mut records = Records { work, trace };
                match extract(&pool, sample.clone(), limits) {
                    Ok(cue) => source_fields(&mut records, &cue),
                    Err(_) => records.refused(),
                }
            })
        }
        "mkv" | "mov" if rest.is_empty() => Box::new(move |work, trace| {
            let mut records = Records { work, trace };
            demux_extract(&mut records, input, format, &pool)
        }),
        _ => return Err("invalid extraction input".into()),
    };
    Ok(Operation {
        name: "text-extraction",
        run,
    })
}

/// A packet with the timing, clock, input limit and block addition that
/// `facts` state.
fn raw_sample(
    pool: &Budget,
    input: &[u8],
    format: Format,
    facts: &[OsString],
) -> Result<(Input, Limits), String> {
    let [start, duration, clock, limit, addition] = facts else {
        return Err("expected raw timing, clock, limit and addition".into());
    };
    let mut sample = packet_input(
        Bytes::copy_from_slice(pool, input).map_err(|error| error.to_string())?,
        format,
    );
    sample.timing = match clock.to_str().ok_or("bad source clock")? {
        "-" => Timing::exact(time(start)?, time(duration)?),
        value => {
            let fields: Vec<_> = value.split(':').collect();
            let [num, den, pts, dts, dur] = fields.as_slice() else {
                return Err("bad source clock".into());
            };
            Timing::from_ticks(RawClock {
                numerator: num.parse::<u64>().map_err(|error| error.to_string())?,
                denominator: den.parse::<u64>().map_err(|error| error.to_string())?,
                pts_ticks: optional_tick(pts)?,
                dts_ticks: optional_tick(dts)?,
                duration_ticks: optional_tick(dur)?,
            })
            .map_err(|error| error.to_string())?
        }
    };
    let limits = Limits {
        max_input_bytes: limit
            .to_str()
            .and_then(|text| text.parse().ok())
            .unwrap_or(Limits::default().max_input_bytes),
        ..Limits::default()
    };
    if let Some((id, data)) = addition.to_str().and_then(|s| s.split_once(':')) {
        let id = id.parse::<u64>().map_err(|error| error.to_string())?;
        let bytes = decode_hex(data)?;
        sample.addition = Some(Addition {
            id,
            bytes: Bytes::copy_from_slice(pool, &bytes).map_err(|error| error.to_string())?,
        });
    }
    Ok((sample, limits))
}

fn optional_tick(value: &str) -> Result<Option<i128>, String> {
    if value == "-" {
        return Ok(None);
    }
    value
        .parse::<i128>()
        .map(Some)
        .map_err(|error| error.to_string())
}

fn time(value: &OsString) -> Result<Option<Time>, String> {
    let value = value.to_str().ok_or("bad exact time")?;
    if value == "-" {
        return Ok(None);
    }
    let (num, den) = value.split_once('/').ok_or("bad exact time")?;
    let num = num.parse::<i128>().map_err(|error| error.to_string())?;
    let den = den.parse::<u128>().map_err(|error| error.to_string())?;
    Time::new(num, den)
        .map(Some)
        .map_err(|error| error.to_string())
}

fn decode_hex(data: &str) -> Result<Vec<u8>, String> {
    let (pairs, remainder) = data.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        return Err("odd hex length".into());
    }
    pairs
        .iter()
        .map(|pair| {
            let pair = std::str::from_utf8(pair).map_err(|error| error.to_string())?;
            u8::from_str_radix(pair, 16).map_err(|error| error.to_string())
        })
        .collect()
}

pub(super) fn extract(pool: &Budget, input: Input, limits: Limits) -> triergon::Result<Cue> {
    let cancel = AtomicBool::new(false);
    let mut extractor = Extractor::new(pool, limits, input.generation);
    extractor.provide(input).map_err(|refused| refused.error)?;
    loop {
        match extractor.step(&mut WorkBudget::new(4096), &cancel)? {
            Status::Ready(cue) => return Ok(cue),
            Status::Yield => {}
            _ => return Err(Error::Invalid("extractor did not publish a cue")),
        }
    }
}

fn optional_i128(words: &mut Vec<u64>, value: Option<i128>) {
    words.push(value.is_some().into());
    if let Some(value) = value {
        words.extend([value as u64, (value >> 64) as u64]);
    }
}

fn source_fields(records: &mut Records<'_, '_>, cue: &Cue) -> Result<(), String> {
    let mut words = vec![
        cue.raw_range.start as u64,
        cue.raw_range.end as u64,
        cue.text_range.start as u64,
        cue.text_range.end as u64,
        match cue.effective_encoding {
            Encoding::Utf8 => 0,
            Encoding::Utf16Be => 1,
            Encoding::Opaque => 2,
            _ => return Err("unexpected extraction encoding".into()),
        },
    ];
    for time in [cue.start, cue.end, cue.duration] {
        optional_i128(&mut words, time.map(Time::numerator));
        if let Some(time) = time {
            let den = time.denominator();
            words.extend([den as u64, (den >> 64) as u64]);
        }
    }
    if let Some(clock) = cue.input.timing.raw_clock() {
        words.extend([1, clock.numerator, clock.denominator]);
        for value in [clock.pts_ticks, clock.dts_ticks, clock.duration_ticks] {
            optional_i128(&mut words, value);
        }
    } else {
        words.push(0);
    }
    let text = cue.decoded_utf8.as_deref().unwrap_or_default();
    words.push(text.len() as u64);
    records.row(1, &words, text)?;
    for (tag, field) in [&cue.identifier, &cue.settings, &cue.comments]
        .into_iter()
        .enumerate()
    {
        if let Some(field) = field {
            let data = field.view(&cue.input).map_err(|error| error.to_string())?;
            records.row(
                3,
                &[tag as u64, field.range.start as u64, field.range.end as u64],
                &data,
            )?;
        }
    }
    for modifier in cue.modifiers.iter() {
        records.row(
            3,
            &[
                3,
                u32::from_be_bytes(modifier.kind).into(),
                modifier.range.start as u64,
                modifier.range.end as u64,
            ],
            &[],
        )?;
    }
    Ok(())
}

/// Packet times in the container's ticks, with Matroska times converted
/// from nanoseconds back to the segment's ticks.
pub(super) fn packet_clock(
    reader: &AnyReader,
    packet: &AnyPacket,
) -> triergon::Result<PacketClock<i64, TimeBase>> {
    let (timebase, divisor) = if let AnyReader::Matroska(mkv) = reader {
        let scale = mkv.timestamp_scale_ns();
        (
            TimeBase::new(scale, 1_000_000_000)?,
            i64::try_from(scale).map_err(|_| Error::Overflow)?,
        )
    } else {
        (packet.time_base(), 1)
    };
    let to_ticks = |value: Option<i64>| value.map(|ticks| ticks.div_euclid(divisor));
    Ok(PacketClock {
        timebase,
        pts: to_ticks(packet.pts()),
        dts: to_ticks(packet.dts()),
        duration: to_ticks(packet.duration()),
    })
}

pub(super) fn packet_timing(clock: PacketClock<i64, TimeBase>) -> triergon::Result<Timing> {
    Timing::from_ticks(RawClock {
        numerator: clock.timebase.numerator(),
        denominator: clock.timebase.denominator(),
        pts_ticks: clock.pts.map(i128::from),
        dts_ticks: clock.dts.map(i128::from),
        duration_ticks: clock.duration.map(i128::from),
    })
}

/// The first track whose codec carries `format`.
fn first_track(reader: &AnyReader, format: Format) -> Option<TrackId> {
    let codecs: &[CodecId] = match format {
        Format::OpaqueAss => &[CodecId::Ass, CodecId::Ssa],
        Format::Utf8Packet => &[CodecId::Utf8Text],
        Format::MatroskaWebVtt => &[CodecId::WebVtt],
        Format::Tx3g => &[CodecId::Tx3g],
    };
    (0..reader.track_count())
        .filter_map(|index| reader.track(index))
        .find(|track| codecs.contains(&track.codec()))
        .map(triergon::TrackInfo::id)
}

fn demux_extract(
    records: &mut Records<'_, '_>,
    input: &[u8],
    format: Format,
    pool: &Budget,
) -> Result<(), String> {
    let Ok(mut reader) = triergon::open_seekable(Cursor::new(input), pool) else {
        return records.refused();
    };
    let mut selected = None;
    let mut ordinal = 0;
    loop {
        let packet = match reader.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(_) => return records.refused(),
        };
        let track = if let Some(id) = selected {
            id
        } else {
            let Some(id) = first_track(reader.reader(), format) else {
                return records.refused();
            };
            *selected.insert(id)
        };
        if packet.track() != track {
            continue;
        }
        let payload =
            Bytes::copy_from_slice(pool, packet.payload()).map_err(|error| error.to_string())?;
        let mut source = packet_input(payload, format);
        let mut clock =
            packet_clock(reader.reader(), &packet).map_err(|error| error.to_string())?;
        clock.dts = None;
        if let AnyPacket::Matroska(packet) = &packet
            && let Some(group) = &packet.group
            && let Some(addition) = group.additions().find(|addition| addition.id() == 1)
        {
            source.addition = Some(Addition {
                id: addition.id(),
                bytes: Bytes::copy_from_slice(pool, addition.data())
                    .map_err(|error| error.to_string())?,
            });
        }
        source.timing = packet_timing(clock).map_err(|error| error.to_string())?;
        let Ok(cue) = extract(pool, source, Limits::default()) else {
            records.row(8, &[ordinal], &[])?;
            ordinal += 1;
            continue;
        };
        let clock = cue.input.timing.raw_clock().ok_or("missing cue clock")?;
        let text = cue
            .decoded_utf8
            .as_deref()
            .unwrap_or(cue.input.payload.as_ref());
        let comments = cue
            .comments
            .as_ref()
            .map_or(0, |comments| comments.range.len());
        records.row(
            1,
            &[
                ordinal,
                clock.numerator,
                clock.denominator,
                clock.pts_ticks.is_some().into(),
                clock.pts_ticks.unwrap_or(0) as u64,
                clock.duration_ticks.unwrap_or(0) as u64,
                text.len() as u64,
                comments as u64,
            ],
            text,
        )?;
        for (tag, field) in [&cue.identifier, &cue.settings].into_iter().enumerate() {
            if let Some(field) = field {
                let data = field.view(&cue.input).map_err(|error| error.to_string())?;
                records.row(3, &[tag as u64, data.len() as u64], &data)?;
            }
        }
        ordinal += 1;
    }
    records.row(7, &[], &[])
}
