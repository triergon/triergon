//! Facade selection over a supplied prefix and through its input adapters.

use std::cell::Cell;
use std::io::{self, Cursor, Read, Seek, SeekFrom};

use triergon::isobmff::ReaderEvent;
use triergon::{
    AnyOther, AnyPacket, AnyReader, Budget, Error, Event, PacketInfo, Probed, SourceFormat, open,
    open_seekable,
};
use triergon_harness_runner::Operation;
use views_worker::{Result, Rows, require, view, words};

#[derive(Clone, Copy)]
enum Mode {
    Bytes,
    Blocking,
    Sequential,
}

pub(crate) fn prepare<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    // With a trailing `--report-refusal`, a movie read the reader refuses as unsupported
    // names its detail on the result line.
    let (proof, arguments) = match arguments.split_last() {
        Some((&"--report-refusal", rest)) => (true, rest),
        _ => (false, arguments),
    };
    let [mode, length, window] = arguments else {
        return Err("usage: facade-probe-* FILE bytes|blocking|sequential PREFIX WINDOW".into());
    };
    let mode = match *mode {
        "bytes" => Mode::Bytes,
        "blocking" => Mode::Blocking,
        "sequential" => Mode::Sequential,
        _ => return Err("invalid facade probe adapter".into()),
    };
    let length = if *length == "whole" {
        input.len()
    } else {
        parse(length, 256 << 20)?.min(input.len())
    };
    let window = parse(window, 65536)?;
    let pool = Budget::new(16 << 20)?;
    let whole = length == input.len();
    view("facade-probe", move |rows| {
        let case = Case {
            input: &input[..length],
            whole,
            window,
            mode,
            proof,
        };
        run(&case, &pool, rows)
    })
}

fn parse(text: &str, max: usize) -> Result<usize> {
    Ok(text
        .parse::<usize>()
        .ok()
        .filter(|value| (1..=max).contains(value))
        .ok_or_else(|| format!("expected an integer in 1..={max}"))?)
}

struct Case<'a> {
    input: &'a [u8],
    whole: bool,
    window: usize,
    mode: Mode,
    proof: bool,
}

struct Reads<'a> {
    cursor: Cursor<&'a [u8]>,
    high_water: &'a Cell<usize>,
    window: usize,
}

impl Read for Reads<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let size = buffer.len().min(self.window);
        let count = self.cursor.read(&mut buffer[..size])?;
        let at = self.cursor.position() as usize;
        self.high_water.set(at.max(self.high_water.get()));
        Ok(count)
    }
}

impl Seek for Reads<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.cursor.seek(position)
    }
}

fn run(case: &Case<'_>, pool: &Budget, rows: &mut Rows<'_>) -> Result {
    let &Case {
        input,
        whole,
        window,
        mode,
        proof,
    } = case;
    let high_water = Cell::new(0);
    let source = || Reads {
        cursor: Cursor::new(input),
        high_water: &high_water,
        window,
    };
    let mut more = false;
    let (verdict, width, replay) = match mode {
        Mode::Bytes => {
            // A whole input is decided with the bytes it has; a shorter prefix may
            // answer that more bytes are wanted.
            let probed = if whole {
                triergon::probe_whole(input).map_or(Probed::Unrecognised, Probed::Format)
            } else {
                triergon::probe(input)
            };
            more = matches!(probed, Probed::Need(_));
            let (verdict, width) = format(probed);
            (verdict, width, None)
        }
        Mode::Blocking => match open_seekable(source(), pool) {
            Ok(opened) => {
                let verdict = reader_format(opened.reader());
                check_replay(opened.into_inner(), input, high_water.get(), rows.tracing())?;
                (verdict, 0, Some(input.len()))
            }
            Err(error) => refusal(error, rows.tracing())?,
        },
        Mode::Sequential => match open(source(), pool) {
            Ok(opened) => {
                let verdict = reader_format(opened.reader());
                let consumed = high_water.get();
                check_replay(opened.into_inner(), input, high_water.get(), rows.tracing())?;
                high_water.set(0);
                let mut replay = open(source(), pool)?.into_inner();
                if consumed > 1 {
                    let mut byte = [0];
                    replay.read_exact(&mut byte)?;
                    require(
                        byte == input[..1],
                        "partial replay changed the first source byte",
                    )?;
                }
                let underlying = replay.into_inner();
                require(
                    underlying.cursor.position() == consumed as u64,
                    "detaching the replay moved its underlying source",
                )?;
                check_replay(underlying, &input[consumed..], 0, false)?;
                (verdict, 0, Some(input.len()))
            }
            Err(error) => refusal(error, rows.tracing())?,
        },
    };
    let words = [
        verdict,
        width,
        // Bytes mode: whether the prefix asks for more bytes. The adapters: a replay.
        u64::from(replay.is_some() || more),
        replay.map_or(0, |length| length as u64),
    ];
    let words = &words[..if replay.is_some() { 4 } else { 3 }];
    rows.row(3, words)?;
    if matches!(mode, Mode::Sequential)
        && verdict == 6
        && let Some(Error::Unsupported(detail)) = read_movie(source(), pool, rows)?
        && proof
    {
        rows.outcome.unsupported = Some(detail);
    }
    Ok(())
}

