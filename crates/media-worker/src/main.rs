//! The Matroska comparison worker: the traces, folds, timings and memory windows
//! the harness compares with the reference. Serialization and process startup stay
//! outside timed work.
#![deny(unsafe_code)]
#![cfg_attr(not(test), no_main)]
mod catalogue;
#[cfg(test)]
#[path = "../../matroska/tests/support/ebml.rs"]
mod ebml_kit;
use std::{
    ffi::OsStr,
    fmt::{self, Display, Write as _},
    io::{self, Cursor, Read},
    process::ExitCode,
    sync::atomic::AtomicBool,
};
use triergon_harness_protocol::{
    digest::{fold, fold_bytes},
    hex, quoted,
};
use triergon_harness_runner::{BenchLine, Boundary, Timer, command, read_input};
use triergon_matroska::BlockingSource;
use triergon_matroska::compat::seek::at_block_start;
use triergon_matroska::reference_trace::seek_initial_trim;
use triergon_matroska::timing::ExactTime;
use triergon_matroska::{BlockingReader as Demuxer, Limits, Track, compat::clock::packet_timing};

/// The error a mode reports on stderr before the worker exits with failure.
type Error = Box<dyn std::error::Error>;
type Outcome = Result<(), Error>;

fn worker_limits() -> Limits {
    Limits {
        tracks: u64::BITS as usize,
        ..Limits::default()
    }
}

/// A reader whose packets share their input windows (`SharedBounded`); the library
/// default is `OwnedExact`.
fn open_shared<R: Read>(source: R) -> triergon_matroska::Result<Demuxer<R>> {
    Demuxer::open(
        BlockingSource::stream(source)
            .with_payload_ownership(triergon_matroska::PayloadOwnership::SharedBounded),
        worker_limits(),
    )
}

/// A seekable reader over the whole input, held as one charged allocation that the
/// packets share.
fn open_owned(
    data: Vec<u8>,
) -> triergon_matroska::Result<Demuxer<Cursor<triergon_core::OwnedInputBytes>>> {
    let limits = worker_limits();
    let pool = triergon_core::Budget::new(limits.live_storage_bytes)?;
    let source =
        triergon_core::OwnedInputBytes::try_from_vec(&pool, data).map_err(|error| error.error)?;
    Demuxer::open(
        BlockingSource::owned(source)
            .with_payload_ownership(triergon_matroska::PayloadOwnership::SharedBounded),
        limits,
    )
}

/// The reference's codec name for a CodecID, or the CodecID itself.
fn codec(s: &str) -> &str {
    match s {
        "V_MPEG4/ISO/AVC" => "h264",
        "V_MPEGH/ISO/HEVC" => "hevc",
        "A_AAC" => "aac",
        "A_AC3" => "ac3",
        "A_EAC3" => "eac3",
        "A_VORBIS" => "vorbis",
        "A_OPUS" => "opus",
        "A_PCM/INT/LIT" => "pcm_s16le",
        "S_TEXT/UTF8" => "subrip",
        "S_TEXT/ASS" => "ass",
        "S_VOBSUB" => "dvd_subtitle",
        _ => s,
    }
}

#[inline(always)]
fn audio_parameters(track: &Track) -> (u64, f64) {
    if track.kind == Track::AUDIO {
        (track.channels, track.sample_rate)
    } else {
        (0, 0.0)
    }
}

/// `ns` nanoseconds as a rounded count of samples at an integral `rate` in Hz.
fn sample_count(ns: u64, rate: f64) -> Result<u64, Error> {
    if rate.fract() != 0.0 || !(1.0..=u32::MAX as f64).contains(&rate) {
        return Err("unsupported sample-trim rate".into());
    }
    Ok(u64::try_from(
        (u128::from(ns) * u128::from(rate as u32) + 500_000_000) / 1_000_000_000,
    )?)
}
/// The samples to trim from the start and end of a packet: the CodecDelay on a
/// track's `first` packet, then negative or positive DiscardPadding.
fn trims(track: &Track, p: &triergon_matroska::Packet, first: bool) -> Result<(u64, u64), Error> {
    let mut start = if first && track.kind == Track::AUDIO {
        // Opus pre-skip is expressed in 48 kHz samples (RFC 7845 §5.1).
        let rate = if track.codec == "A_OPUS" {
            48_000.0
        } else {
            track.sample_rate
        };
        sample_count(track.codec_delay_ns, rate)?
    } else {
        0
    };
    let padding = p.discard_padding_ns;
    if padding == 0 {
        return Ok((start, 0));
    }
    let samples = sample_count(padding.unsigned_abs(), track.sample_rate)?;
    if padding < 0 {
        start = start.checked_add(samples).ok_or("sample trim overflow")?;
        Ok((start, 0))
    } else {
        Ok((start, samples))
    }
}

