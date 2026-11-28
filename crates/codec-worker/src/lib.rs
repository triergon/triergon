#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![warn(
    missing_docs,
    missing_debug_implementations,
    unreachable_pub,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used
)]
#![expect(
    clippy::expect_used,
    reason = "a missing argument, an unreadable input or a failed write ends the worker with status 101, which the fuzz campaigns read as a crash"
)]
#![expect(
    clippy::print_stdout,
    reason = "the decoder worker speaks the harness protocol on stdout"
)]
#![expect(
    clippy::print_stderr,
    reason = "decoder refusals and the memory-mode digest are reported on stderr"
)]

// The elementary-stream splitting follows the harness parser so both decode the
// same units. Consumers frame access units with triergon-framing.
mod aac_access_units;
mod isobmff_packets;
pub mod packets;

use std::io::Write;
use triergon::{Budget, ContainerReader, MediaKind, PacketInfo, open_sequential};
use triergon_codec::{AudioDecoder, AudioFrame, DownmixLevels, VideoDecoder};
use triergon_harness_protocol::interleaved::InterleavedDigest;
use triergon_harness_runner::{BenchLine, Boundary, Timer};
use triergon_pixel::letterbox::{Canvas, Scaler};
use triergon_session::mix::Downmix;
use triergon_session::{AudioCodec, TrackDecoder, VideoCodec};

/// A refused access unit as a `decode error` line prints it: the `Debug` form of the
/// decoder's own error. It has no `Debug` of its own, which lets every such error
/// convert to it.
struct Refusal(String);

impl<E: std::fmt::Debug> From<E> for Refusal {
    fn from(error: E) -> Self {
        Refusal(format!("{error:?}"))
    }
}

/// A refused H.264 or HEVC access unit as a `decode error` line prints it. The video
/// lanes' recorded diagnostics name the invalid-data and limit classes `InvalidData` and
/// `ResourceLimit`; every other error, like every audio refusal, prints its `Debug` form.
struct VideoRefusal(String);

impl From<triergon_codec::DecodeError> for VideoRefusal {
    fn from(error: triergon_codec::DecodeError) -> Self {
        use triergon_codec::DecodeError;

        Self(match error {
            DecodeError::Invalid(detail) => format!("InvalidData({detail:?})"),
            DecodeError::Policy(detail) => format!("ResourceLimit({detail:?})"),
            _ => format!("{error:?}"),
        })
    }
}

#[derive(Default)]
struct Output {
    frames: u64,
    bytes: u64,
    digest: InterleavedDigest,
    raw: Option<std::io::BufWriter<std::fs::File>>,
    aac_speakers: Option<([u8; 8], usize)>,
}
impl Output {
    fn emit(&mut self, bytes: &[u8]) {
        self.digest.update(bytes);
        self.frames += 1;
        self.bytes += bytes.len() as u64;
        if let Some(raw) = self.raw.as_mut() {
            raw.write_all(bytes).expect("raw output");
        }
    }
}

/// Annex-B access units, streamed to `each` without an index: a new unit starts
/// at an AUD/SPS/PPS/SEI (H.264) or VPS/SPS/PPS/AUD/prefix SEI (HEVC) after a coded
/// slice, or at a slice that begins a new picture (first_mb_in_slice == 0 /
/// first_slice_segment flag).
fn access_units<'a>(data: &'a [u8], hevc: bool, mut each: impl FnMut(&'a [u8])) {
    let mut unit_start = None;
    let mut has_slice = false;
    let mut i = 0;
    while i + 3 <= data.len() {
        if !(data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1) {
            i += 1;
            continue;
        }
        let begin = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
        let payload = i + 3;
        i = payload;
        let Some(&header) = data.get(payload) else {
            break;
        };
        let (starts_unit, is_slice) = if hevc {
            let kind = header >> 1 & 0x3f;
            let first_slice = data.get(payload + 2).is_some_and(|b| b & 0x80 != 0);
            match kind {
                0..=31 => (first_slice, true),
                32..=35 | 39 => (true, false),
                _ => (false, false),
            }
        } else {
            let kind = header & 0x1f;
            let first_mb = data.get(payload + 1).is_some_and(|b| b & 0x80 != 0);
            match kind {
                1 | 5 => (first_mb, true),
                6..=9 => (true, false),
                _ => (false, false),
            }
        };
        if starts_unit && has_slice {
            if let Some(start) = unit_start {
                each(&data[start..begin]);
            }
            unit_start = Some(begin);
            has_slice = false;
        }
        if unit_start.is_none() {
            unit_start = Some(begin);
        }
        has_slice |= is_slice;
    }
    if let Some(start) = unit_start {
        each(&data[start..]);
    }
}

