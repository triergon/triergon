mod probe;
mod source_control;
mod ts_controls;

use std::io::Cursor;

use triergon::mpegts::{AccessUnit, Packet};
use triergon::{
    AnyPacket, AnyReader, Blocking, Budget, ContainerReader, MediaKind, PacketInfo, Probed,
    RandomAccess, Rounding, SeekPolicy, SeekRequest, SourceFormat, SourceId, Time, TimeBase,
    TrackId,
};
use triergon_harness_protocol::digest::{fold_bytes, fold_framed, signed};
use triergon_harness_protocol::md5::hex_digest;
use triergon_harness_runner::Operation;
use views_worker::input::{capabilities, track_index};
use views_worker::{Result, Rows, number, require, view, words};

pub(super) use probe::prepare as probe;
pub(super) use source_control::prepare as source_control;
pub(super) use ts_controls::prepare as ts_controls;

/// The storage a view may hold for a whole file.
const POOL: usize = 256 << 20;

fn reader(input: &[u8], pool: &Budget, format: SourceFormat) -> Result<AnyReader> {
    require_format(input, format)?;
    let capabilities = capabilities(input, true);
    Ok(AnyReader::of(format, pool, SourceId(1), capabilities)?)
}

fn require_format(input: &[u8], format: SourceFormat) -> Result {
    require(
        triergon::probe(input) == Probed::Format(format),
        "the requested format differs from the facade probe",
    )
}

fn transport_size(text: &str) -> Result<(u64, SourceFormat)> {
    match text {
        "188" => Ok((188, SourceFormat::Ts)),
        "192" => Ok((192, SourceFormat::M2ts)),
        _ => Err("expected transport carrier size 188 or 192".into()),
    }
}

fn native_clocks(packet: &impl PacketInfo) -> [u64; 3] {
    [
        signed(packet.pts().unwrap_or(i64::MIN)),
        signed(packet.dts().unwrap_or(i64::MIN)),
        signed(packet.duration().unwrap_or(0)),
    ]
}

pub(super) fn access_units<'a>(input: &'a [u8], args: &[&str]) -> Result<Operation<'a>> {
    let (size, program, admission_only, exact_duration) = match args {
        [size, program] | [size, program, "loas"] => (size, program, false, false),
        [size, program, "admission"] => (size, program, true, false),
        [size, program, "layer1"] => (size, program, false, true),
        _ => return Err("expected SIZE PROGRAM [admission|loas|layer1]".into()),
    };
    let (size, format) = transport_size(size)?;
    let program: u16 = number(program)?;
    let pool = Budget::new(POOL)?;
    view("mpegts-access-unit-packets", move |rows| {
        if admission_only {
            return ts_admission(input, &pool, rows);
        }
        let reader = match AnyReader::open(input, &pool, SourceId(1), capabilities(input, true)) {
            Ok(reader) => reader,
            Err(error) => return refusal(&error, rows),
        };
        require_format(input, format)?;
        let mut driver = Blocking::seekable(reader, Cursor::new(input), &pool);
        loop {
            let packet = match driver.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => return Ok(()),
                Err(error) => return refusal(&error, rows),
            };
            let AnyPacket::MpegTs(packet) = packet else {
                return Err("the facade returned a non-TS packet".into());
            };
            require(
                packet.track_info().program() == program,
                "the facade selected a different transport program",
            )?;
            let index =
                track_index(driver.reader(), packet.track()).ok_or("packet track is absent")?;
            ts_packet(&packet, size, index, rows)?;
            if exact_duration {
                require(
                    matches!(packet.access_unit(), AccessUnit::MpegAudio(_)),
                    "exact MPEG audio duration needs a framed packet",
                )?;
                let (num, den) = coded_duration(&packet)?;
                rows.fold(&[num as u64, den as u64]);
                rows.print(|| format!("duration {num}/{den}"))?;
            }
        }
    })
}