/// A reader that returns at most `maximum` bytes per call.
struct Short<R> {
    inner: R,
    maximum: usize,
}
impl<R: Read> Read for Short<R> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = b.len().min(self.maximum);
        self.inner.read(&mut b[..n])
    }
}

fn separate(out: &mut String, following: bool) {
    if following {
        out.push(',');
    }
}

struct JsonScalar<T>(Option<T>);

impl<T: Display> Display for JsonScalar<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(value) => value.fmt(f),
            None => f.write_str("null"),
        }
    }
}

/// An exact time as a JSON rational, or `null`.
fn exact(value: Option<ExactTime>) -> String {
    value.map_or("null".into(), |t| {
        format!(
            "{{\"numerator\":{},\"denominator\":{}}}",
            t.numerator(),
            t.denominator()
        )
    })
}

/// Every packet's track and exact source time.
fn trace_source<R: Read>(mut demux: Demuxer<R>) -> Outcome {
    let mut out = String::from("{\"schema\":1,\"packets\":[");
    let mut first = true;
    while let Some(p) = demux.next_packet(&AtomicBool::new(false))? {
        separate(&mut out, !std::mem::replace(&mut first, false));
        let t = p.timing.source()?;
        write!(
            out,
            "{{\"track\":{},\"pts\":{},\"duration\":{}}}",
            p.track,
            exact(t.pts),
            exact(t.duration)
        )?;
    }
    out.push_str("]}");
    println!("{out}");
    Ok(())
}

// The decoder-input view omits empty PCM packets that carry no sample trim.
// Side-only PCM packets and other codecs remain visible in that view.
// The default trace retains every source packet.
fn decoder_packet(track: &Track, packet: &triergon_matroska::Packet) -> bool {
    !(track.kind == Track::AUDIO
        && track.codec == "A_PCM/INT/LIT"
        && packet.data.is_empty()
        && packet.discard_padding_ns == 0)
}

/// Every track's raw TrackEntry and source colour fields.
fn trace_colour_source<R: Read>(d: Demuxer<R>) -> Outcome {
    let mut out = String::from("{\"schema\":1,\"tracks\":[");
    for (i, t) in d.tracks().iter().enumerate() {
        separate(&mut out, i != 0);
        write!(
            out,
            "{{\"raw_track\":{},\"colour\":",
            quoted(&hex(&t.source_metadata))
        )?;
        if let Some(c) = t.colour {
            let integers = [
                Some(c.matrix_coefficients),
                Some(c.bits_per_channel),
                c.chroma_subsampling[0],
                c.chroma_subsampling[1],
                c.cb_subsampling[0],
                c.cb_subsampling[1],
                Some(c.chroma_siting[0]),
                Some(c.chroma_siting[1]),
                Some(c.range),
                Some(c.transfer_characteristics),
                Some(c.primaries),
                c.max_cll,
                c.max_fall,
            ];
            out.push_str("{\"integers\":[");
            for (i, v) in integers.iter().enumerate() {
                separate(&mut out, i != 0);
                write!(out, "{}", JsonScalar(*v))?;
            }
            out.push_str("],\"mastering\":");
            if let Some(m) = c.mastering {
                out.push('[');
                for (i, v) in m
                    .chromaticity
                    .into_iter()
                    .chain([m.luminance_max, m.luminance_min])
                    .enumerate()
                {
                    separate(&mut out, i != 0);
                    out.push_str(
                        &v.map_or("null".into(), |v| quoted(&format!("{:016x}", v.to_bits()))),
                    );
                }
                out.push(']');
            } else {
                out.push_str("null");
            }
            out.push('}');
        } else {
            out.push_str("null");
        }
        out.push('}');
    }
    out.push_str("]}");
    println!("{out}");
    Ok(())
}

// Both openers bound the track index to the bitmap.
fn first_packet(seen: &mut u64, track: usize) -> bool {
    let bit = 1 << track;
    let first = *seen & bit == 0;
    *seen |= bit;
    first
}