fn video(codec: VideoCodec, data: &[u8], out: &mut Output) {
    let mut decoder: Box<dyn VideoDecoder<Error = VideoRefusal>> = match codec {
        VideoCodec::H264 => triergon_codec_h264::Decoder::new().boxed(),
        VideoCodec::Hevc => triergon_codec_hevc::Decoder::new().boxed(),
    };
    let mut scaler = Scaler::default();
    let mut rgba = vec![0_u8; Canvas::default().bytes()];
    let mut n = 0;
    access_units(data, codec == VideoCodec::Hevc, |unit| {
        if let Err(error) = decoder.send(unit, Some(n)) {
            eprintln!("decode error: {}", error.0);
        }
        n += 1;
        while let Some(view) = decoder.receive() {
            scaler.letterbox(&view, &mut rgba);
            out.emit(&rgba);
        }
    });
    decoder.flush();
    while let Some(view) = decoder.receive() {
        scaler.letterbox(&view, &mut rgba);
        out.emit(&rgba);
    }
}

/// DTS core frame length from its header, as the reference parser reads it.
fn dts_frame_len(data: &[u8]) -> Option<usize> {
    // 16-bit big-endian core sync (the selected feed); FSIZE+1 bytes.
    if data.len() < 10 || data[..4] != [0x7f, 0xfe, 0x80, 0x01] {
        return None;
    }
    let v = u64::from_be_bytes(data[..8].try_into().ok()?);
    Some(((v >> 4) & 0x3fff) as usize + 1)
}

/// Elementary-stream frames, streamed to `each` without an index.
fn audio_units<'a>(codec: AudioCodec, data: &'a [u8], mut each: impl FnMut(&'a [u8])) {
    let mut at = 0;
    while at < data.len() {
        let rest = &data[at..];
        let len = match codec {
            AudioCodec::Ac3 | AudioCodec::Eac3 => triergon_codec_ac3::access_unit_len(rest).ok(),
            AudioCodec::Aac => triergon_codec_aac::AdtsHeader::parse(rest)
                .ok()
                .map(|h| h.frame_length),
            AudioCodec::Dts => dts_frame_len(rest),
            AudioCodec::Flac | AudioCodec::Opus | AudioCodec::Vorbis | AudioCodec::MpegAudio => {
                unreachable!("file-format lanes read through their container")
            }
        };
        match len {
            Some(len) if len > 0 && len <= rest.len() => {
                each(&rest[..len]);
                at += len;
            }
            // A truncated final frame still reaches the decoder, which decides
            // (as the reference parser hands it over too).
            Some(_) => {
                each(rest);
                break;
            }
            None => at += 1,
        }
    }
}

fn audio(codec: AudioCodec, data: &[u8], out: &mut Output) {
    let decoder: Box<dyn AudioDecoder<Error = Refusal>> = match codec {
        AudioCodec::Ac3 | AudioCodec::Eac3 => triergon_codec_ac3::Decoder::new()
            .with_policy(triergon_codec_ac3::compat::ffmpeg::Policy::Reference)
            .boxed(),
        AudioCodec::Aac => triergon_codec_aac::Decoder::new().boxed(),
        AudioCodec::Dts => triergon_codec_dca::Decoder::new().boxed(),
        AudioCodec::Flac | AudioCodec::Opus | AudioCodec::Vorbis | AudioCodec::MpegAudio => {
            unreachable!("file-format lanes read through their container")
        }
    };
    decode_audio_units(codec, data, out, decoder);
}