/// The coded duration of an audio packet in ticks of its time base, as a fraction.
fn coded_duration(packet: &Packet) -> Result<(i128, u128)> {
    let duration = packet
        .sample_duration()
        .ok_or("missing coded audio duration")?;
    let base = packet.time_base();
    let ticks = Time::new(
        duration
            .numerator()
            .checked_mul(i128::from(base.denominator()))
            .ok_or("duration numerator overflow")?,
        duration
            .denominator()
            .checked_mul(u128::from(base.numerator()))
            .ok_or("duration denominator overflow")?,
    )?;
    Ok((ticks.numerator(), ticks.denominator()))
}

/// Ends the access-unit fold at a library refusal with one kind 8 record whose
/// payload is the error's text, so the fold names the refusal that ended it. A
/// failure of the worker's own checks still ends the worker with an error.
fn refusal(error: &triergon::Error, rows: &mut Rows<'_>) -> Result {
    let text = error.to_string();
    rows.row_as(8, &[], text.as_bytes(), || format!("8 {text}"))
}

fn ts_admission(input: &[u8], pool: &Budget, rows: &mut Rows<'_>) -> Result {
    use triergon::Error;
    let reason = match AnyReader::open(input, pool, SourceId(1), capabilities(input, true)) {
        Err(Error::Unsupported("source format not recognised")) => 1,
        Ok(AnyReader::MpegTs(reader)) => {
            let mut driver = Blocking::seekable(reader, Cursor::new(input), pool);
            match driver.next_packet() {
                Err(Error::Unsupported("segment PAT has multiple media programs")) => 2,
                // Admitted: the complete source ends without a packet and without a refusal.
                Ok(None) => 0,
                other => return Err(format!("unexpected program admission: {other:?}").into()),
            }
        }
        other => return Err(format!("unexpected transport admission: {other:?}").into()),
    };
    // The same bytes as a prefix that more bytes may follow: decided, undecided (more
    // bytes are needed) or unrecognised.
    let prefix = match triergon::probe(input) {
        Probed::Format(_) => 0,
        Probed::Need(_) => 1,
        Probed::Unrecognised => 2,
    };
    rows.row(9, &[reason, prefix])
}

fn ts_packet(packet: &Packet, size: u64, index: usize, rows: &mut Rows<'_>) -> Result {
    let source = packet.sources().first().ok_or("packet has no PES source")?;
    let pes = source.pes.event().pes_source().ok_or("packet has no PES")?;
    let pts_source = packet
        .clock()
        .and_then(|clock| clock.pes.event().pes_source());
    let (key, position) = match packet.access_unit() {
        AccessUnit::MpegAudio(_) | AccessUnit::Dts(_) => (true, pts_source),
        AccessUnit::DtsExtension(_) => (false, Some(pes)),
        AccessUnit::DvbSubtitle(_) => (true, Some(pes)),
        unit => (
            match unit {
                AccessUnit::Video(_) | AccessUnit::MpegVideo(_) => {
                    packet.random_access() == RandomAccess::Sync
                }
                AccessUnit::Loas(_) => false,
                _ => true,
            },
            (source.payload_range.start == 0).then_some(pes),
        ),
    };
    let position = position
        .and_then(|pes| pes.header_source_ranges.as_slice().first())
        .map_or(-1, |range| (range.offset / size * size) as i64);
    let [pts, dts, duration] = native_clocks(packet);
    let payload = packet.payload();
    let (len, stream) = (payload.len(), pes.header.stream_id);
    rows.fold(&words![
        index, pes.pid, pts, dts, duration, position, key, len
    ]);
    fold_bytes(&mut rows.outcome.digest, payload);
    rows.fold(&words![1_u64, 19_u64, 1_u64, stream]);
    delivered(rows, len);
    rows.print(|| {
        let [pts, dts, duration] = [pts, dts, duration].map(|ticks| ticks as i64);
        let (pid, key, digest) = (pes.pid, u8::from(key), hex_digest(payload));
        format!("{index} {pid} {pts} {dts} {duration} {position} {key} {len} {stream} {digest}")
    })
}