/// The demux trace: tracks, then every packet in the reference's clock with its
/// sample trims and payload, under `view`. `initial_trim` applies CodecDelay to each
/// track's first packet.
fn trace<R: Read>(mut d: Demuxer<R>, initial_trim: bool, view: View) -> Result<String, Error> {
    let catalogue = view == View::Catalogue;
    let mut out = format!(
        "{{\"schema\":{},\"operation\":{},\"tracks\":[",
        if catalogue { 2 } else { 1 },
        quoted(if catalogue {
            "container-catalogue-demux-v1"
        } else {
            "container-demux-v1"
        })
    );
    for (n, t) in d.tracks().iter().enumerate() {
        separate(&mut out, n != 0);
        let (channels, sample_rate) = audio_parameters(t);
        write!(
            out,
            "{{\"codec\":{},\"kind\":{},\"private\":{},\"width\":{},\"height\":{},\"channels\":{},\"sample_rate\":{},\"default\":{},\"forced\":{}",
            quoted(codec(&t.codec)),
            t.kind,
            quoted(&hex(&t.codec_private)),
            t.width,
            t.height,
            channels,
            sample_rate,
            t.default,
            t.forced
        )?;
        if !catalogue {
            write!(
                out,
                ",\"language\":{},\"name\":{}",
                quoted(&t.language),
                quoted(&t.name)
            )?;
        }
        if view.colour() {
            write!(
                out,
                ",\"colour\":{:?}",
                t.colour.unwrap_or_default().trace_fields()?
            )?;
        }
        out.push('}');
    }
    out.push_str("],\"packets\":[");
    let cancel = AtomicBool::new(false);
    let mut first = true;
    let mut seen = 0;
    while let Some(p) = d.next_packet(&cancel)? {
        if view == View::Codec && !decoder_packet(&d.tracks()[p.track], &p) {
            continue;
        }
        let clock = packet_timing(p.timing)?;
        separate(&mut out, !std::mem::replace(&mut first, false));
        let track = &d.tracks()[p.track];
        let initial = initial_trim && first_packet(&mut seen, p.track);
        let (start_trim, end_trim) = trims(track, &p, initial)?;
        write!(
            out,
            "{{\"track\":{},\"pts_ns\":{},\"dts_ns\":null,\"duration_ns\":{},\"key\":{},\"trim_start_samples\":{},\"trim_end_samples\":{},\"payload\":{}}}",
            p.track,
            JsonScalar(clock.pts.map(ExactTime::rounded_ns).transpose()?),
            JsonScalar(
                clock
                    .duration
                    .map(ExactTime::rounded_duration_ns)
                    .transpose()?
            ),
            p.keyframe,
            start_trim,
            end_trim,
            quoted(&hex(&p.data))
        )?;
        if out.len() > 128 * 1024 * 1024 {
            return Err("trace size limit".into());
        }
    }
    out.push(']');
    if catalogue {
        catalogue::CatalogueView::new(&d)?.output(Some(&mut out), &mut 0)?;
    }
    out.push('}');
    Ok(out)
}

