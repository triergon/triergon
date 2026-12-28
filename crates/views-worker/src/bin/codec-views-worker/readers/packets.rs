//! The packets a reader yields when its caller supplies the input, and after a seek.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::{self, BufWriter, Cursor, Write};
use std::sync::atomic::AtomicBool;

use triergon::elementary::{self, Format};
use triergon::ogg::{self, compat::clock};
use triergon::{
    Budget, ContainerReader, Error, Event, InputRequest, PacketInfo, SeekMethod, SeekPolicy,
    SeekRequest, SourceCapabilities, SourceId, Step, Time, WorkBudget,
};
use triergon_harness_runner::read_input;
use views_worker::{Result, input};

// The reader lanes print the measured reader's packet and track lines.
use codec_worker::packets::{field, finish, number, time_base, track_line};

type End = triergon::Result<()>;

fn read(path: &str) -> Result<Vec<u8>> {
    read_input(OsStr::new(path)).map_err(|error| format!("{path}: {error}").into())
}

/// Emit the established packet row format without changing the measured worker.
fn row(
    packet: &impl PacketInfo,
    track: usize,
    position: u64,
    complete: bool,
    extra: &str,
    out: &mut impl Write,
) -> io::Result<()> {
    let mut line = format!("{{\"track\":{track}");
    field(&mut line, "time_base", &time_base(packet.time_base()));
    let trim = packet.trim();
    for (key, value) in [
        ("pts", packet.pts()),
        ("dts", packet.dts()),
        ("duration", packet.duration()),
        ("trim_start", trim.start),
        ("trim_end", trim.end),
    ] {
        field(&mut line, key, &number(value));
    }
    field(&mut line, "size", &packet.payload().len().to_string());
    field(&mut line, "position", &position.to_string());
    field(&mut line, "complete", &complete.to_string());
    writeln!(out, "{line}{extra}}}")
}

fn ogg_event(event: &Event<ogg::Packet, ogg::ReaderEvent>, out: &mut impl Write) -> io::Result<()> {
    match event {
        Event::Packet(packet) => {
            let mut extra = String::new();
            if let Some(granule) = packet.granule() {
                field(&mut extra, "granule", &granule.to_string());
            }
            let compat = clock::packet_timing(packet)
                .ok_or_else(|| io::Error::other("missing compatibility timing"))?;
            let _ = write!(
                extra,
                ",\"compat\":{{\"pts\":{},\"duration\":{},\"skip_samples\":{},\"discard_padding\":{}}}",
                number(compat.pts),
                number(compat.duration),
                compat.skip_samples,
                compat.discard_padding,
            );
            let (track, page) = (packet.track_index(), packet.page_offset());
            row(packet, track, page, true, &extra, out)
        }
        Event::Other(ogg::ReaderEvent::Resync { offset, bytes }) => writeln!(
            out,
            "{{\"event\":\"resync\",\"offset\":{offset},\"bytes\":{bytes}}}"
        ),
        Event::Other(ogg::ReaderEvent::Lost { track, page }) => writeln!(
            out,
            "{{\"event\":\"lost\",\"track\":{track},\"page\":{page}}}"
        ),
        _ => Ok(()),
    }
}

fn ogg_tracks(tracks: &[ogg::Track]) -> Vec<String> {
    tracks
        .iter()
        .enumerate()
        .map(|(index, track)| {
            let extra = format!(
                ",\"link\":{},\"serial\":{},\"time_base\":{}",
                track.link(),
                track.serial(),
                time_base(track.time_base())
            );
            track_line(index, track, &extra)
        })
        .collect()
}

fn elementary_event(
    event: &Event<elementary::Packet, elementary::ReaderEvent>,
    out: &mut impl Write,
) -> io::Result<()> {
    match event {
        Event::Packet(packet) => row(packet, 0, packet.offset(), packet.is_complete(), "", out),
        _ => Ok(()),
    }
}

fn elementary_tracks<F: Format>(reader: &elementary::Reader<F>) -> Vec<String> {
    let line = |track: &elementary::Track| {
        let extra = format!(",\"time_base\":{}", time_base(track.time_base()));
        track_line(0, track, &extra)
    };
    reader.stream().map(line).into_iter().collect()
}

/// Hand `emit` every event that `next` reads before the end or a refusal.
fn events<E>(
    mut next: impl FnMut() -> triergon::Result<Option<E>>,
    mut emit: impl FnMut(&E) -> io::Result<()>,
) -> io::Result<End> {
    loop {
        match next() {
            Ok(Some(event)) => emit(&event)?,
            Ok(None) => return Ok(Ok(())),
            Err(error) => return Ok(Err(error)),
        }
    }
}