/// Count a packet of `len` bytes that the view folds in its own layout.
fn delivered(rows: &mut Rows<'_>, len: usize) {
    rows.outcome.packets += 1;
    rows.outcome.bytes += len as u64;
}

fn seek(
    reader: &mut Blocking<AnyReader, Cursor<&[u8]>>,
    request: SeekRequest,
    base: TimeBase,
    rows: &mut Rows<'_>,
) -> Result {
    let receipt = reader.seek(request)?;
    for time in [receipt.requested, receipt.landing, receipt.discard_until] {
        rows.fold(&words![time.to_i64_ticks(base, Rounding::TowardZero)?]);
    }
    rows.print(|| format!("seek {receipt:?}"))?;
    let before = rows.outcome.packets;
    while let Some(packet) = reader.next_packet()? {
        if packet.track() != request.track {
            continue;
        }
        let pts = packet.pts().unwrap_or(i64::MIN);
        let dts = packet.dts().or(packet.pts()).unwrap_or(i64::MIN);
        let sync = u8::from(packet.random_access() == RandomAccess::Sync);
        let payload = packet.payload();
        rows.fold(&words![pts, dts, sync]);
        fold_framed(&mut rows.outcome.digest, payload);
        delivered(rows, payload.len());
        rows.print(|| {
            let (len, digest) = (payload.len(), hex_digest(payload));
            format!("{pts} {dts} {sync} {len} {digest}")
        })?;
    }
    require(
        rows.outcome.packets != before,
        "the facade seek did not deliver a packet suffix",
    )
}

pub(super) fn transport_seek<'a>(input: &'a [u8], args: &[&str]) -> Result<Operation<'a>> {
    let [size, program, pid, target, policy, rest @ ..] = args else {
        return Err("expected SIZE PROGRAM PID PTS90 POLICY [REPEAT_PTS90]".into());
    };
    let (_, format) = transport_size(size)?;
    let program: u16 = number(program)?;
    let track = TrackId(number(pid)?);
    let base = TimeBase::HZ_90000;
    let time = |target: &str| -> Result<Time> { Ok(Time::from_ticks(number(target)?, base)?) };
    let target = time(target)?;
    let repeat = match rest {
        [] => None,
        [target] => Some(time(target)?),
        _ => return Err("the facade has no explicit transport epoch or entity seek".into()),
    };
    let policy = match *policy {
        "previous" => SeekPolicy::PreviousRandomAccess,
        "preroll" => SeekPolicy::PlaybackPreroll,
        _ => return Err("expected previous or preroll".into()),
    };
    let pool = Budget::new(POOL)?;
    view("mpegts-previous-picture", move |rows| {
        let mut reader = reader(input, &pool, format)?;
        reader.reset()?;
        let mut driver = Blocking::seekable(reader, Cursor::new(input), &pool);
        for target in [Some(target), repeat].into_iter().flatten() {
            let request = SeekRequest {
                track,
                target,
                policy,
            };
            seek(&mut driver, request, base, rows)?;
        }
        if let AnyReader::MpegTs(reader) = driver.reader()
            && (0..reader.track_count())
                .filter_map(|i| reader.track(i))
                .any(|t| t.program() != program)
        {
            return Err("the facade selected a different transport program".into());
        }
        Ok(())
    })
}

/// `mkv TICKS STATE`, `mp4 TRACK TICKS COUNT STATE` or `ts` and the operands of
/// [`transport_seek`].
pub(super) fn any_seek<'a>(input: &'a [u8], args: &[&str]) -> Result<Operation<'a>> {
    match args {
        ["ts", args @ ..] => transport_seek(input, args),
        ["mkv", ticks, state] => {
            let seek = ContainerSeek::Matroska {
                ticks: number(ticks)?,
            };
            container_seek(input, SourceFormat::Matroska, seek, state)
        }
        ["mp4", track, ticks, limit, state] => {
            let seek = ContainerSeek::Mp4 {
                track: TrackId(number(track)?),
                ticks: number(ticks)?,
                limit: number(limit)?,
            };
            container_seek(input, SourceFormat::Isobmff, seek, state)
        }
        _ => Err("expected ts, mkv TICKS STATE or mp4 TRACK TICKS COUNT STATE".into()),
    }
}