/// Demuxes the input `iterations` times, seeking to a block start when requested.
// Reuse the input between repetitions and fold their packets into the reference's cumulative digest.
#[expect(
    clippy::redundant_closure_for_method_calls,
    reason = "method paths change this measured loop's code"
)]
fn run(
    data: &mut Vec<u8>,
    iterations: u32,
    seek: Option<i64>,
    view: View,
) -> Result<(u64, u64, u64), Error> {
    let mut packets = 0;
    let mut bytes = 0;
    let mut digest = 0_u64;
    let cancel = AtomicBool::new(false);
    for _ in 0..iterations {
        let mut d = open_owned(std::mem::take(data))?;
        let initial_trim = if let Some(target) = seek {
            let landing = at_block_start(&mut d, 0, target, &cancel)?;
            seek_initial_trim(&d, 0, &landing)?
        } else {
            true
        };
        for t in d.tracks() {
            fold_bytes(&mut digest, codec(&t.codec).as_bytes());
            fold_bytes(&mut digest, &t.codec_private);
            if view != View::Catalogue {
                fold_bytes(&mut digest, t.language.as_bytes());
                fold_bytes(&mut digest, t.name.as_bytes());
            }
            let (channels, sample_rate) = audio_parameters(t);
            for value in [
                t.kind,
                t.width,
                t.height,
                channels,
                sample_rate as u64,
                u64::from(t.default),
                u64::from(t.forced),
            ] {
                fold(&mut digest, value);
            }
            if view.colour() {
                for value in t.colour.unwrap_or_default().trace_fields()? {
                    fold(&mut digest, value as u64);
                }
            }
        }
        let mut seen = 0;
        while let Some(p) = d.next_packet(&cancel)? {
            if view == View::Codec && !decoder_packet(&d.tracks()[p.track], &p) {
                continue;
            }
            packets += 1;
            bytes += p.data.len() as u64;
            fold_bytes(&mut digest, &p.data);
            let time = packet_timing(p.timing)?;
            let initial = initial_trim && first_packet(&mut seen, p.track);
            let (trim_start, trim_end) = trims(&d.tracks()[p.track], &p, initial)?;
            for value in [
                p.track as u64,
                time.pts
                    .map(|p| p.rounded_ns())
                    .transpose()?
                    .unwrap_or(i64::MIN) as u64,
                i64::MIN as u64,
                time.duration
                    .map(|d| d.rounded_duration_ns())
                    .transpose()?
                    .unwrap_or(0),
                u64::from(p.keyframe),
                trim_start,
                trim_end,
            ] {
                fold(&mut digest, value);
            }
        }
        if view == View::Catalogue {
            catalogue::CatalogueView::new(&d)?.output(None, &mut digest)?;
        }
        *data = d
            .into_inner()
            .into_inner()
            .try_into_vec()
            .map_err(|_| "completed operation retained its immutable input owner")?;
    }
    Ok((packets, bytes, std::hint::black_box(digest)))
}

#[cfg_attr(test, allow(dead_code, reason = "the test harness supplies main"))]
fn worker_main() -> ExitCode {
    command(None, 1, entry)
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

/// Which packet and metadata fields a comparison includes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Plain,
    /// Only the packets a decoder receives.
    Codec,
    /// The colour fields of each track.
    Colour,
    /// The catalogue in place of track languages and names.
    Catalogue,
}

impl View {
    fn colour(self) -> bool {
        matches!(self, Self::Colour | Self::Catalogue)
    }

    fn of(mode: &str) -> (Self, &str) {
        for (prefix, view) in [
            ("codec-", Self::Codec),
            ("metadata-", Self::Colour),
            ("catalogue-", Self::Catalogue),
        ] {
            if let Some(rest) = mode.strip_prefix(prefix) {
                return (view, rest);
            }
        }
        (Self::Plain, mode)
    }
}

enum Source {
    Catalogue,
    Metadata,
    Trace,
    ShortTrace,
}

const USAGE: &str = "usage: media-worker [codec-|metadata-|catalogue-]trace|trace-short|bench|memory \
    | trace-source|trace-source-short|metadata-source|catalogue-source \
    | seek|seek-trace|playback-seek-trace|seek-bench|seek-memory \
    | inflate|baseline|memory-baseline FILE [CHUNK|ITERATIONS|NS|LIMITS]";

fn entry(args: &[String]) -> Outcome {
    let [mode, path, words @ ..] = args else {
        return Err(USAGE.into());
    };
    let data = read_input(OsStr::new(path))?;
    match mode.as_str() {
        "catalogue-source" => source(Source::Catalogue, data, words),
        "metadata-source" => source(Source::Metadata, data, words),
        "trace-source" => source(Source::Trace, data, words),
        "trace-source-short" => source(Source::ShortTrace, data, words),
        "baseline" => {
            std::hint::black_box(&data);
            println!("{{\"input_bytes\":{}}}", data.len());
            Ok(())
        }
        "seek-trace" => seek_trace(data, words, false),
        "playback-seek-trace" => seek_trace(data, words, true),
        "inflate" => inflate(&data, words),
        "seek" => seek(data, words),
        "seek-bench" => bench(data, words, true, View::Plain),
        "seek-memory" => memory(data, words, Some(true), View::Plain),
        "memory-baseline" => memory(data, words, None, View::Plain),
        other => match View::of(other) {
            (view, "trace") => traced(data, None, view),
            (view, "trace-short") => traced(data, Some(words), view),
            (view, "bench") => bench(data, words, false, view),
            (view, "memory") => memory(data, words, Some(false), view),
            _ => Err(USAGE.into()),
        },
    }
}