#[inline(always)]
fn decode_audio_units(
    codec: AudioCodec,
    data: &[u8],
    out: &mut Output,
    mut decoder: Box<dyn AudioDecoder<Error = Refusal>>,
) {
    let mut frame = AudioFrame::default();
    let mut downmix = Downmix::default();
    let mut pcm = Vec::new();
    let mut bytes = Vec::new();
    // The mix is written out here rather than through `emit_mixed`: the call cost 30%
    // more instructions on a DTS core with an XLL extension.
    audio_units(codec, data, |unit| match decoder.decode(unit, &mut frame) {
        Ok(_) if frame.samples_per_channel == 0 => {}
        Ok(levels) => {
            pcm.clear();
            downmix.mix(&frame, levels.unwrap_or_default(), &mut pcm);
            bytes.clear();
            bytes.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
            out.emit(&bytes);
        }
        Err(error) => eprintln!("decode error: {}", error.0),
    });
}

/// A file-format lane: the first audio track of the file, decoded with its trims and
/// mixed to stereo s16 like the elementary lanes. The file is read sequentially, as the
/// reference reads its piped input.
fn file_audio(data: &[u8], out: &mut Output) {
    let pool = Budget::new(256 << 20).expect("pool");
    let mut source = open_sequential(data, &pool).expect("open");
    let mut decoder: Option<(triergon::TrackId, TrackDecoder)> = None;
    let mut frame = AudioFrame::default();
    let mut downmix = Downmix::default();
    let (mut pcm, mut bytes) = (Vec::new(), Vec::new());
    while let Some(packet) = source.next_packet().expect("read") {
        let (track, decoder) = decoder.get_or_insert_with(|| {
            let reader = source.reader();
            let track = (0..reader.track_count())
                .filter_map(|index| reader.track(index))
                .find(|track| track.kind() == MediaKind::Audio)
                .expect("an audio track");
            (track.id(), TrackDecoder::new(track).expect("decoder"))
        });
        if packet.track() != *track {
            continue;
        }
        let decoded = decoder.decode(&packet, &mut frame).map_err(Refusal::from);
        emit_mixed(decoded, &frame, &mut downmix, &mut pcm, &mut bytes, out);
    }
    if let Some((_, decoder)) = decoder.as_mut() {
        let flushed = decoder.flush(&mut frame).map(|()| None);
        emit_mixed(
            flushed.map_err(Refusal::from),
            &frame,
            &mut downmix,
            &mut pcm,
            &mut bytes,
            out,
        );
    }
}

/// Mix one decode result to stereo s16 and emit it.
fn emit_mixed(
    decoded: Result<Option<DownmixLevels>, Refusal>,
    frame: &AudioFrame,
    downmix: &mut Downmix,
    pcm: &mut Vec<i16>,
    bytes: &mut Vec<u8>,
    out: &mut Output,
) {
    match decoded {
        Ok(_) if frame.samples_per_channel == 0 => {}
        Ok(levels) => {
            pcm.clear();
            downmix.mix(frame, levels.unwrap_or_default(), pcm);
            bytes.clear();
            bytes.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
            out.emit(bytes);
        }
        Err(error) => eprintln!("decode error: {}", error.0),
    }
}

/// The operations a worker binary serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operations {
    /// Every decode operation, and the `packets` and `seek` reader commands.
    All,
    /// The AAC decode operations: `audio-aac` and the access-unit operations.
    Aac,
}

impl Operations {
    fn serve(self, op: &str) -> bool {
        self == Operations::All
            || matches!(
                op,
                "audio-aac" | aac_access_units::OPERATION | aac_access_units::COMPAT_OPERATION
            )
    }
}