#[derive(Clone, Copy)]
enum ContainerSeek {
    Matroska {
        ticks: i128,
    },
    Mp4 {
        track: TrackId,
        ticks: i128,
        limit: usize,
    },
}

fn container_seek<'a>(
    input: &'a [u8],
    format: SourceFormat,
    selection: ContainerSeek,
    state: &str,
) -> Result<Operation<'a>> {
    let after_eof = match state {
        "fresh" => false,
        "after-eof" => true,
        _ => return Err("expected fresh or after-eof".into()),
    };
    let pool = Budget::new(POOL)?;
    view("facade-container-seek", move |rows| {
        let mut reader = reader(input, &pool, format)?;
        reader.reset()?;
        let mut driver = Blocking::seekable(reader, Cursor::new(input), &pool);
        if after_eof {
            while driver.next_packet()?.is_some() {}
        } else {
            driver.next_packet()?;
        }
        let (track, base, ticks, policy, limit) = match selection {
            ContainerSeek::Matroska { ticks } => {
                let reader = driver.reader();
                let track = (0..reader.track_count())
                    .filter_map(|index| reader.track(index))
                    .find(|track| track.kind() == MediaKind::Video)
                    .ok_or("no video seek track")?;
                (
                    track.id(),
                    TimeBase::NANOSECONDS,
                    ticks,
                    SeekPolicy::PlaybackPreroll,
                    usize::MAX,
                )
            }
            ContainerSeek::Mp4 {
                track,
                ticks,
                limit,
            } => {
                let AnyReader::Isobmff(reader) = driver.reader() else {
                    return Err("expected an ISO BMFF reader".into());
                };
                let media = reader
                    .tracks()
                    .iter()
                    .find(|media| u64::from(media.header().track_id) == track.0)
                    .ok_or("no selected ISO BMFF track")?;
                let base = media.header().time_base()?;
                (track, base, ticks, SeekPolicy::PreviousRandomAccess, limit)
            }
        };
        let target = Time::from_ticks(ticks, base)?;
        let request = SeekRequest {
            track,
            target,
            policy,
        };
        container_suffix(&mut driver, request, base, limit, rows)
    })
}

fn container_suffix(
    driver: &mut Blocking<AnyReader, Cursor<&[u8]>>,
    request: SeekRequest,
    base: TimeBase,
    limit: usize,
    rows: &mut Rows<'_>,
) -> Result {
    let seek = driver.seek(request)?;
    require(
        seek.requested == request.target,
        "seek receipt changed its request",
    )?;
    let ticks = |time: Time| time.to_ticks(base, Rounding::TowardZero);
    let (requested, landing, discard) = (
        ticks(seek.requested)?,
        ticks(seek.landing)?,
        ticks(seek.discard_until)?,
    );
    rows.row_as(
        3,
        &[requested as u64, landing as u64, discard as u64],
        &[],
        || format!("{{\"receipt\":[{requested},{landing},{discard}]}}"),
    )?;
    for _ in 0..limit {
        let Some(packet) = driver.next_packet()? else {
            break;
        };
        let track = packet.track();
        let stream = track_index(driver.reader(), track).ok_or("seek packet track is absent")?;
        let [pts, dts, duration] = native_clocks(&packet);
        let payload = packet.payload();
        let sync = packet.random_access() == RandomAccess::Sync;
        let fields = words![stream, track.0, pts, dts, duration, sync];
        rows.row_as(1, &fields, payload, || {
            let tick = |value: Option<i64>| value.map_or("null".into(), |tick| tick.to_string());
            format!(
                "{{\"stream\":{stream},\"track\":{},\"pts\":{},\"dts\":{},\"duration\":{},\"key\":{sync},\"payload\":\"{}\"}}",
                track.0,
                tick(packet.pts()),
                tick(packet.dts()),
                tick(packet.duration()),
                triergon_harness_protocol::hex(payload),
            )
        })?;
    }
    Ok(())
}