// Every mode below runs out of line, so that the dispatch's frame holds none of
// their state and the measured `memory` mode's stack only its own operation's.

#[inline(never)]
fn traced(data: Vec<u8>, short_words: Option<&[String]>, view: View) -> Outcome {
    let line = match short_words {
        None => trace(open_owned(data)?, true, view),
        Some(words) => trace(open_shared(short(&data, words)?)?, true, view),
    }?;
    println!("{line}");
    Ok(())
}

#[inline(never)]
fn source(mode: Source, data: Vec<u8>, words: &[String]) -> Outcome {
    match mode {
        Source::Catalogue => catalogue::source(open_owned(data)?),
        Source::Metadata => trace_colour_source(open_owned(data)?),
        Source::ShortTrace => trace_source(open_shared(short(&data, words)?)?),
        Source::Trace => trace_source(open_owned(data)?),
    }
}

/// The input read at most `CHUNK` bytes per call (the first word).
fn short<'a>(data: &'a Vec<u8>, words: &[String]) -> Result<Short<Cursor<&'a Vec<u8>>>, Error> {
    let n: usize = words.first().ok_or("missing chunk")?.parse()?;
    if n == 0 {
        return Err("zero chunk".into());
    }
    Ok(Short {
        inner: Cursor::new(data),
        maximum: n,
    })
}

fn seek_target(words: &[String], at: usize) -> Result<i64, Error> {
    Ok(words.get(at).ok_or("missing seek target")?.parse()?)
}

#[inline(never)]
fn bench(mut data: Vec<u8>, words: &[String], seek: bool, view: View) -> Outcome {
    let n: u32 = words.first().ok_or("missing iterations")?.parse()?;
    if n == 0 || n > 1_000_000 {
        return Err("invalid iteration count".into());
    }
    let seek = seek.then(|| seek_target(words, 1)).transpose()?;
    let start = Timer::start(true);
    let (packets, bytes, digest) = run(&mut data, n, seek, view)?;
    let ns = start.elapsed().as_nanos();
    let line = BenchLine::with_schema(u64::from(n), ns, (packets, bytes, digest));
    println!("{line}");
    Ok(())
}

#[inline(never)]
fn memory(mut data: Vec<u8>, words: &[String], seek: Option<bool>, view: View) -> Outcome {
    use std::io::Write;
    let mut output = io::stdout().lock();
    Boundary::Begin.mark(&mut output)?;
    let result = match seek {
        None => (0, 0, 0),
        Some(seek) => {
            let seek = seek.then(|| seek_target(words, 0)).transpose()?;
            run(&mut data, 1, seek, view)?
        }
    };
    Boundary::End.mark(&mut output)?;
    writeln!(
        output,
        "{{\"packets\":{},\"bytes\":{},\"digest\":{}}}",
        result.0, result.1, result.2
    )?;
    Ok(())
}

#[inline(never)]
fn seek_trace(data: Vec<u8>, words: &[String], playback: bool) -> Outcome {
    let target = seek_target(words, 0)?;
    let mut demux = open_owned(data)?;
    let cancel = AtomicBool::new(false);
    if words.get(1).is_some_and(|value| value == "after-eof") {
        while demux.next_packet(&cancel)?.is_some() {}
    }
    let landing = if playback {
        demux.seek_for_playback(0, target, &cancel)?
    } else {
        at_block_start(&mut demux, 0, target, &cancel)?
    };
    let initial_trim = seek_initial_trim(&demux, 0, &landing)?;
    println!("{}", trace(demux, initial_trim, View::Plain)?);
    Ok(())
}

#[inline(never)]
fn inflate(data: &[u8], words: &[String]) -> Outcome {
    let limits = triergon_matroska::reference_trace::zlib::InflateLimits {
        output_bytes: words.first().map_or(Ok(16 * 1024 * 1024), |s| s.parse())?,
        expansion_ratio: words.get(1).map_or(Ok(1024), |s| s.parse())?,
        work: words.get(2).map_or(Ok(128 * 1024 * 1024), |s| s.parse())?,
    };
    let bytes = triergon_matroska::reference_trace::zlib::decompress(
        data,
        limits,
        &AtomicBool::new(false),
    )?;
    println!("{}", quoted(&hex(&bytes)));
    Ok(())
}