/// Reads an ISO BMFF movie from a sequential source through the facade's adapter: one
/// record of kind 5 per track (its `track_ID` and time base), one of kind 4 per packet
/// (track, size, presentation and decode time, with the payload), and one of kind 6
/// that is 0 where the source was read to its end and 1 where the read was refused or
/// failed. Returns the error that ended the read.
fn read_movie(source: Reads<'_>, pool: &Budget, rows: &mut Rows<'_>) -> Result<Option<Error>> {
    let mut movie = open(source, pool)?;
    let ended = loop {
        match movie.next_event() {
            Ok(Some(Event::Packet(packet))) => {
                let AnyPacket::Isobmff(_) = &packet else {
                    return Err("the facade returned a packet of another format".into());
                };
                let fields @ [track, len, pts, dts] = words![
                    packet.track().0,
                    packet.payload().len(),
                    packet.pts().unwrap_or(i64::MIN),
                    packet.dts().unwrap_or(i64::MIN)
                ];
                rows.row_as(4, &fields, packet.payload(), || {
                    format!("4 {track} {len} {pts} {dts}")
                })?;
            }
            Ok(Some(Event::Other(AnyOther::Isobmff(ReaderEvent::Movie)))) => {
                let AnyReader::Isobmff(reader) = movie.reader() else {
                    return Err("the facade opened a reader of another format".into());
                };
                for track in reader.tracks() {
                    let header = track.header();
                    rows.row(5, &words![header.track_id, 1_u64, header.timescale])?;
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => break None,
            Err(error) => break Some(error),
        }
    };
    rows.row(6, &words![ended.is_some()])?;
    if let Some(error) = &ended
        && rows.tracing()
    {
        eprintln!("{error:?}");
    }
    Ok(ended)
}

fn check_replay(
    mut source: impl Read,
    mut expected: &[u8],
    consumed: usize,
    trace: bool,
) -> Result {
    if trace {
        eprintln!("probe consumed {consumed} bytes before handoff");
    }
    let mut buffer = [0; 4096];
    while !expected.is_empty() {
        let count = expected.len().min(buffer.len());
        source.read_exact(&mut buffer[..count])?;
        require(
            buffer[..count] == expected[..count],
            "probe handoff changed the source prefix",
        )?;
        expected = &expected[count..];
    }
    require(
        source.read(&mut buffer)? == 0,
        "probe handoff extended the source prefix",
    )
}

fn refusal(error: Error, trace: bool) -> Result<(u64, u64, Option<usize>)> {
    let supported = matches!(
        error,
        Error::Unsupported(_)
            | Error::Invalid(_)
            | Error::Truncated
            | Error::Policy(_)
            | Error::Limit { .. }
    );
    if !supported {
        return Err(error.into());
    }
    if trace {
        if error == Error::Unsupported("source format not recognised") {
            eprintln!("probe refusal: {error}");
        } else {
            eprintln!("{error:?}");
        }
    }
    Ok((0, 0, None))
}

fn format(value: Probed) -> (u64, u64) {
    let Probed::Format(format) = value else {
        return (0, 0);
    };
    match format {
        SourceFormat::Flac => (1, 0),
        SourceFormat::MpegAudio => (2, 0),
        SourceFormat::Adts => (3, 0),
        SourceFormat::Ac3 => (4, 0),
        SourceFormat::Matroska => (5, 0),
        SourceFormat::Isobmff => (6, 0),
        SourceFormat::Ogg => (7, 0),
        SourceFormat::Ts => (8, 188),
        SourceFormat::M2ts => (8, 192),
    }
}

fn reader_format(reader: &AnyReader) -> u64 {
    match reader {
        AnyReader::Flac(_) => 1,
        AnyReader::MpegAudio(_) => 2,
        AnyReader::Adts(_) => 3,
        AnyReader::Ac3(_) => 4,
        AnyReader::Matroska(_) => 5,
        AnyReader::Isobmff(_) => 6,
        AnyReader::Ogg(_) => 7,
        AnyReader::MpegTs(_) => 8,
    }
}