fn run(op: &str, data: &[u8], out: &mut Output) {
    match op {
        "video-h264" => video(VideoCodec::H264, data, out),
        "video-hevc" => video(VideoCodec::Hevc, data, out),
        "audio-ac3" => audio(AudioCodec::Ac3, data, out),
        "audio-eac3" => audio(AudioCodec::Eac3, data, out),
        "audio-aac" => audio(AudioCodec::Aac, data, out),
        aac_access_units::OPERATION | aac_access_units::COMPAT_OPERATION => {
            use triergon_session::compat::aac::Policy;
            let layout = if op == aac_access_units::OPERATION {
                Policy::Specification
            } else {
                Policy::ConventionalSurround
            };
            if let Err(error) = aac_access_units::decode(data, layout, out) {
                eprintln!("{error}");
                std::process::exit(2);
            }
        }
        "audio-dts" => audio(AudioCodec::Dts, data, out),
        "audio-flac" | "audio-mp3" | "audio-vorbis" | "audio-opus" => file_audio(data, out),
        _ => {
            eprintln!("unknown operation {op}");
            std::process::exit(2);
        }
    }
}

/// Run the worker binary `name`, which serves `operations`, on the process arguments.
pub fn main(name: &str, operations: Operations) {
    let args: Vec<String> = std::env::args().collect();
    if operations == Operations::All
        && let Some(result) = reader_command(&args)
    {
        if let Err(error) = result {
            eprintln!("{error}");
            std::process::exit(2);
        }
        return;
    }

    let (op, kind, input) = decode_arguments(&args, name, operations);
    let data = decode_input(op, input);
    match DecodeMode::parse(kind) {
        Some(DecodeMode::Bench) => bench(op, &data, args.get(3)),
        Some(DecodeMode::Memory) => memory(op, &data),
        Some(DecodeMode::Fold) => fold(op, &data),
        Some(DecodeMode::Raw) => raw(op, &data, args.get(3), args.get(4..).unwrap_or_default()),
        None => {
            eprintln!("unknown mode {kind}");
            std::process::exit(2);
        }
    }
}

fn reader_command(args: &[String]) -> Option<Result<(), String>> {
    match args {
        [_, command, format, path, seek @ ..] if command == "packets" && seek.len() <= 1 => {
            Some(packets::run(format, path, seek.first().map(String::as_str)))
        }
        [_, command, format, path, track, seconds, policy] if command == "seek" => Some(
            packets::Seek::parse(track, seconds, policy)
                .and_then(|seek| packets::seek(format, path, &seek)),
        ),
        _ => None,
    }
}

fn decode_arguments<'a>(
    args: &'a [String],
    name: &str,
    operations: Operations,
) -> (&'a str, &'a str, &'a str) {
    let Some((op, kind)) = args.get(1).and_then(|a| a.rsplit_once('-')) else {
        eprintln!(
            "usage: {name} KIND-CODEC-bench FILE ITERATIONS | KIND-CODEC-memory FILE | KIND-CODEC-raw FILE OUT | KIND-CODEC-fold FILE{}",
            if operations == Operations::All {
                " | packets FORMAT FILE [TRACK_ID@MICROSECONDS] | seek ogg FILE TRACK SECONDS exact|preroll"
            } else {
                ""
            }
        );
        std::process::exit(2);
    };
    if !operations.serve(op) {
        eprintln!("{name}: unknown operation {op}");
        std::process::exit(2);
    }
    (op, kind, args.get(2).expect("input"))
}

fn decode_input(op: &str, input: &str) -> Vec<u8> {
    if matches!(
        op,
        aac_access_units::OPERATION | aac_access_units::COMPAT_OPERATION
    ) {
        aac_access_units::load(input).unwrap_or_else(|error| {
            eprintln!("{input}: {error}");
            std::process::exit(1);
        })
    } else {
        std::fs::read(input).expect("input")
    }
}