/// `packets-stream ogg FILE`: read a source that cannot seek.
pub(crate) fn stream(_: &str, arguments: &[&str]) -> Result {
    let ["ogg", path] = arguments else {
        return Err("usage: packets-stream ogg FILE".into());
    };
    let input = read(path)?;
    let mut out = BufWriter::new(io::stdout().lock());
    // Slice implements Read without implementing Seek.
    let mut reader = match clock::open(input.as_slice(), ogg::Limits::default()) {
        Ok(reader) => reader,
        Err(error) => return Ok(finish(&mut out, &[], Err(error))?),
    };
    let cancel = AtomicBool::new(false);
    let end = events(
        || reader.next_event(&cancel),
        |event| ogg_event(event, &mut out),
    )?;
    finish(&mut out, &ogg_tracks(reader.tracks()), end)?;
    Ok(out.flush()?)
}

/// A caller that supplies `input` in windows, and how its reader used them.
struct Push<'a> {
    pool: &'a Budget,
    input: &'a [u8],
    window: usize,
    /// Hold every packet until the reader meets backpressure.
    retain: bool,
    windows: u64,
    yields: u64,
    resumes: u64,
    packets: u64,
}

impl Push<'_> {
    fn capabilities(&self) -> SourceCapabilities {
        input::capabilities(self.input, true)
    }

    fn supply(&mut self, reader: &mut impl ContainerReader, request: &InputRequest) -> End {
        match input::window(self.pool, self.input, request, self.window)? {
            Some(window) => reader.provide(&window)?,
            None => reader.finish(request.source, request.token)?,
        }
        self.windows += 1;
        Ok(())
    }

    /// Step `reader` to its end or refusal, handing `emit` every event.
    fn drive<R: ContainerReader>(
        &mut self,
        reader: &mut R,
        request: impl Fn(&R) -> InputRequest,
        mut emit: impl FnMut(&Event<R::Packet, R::Other>) -> io::Result<()>,
    ) -> io::Result<End> {
        let cancel = AtomicBool::new(false);
        let mut held = Vec::new();
        loop {
            let error = match reader.step(&mut WorkBudget::new(256), &cancel) {
                Ok(Step::Ready(event)) => {
                    emit(&event)?;
                    if let Event::Packet(packet) = event {
                        self.packets += 1;
                        if self.retain {
                            held.push(packet);
                        }
                    }
                    continue;
                }
                Ok(Step::NeedInput(need)) => {
                    if !same_request(&request(reader), &need) {
                        return Err(io::Error::other("request() differs from NeedInput"));
                    }
                    match self.supply(reader, &need) {
                        Ok(()) => continue,
                        Err(error) => error,
                    }
                }
                Ok(Step::Yield) => {
                    self.yields += 1;
                    continue;
                }
                Ok(Step::End(_)) => return Ok(Ok(())),
                Ok(Step::Backpressure(pressure)) => {
                    // Only a reader's step counts as a resume.
                    self.resumes += u64::from(!held.is_empty());
                    Error::Backpressure(pressure)
                }
                Err(error) => error,
            };
            // Held packets also release the storage the next input window needs.
            if matches!(error, Error::Backpressure(_)) && !held.is_empty() {
                held.clear();
                continue;
            }
            return Ok(Err(error));
        }
    }
}

fn same_request(reported: &InputRequest, requested: &InputRequest) -> bool {
    reported.source == requested.source
        && reported.token == requested.token
        && reported.offset == requested.offset
        && reported.maximum == requested.maximum
}

const READER_WINDOW: usize = 65536;

fn push_ogg(push: &mut Push<'_>, out: &mut Vec<u8>) -> io::Result<End> {
    let (limits, caps) = (ogg::Limits::default(), push.capabilities());
    let mut reader = match clock::reader(push.pool, SourceId(1), caps, limits, READER_WINDOW) {
        Ok(reader) => reader,
        Err(error) => return Ok(Err(error)),
    };
    let end = push.drive(&mut reader, ogg::Reader::request, |event| {
        ogg_event(event, out)
    })?;
    if end.is_err() && push.packets == 0 {
        // Opening the blocking reader buffers events until the first packet.
        out.clear();
        finish(out, &[], end)?;
    } else {
        finish(out, &ogg_tracks(reader.tracks()), end)?;
    }
    Ok(end)
}

fn push_elementary<F: Format>(push: &mut Push<'_>, out: &mut Vec<u8>) -> io::Result<End> {
    let (limits, caps) = (elementary::Limits::default(), push.capabilities());
    let reader = elementary::Reader::<F>::new(push.pool, SourceId(1), caps, limits, READER_WINDOW);
    let mut reader = match reader {
        Ok(reader) => reader,
        Err(error) => return Ok(Err(error)),
    };
    let end = push.drive(&mut reader, elementary::Reader::request, |event| {
        elementary_event(event, out)
    })?;
    finish(out, &elementary_tracks(&reader), end)?;
    Ok(end)
}