#[inline(never)]
fn seek(data: Vec<u8>, words: &[String]) -> Outcome {
    let target: i64 = words.first().ok_or("missing seek time")?.parse()?;
    let mut d = open_owned(data)?;
    let cancel = AtomicBool::new(false);
    while d.next_packet(&cancel)?.is_some() {} // Deliberately seek after EOF.
    let track = d
        .tracks()
        .iter()
        .position(|t| t.kind == Track::VIDEO)
        .ok_or("no video")?;
    let receipt = d.seek_previous(track, target, &cancel)?;
    let p = d.next_packet(&cancel)?.ok_or("EOF after seek")?;
    println!(
        "{{\"actual_ns\":{},\"track\":{},\"pts_ns\":{},\"key\":{},\"payload\":{}}}",
        receipt.actual_ns,
        p.track,
        JsonScalar(p.pts_ns),
        p.keyframe,
        quoted(&hex(&p.data))
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ebml_kit::{cluster, element, mkv, simple, track, uint};

    /// The trims of the one packet of an audio track with CodecDelay `delay_ns`.
    fn trims_of(codec: &str, rate: f64, delay_ns: u64, padding_ns: i64) -> (u64, u64) {
        // The entry is written here: the kit's own carries a CodecID, and the reader
        // keeps the first of a repeated element.
        let entry = [
            uint(0xd7, 1),
            uint(0x73c5, 1),
            uint(0x83, Track::AUDIO),
            element(0x86, codec.as_bytes()),
            uint(0x56aa, delay_ns),
            element(0xe1, &element(0xb5, &rate.to_be_bytes())),
        ]
        .concat();
        let group = [
            element(0xa1, &[0x81, 0, 0, 0, 7]),
            element(0x75a2, &padding_ns.to_be_bytes()),
        ]
        .concat();
        let tracks = element(0x1654_ae6b, &element(0xae, &entry));
        let mut reader =
            open_owned(mkv(&[tracks, cluster(0, element(0xa0, &group))].concat())).unwrap();
        let packet = reader
            .next_packet(&AtomicBool::new(false))
            .unwrap()
            .unwrap();
        trims(&reader.tracks()[0], &packet, true).unwrap()
    }

    #[test]
    fn trims_count_codec_delay_and_discard_padding_in_samples() {
        // The delay of Opus counts at 48 kHz whatever the track's rate.
        assert_eq!(trims_of("A_OPUS", 24_000.0, 6_500_000, 0), (312, 0));
        assert_eq!(trims_of("A_AAC", 24_000.0, 6_500_000, 0), (156, 0));
        // Padding at the end trims the end; negative padding adds to the start.
        assert_eq!(trims_of("A_AAC", 24_000.0, 0, 1_000_000), (0, 24));
        assert_eq!(trims_of("A_AAC", 24_000.0, 6_500_000, -1_000_000), (180, 0));
    }

    #[test]
    fn sample_counts_round_and_refuse_a_rate_that_is_not_whole() {
        assert_eq!(sample_count(10_416, 48_000.0).unwrap(), 0);
        assert_eq!(sample_count(10_417, 48_000.0).unwrap(), 1);
        for rate in [0.0, -48_000.0, 0.5, 44_100.5, f64::NAN, f64::INFINITY] {
            assert!(sample_count(1, rate).is_err(), "{rate}");
        }
    }

    #[test]
    fn worker_reads_packets_on_a_track_added_after_the_first_cluster() {
        let tracks = |number| element(0x1654_ae6b, &track(number, Track::AUDIO, &[]));
        let media = |number| cluster(u64::from(number), simple(number, 0, 0x80, &[number]));
        let mut input = mkv(&[tracks(1), media(1), tracks(2), media(2), media(2)].concat());
        let reader = open_owned(input.clone()).unwrap();
        assert_eq!(reader.tracks().len(), 1);
        let (packets, bytes, _) = run(&mut input, 1, None, View::Plain).unwrap();
        assert_eq!((packets, bytes), (3, 3));
        let output = trace(reader, true, View::Plain).unwrap();
        assert_eq!(output.matches(r#""track":0,"#).count(), 1);
        assert_eq!(output.matches(r#""track":1,"#).count(), 2);
        let mut seen = 0;
        assert!(first_packet(&mut seen, worker_limits().tracks - 1));
        assert!(!first_packet(&mut seen, worker_limits().tracks - 1));
    }
}