fn bench(op: &str, data: &[u8], iterations: Option<&String>) {
    let iterations: u32 = iterations.expect("iterations").parse().expect("iterations");
    // One streaming digest spans all iterations, including blocks that straddle a decode boundary.
    let mut out = Output::default();
    let start = Timer::start(true);
    for _ in 0..iterations {
        run(op, data, &mut out);
    }
    let line = BenchLine::with_schema(
        u64::from(iterations),
        start.elapsed().as_nanos(),
        (out.frames, out.bytes, out.digest.finish()),
    );
    println!("{line}");
}

fn memory(op: &str, data: &[u8]) {
    let mut out = Output::default();
    let mut stdout = std::io::stdout().lock();
    Boundary::Begin.mark(&mut stdout).expect("stdout");
    run(op, data, &mut out);
    Boundary::End.mark(&mut stdout).expect("stdout");
    // The memory line carries counts, while the separately graded digest goes to stderr.
    writeln!(
        stdout,
        "{{\"packets\":{},\"bytes\":{}}}",
        out.frames, out.bytes
    )
    .expect("stdout");
    eprintln!("{{\"digest\":{}}}", out.digest.finish());
}

fn fold(op: &str, data: &[u8]) {
    let mut out = Output::default();
    run(op, data, &mut out);
    println!(
        "{{\"packets\":{},\"bytes\":{},\"digest\":{}}}",
        out.frames,
        out.bytes,
        out.digest.finish()
    );
}

fn raw(op: &str, data: &[u8], path: Option<&String>, options: &[String]) {
    let mut out = Output {
        raw: Some(std::io::BufWriter::new(
            std::fs::File::create(path.expect("output")).expect("raw output"),
        )),
        ..Output::default()
    };
    match options {
        [] => run(op, data, &mut out),
        [flag, policy] if op == "audio-aac" && flag == "--extensions" && policy == "reference" => {
            use triergon_codec_aac::compat::ffmpeg::extensions::Policy;
            let decoder = triergon_codec_aac::Decoder::new()
                .with_extension_policy(Policy::Reference)
                .boxed();
            decode_audio_units(AudioCodec::Aac, data, &mut out, decoder);
        }
        _ => {
            eprintln!("unknown raw output options");
            std::process::exit(2);
        }
    }
    out.raw.take().expect("raw").flush().expect("raw flush");
    print!(
        "{{\"packets\":{},\"bytes\":{},\"digest\":{}",
        out.frames,
        out.bytes,
        out.digest.finish()
    );
    if let Some((speakers, channels)) = out.aac_speakers {
        print!(",\"speakers\":{:?}", &speakers[..channels]);
    }
    println!("}}");
}

enum DecodeMode {
    Bench,
    Memory,
    Fold,
    Raw,
}

impl DecodeMode {
    fn parse(kind: &str) -> Option<Self> {
        Some(match kind {
            "bench" => Self::Bench,
            "memory" => Self::Memory,
            "fold" => Self::Fold,
            "raw" => Self::Raw,
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::VideoRefusal;
    use triergon_codec_h264::DecodeError as H264;
    use triergon_codec_hevc::DecodeError as Hevc;

    #[test]
    fn video_refusals_use_the_trace_error_names() {
        for (error, expected) in [
            (
                VideoRefusal::from(H264::Invalid("ref_idx beyond reference list")),
                r#"InvalidData("ref_idx beyond reference list")"#,
            ),
            (
                VideoRefusal::from(Hevc::Invalid("bitstream overrun")),
                r#"InvalidData("bitstream overrun")"#,
            ),
            (
                VideoRefusal::from(H264::Policy("too many slices")),
                r#"ResourceLimit("too many slices")"#,
            ),
            (
                VideoRefusal::from(Hevc::Policy("picture size")),
                r#"ResourceLimit("picture size")"#,
            ),
        ] {
            assert_eq!(error.0, expected);
        }
    }
}