/// `packets-push FORMAT FILE WINDOW small|default`: drive the reader directly. A small
/// pool grows until the reader completes, holding packets in between.
pub(crate) fn push(_: &str, arguments: &[&str]) -> Result {
    let [format, path, window, pool] = arguments else {
        return Err("usage: packets-push FORMAT FILE WINDOW small|default".into());
    };
    let input = read(path)?;
    let window = window
        .parse()
        .ok()
        .filter(|window| (1..=READER_WINDOW).contains(window))
        .ok_or("invalid reader window")?;
    let retain = match *pool {
        "small" => true,
        "default" => false,
        _ => return Err("reader pool must be small or default".into()),
    };
    let (run, maximum): (fn(&mut Push<'_>, &mut Vec<u8>) -> _, _) = if *format == "ogg" {
        (push_ogg, ogg::Limits::default().live_storage_bytes)
    } else {
        let run = with_format!(*format, F => push_elementary::<F>);
        (run, elementary::Limits::default().live_storage_bytes)
    };
    let mut limit = if retain { 4096 } else { maximum };
    loop {
        let pool = Budget::new(limit)?;
        let mut push = Push {
            pool: &pool,
            input: &input,
            window,
            retain,
            windows: 0,
            yields: 0,
            resumes: 0,
            packets: 0,
        };
        let mut rows = Vec::new();
        let end = run(&mut push, &mut rows)?;
        if matches!(end, Err(Error::Limit { .. } | Error::Backpressure(_))) && limit < maximum {
            limit = (limit * 2).min(maximum);
            continue;
        }
        if rows.is_empty() {
            finish(&mut rows, &[], end)?;
        }
        let mut out = BufWriter::new(io::stdout().lock());
        writeln!(
            out,
            "{{\"pool\":{limit},\"window\":{window},\"windows\":{},\"yields\":{},\"backpressure_resumes\":{}}}",
            push.windows, push.yields, push.resumes
        )?;
        out.write_all(&rows)?;
        return Ok(out.flush()?);
    }
}

/// `seek FORMAT FILE 0 SECONDS exact|preroll`: the receipt of an elementary seek and the
/// packets after it.
pub(crate) fn seek(_: &str, arguments: &[&str]) -> Result {
    let [format, path, "0", seconds, policy] = arguments else {
        return Err("usage: seek FORMAT FILE 0 SECONDS exact|preroll".into());
    };
    let input = read(path)?;
    let (whole, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let numerator = format!("{whole}{fraction}")
        .parse()
        .map_err(|_| "bad seek time")?;
    let denominator = 10u128
        .checked_pow(fraction.len() as u32)
        .ok_or("bad seek time scale")?;
    let policy = match *policy {
        "exact" => SeekPolicy::PreviousRandomAccess,
        "preroll" => SeekPolicy::PlaybackPreroll,
        _ => return Err("unknown seek policy".into()),
    };
    let request = SeekRequest {
        track: elementary::TRACK,
        target: Time::new(numerator, denominator)?,
        policy,
    };
    let run = with_format!(*format, F => seek_elementary::<F>);
    run(&input, request)
}

fn seek_elementary<F: Format>(input: &[u8], request: SeekRequest) -> Result {
    let mut out = BufWriter::new(io::stdout().lock());
    let cancel = AtomicBool::new(false);
    let mut reader = match elementary::BlockingReader::<F, _>::open_seekable(
        Cursor::new(input),
        elementary::Limits::default(),
    ) {
        Ok(reader) => reader,
        Err(error) => return Ok(finish(&mut out, &[], Err(error))?),
    };
    let receipt = match reader.seek(request, &cancel) {
        Ok(receipt) => receipt,
        Err(error) => {
            finish(&mut out, &elementary_tracks(reader.reader()), Err(error))?;
            return Ok(out.flush()?);
        }
    };
    let detail = reader
        .reader()
        .last_seek()
        .filter(|detail| detail.receipt == receipt)
        .ok_or("the reader does not describe its last seek")?;
    let method = match receipt.method {
        SeekMethod::Index => "index",
        SeekMethod::BoundedScan => "bounded-scan",
        SeekMethod::Restart => "restart",
    };
    let time = |t: Time| format!("[{},{}]", t.numerator(), t.denominator());
    writeln!(
        out,
        "{{\"event\":\"seek\",\"requested\":{},\"landing\":{},\"discard_until\":{},\"method\":\"{method}\",\"scanned_bytes\":{},\"basis\":\"{:?}\",\"probes\":{},\"preroll_frames\":{}}}",
        time(receipt.requested),
        time(receipt.landing),
        time(receipt.discard_until),
        receipt.scanned_bytes,
        detail.basis,
        detail.probes,
        F::PREROLL,
    )?;
    let end = events(
        || reader.next_event(&cancel),
        |event| elementary_event(event, &mut out),
    )?;
    finish(&mut out, &elementary_tracks(reader.reader()), end)?;
    Ok(out.flush()?)
}
