//! Harness worker for the capture pipeline. Same command line as
//! the capture build of harness/reference.c:
//!
//! ```text
//!   capture-worker convert  <w> <h> <flip> <frames> <in.rgba> <out.yuv>
//!   capture-worker recon    <w> <h> <flip> <frames> <bitrate> <in.rgba> <out.yuv>
//!   capture-worker pipeline <w> <h> <flip> <frames> <bitrate> <in.rgba> <out.ts>
//!   capture-worker memory   <w> <h> <flip> <frames> <bitrate> <in.rgba>
//!   capture-worker bench    <in.rgba> <iterations> <w> <h> <flip> <frames> <bitrate>
//! ```
//!
//! `bench` takes the harness's timing command line (input and iterations
//! first) and reports totals over its sessions, as every timed worker does.
//! `bench` and `memory` feed every frame's bytes to a hashing sink that keeps
//! nothing, exactly like the reference worker.
#![deny(unsafe_code)]
#![cfg_attr(not(test), no_main)]

use std::io::Write;
use std::process::ExitCode;

use triergon_capture::compat::ffmpeg::open as open_session;
use triergon_capture::{
    CaptureError, FrameRate, Orientation, PictureView, Plane, Session, SessionConfig, Sink,
    SinkError,
};
use triergon_harness_runner::{BenchLine, Boundary, Timer, failed};

struct HashSink {
    hash: u64,
    bytes: u64,
}

impl HashSink {
    fn new() -> HashSink {
        HashSink {
            hash: 0xcbf2_9ce4_8422_2325,
            bytes: 0,
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.hash ^= b as u64;
            self.hash = self.hash.wrapping_mul(0x0000_0100_0000_01B3);
        }
        self.bytes += bytes.len() as u64;
    }
}

impl Sink for HashSink {
    fn send(&mut self, bytes: &[u8]) -> Result<(), SinkError> {
        self.update(bytes);
        Ok(())
    }
}

fn fail(what: &str) -> ExitCode {
    failed(Some("capture-worker"), 2, what)
}

#[derive(PartialEq, Eq)]
enum Operation {
    Convert,
    Recon,
    Pipeline,
    Bench,
    Memory,
}

impl Operation {
    fn parse(name: &str, count: usize) -> Option<Self> {
        Some(match (name, count) {
            ("convert", 8) => Self::Convert,
            ("recon", 9) => Self::Recon,
            ("pipeline", 9) => Self::Pipeline,
            ("bench", 9) => Self::Bench,
            ("memory", 8) => Self::Memory,
            _ => return None,
        })
    }
}

#[cold]
#[inline(never)]
fn configure(cfg: &mut SessionConfig, options: &[String]) -> Result<(), &'static str> {
    if !options.len().is_multiple_of(2) {
        return Err("options");
    }
    for pair in options.chunks_exact(2) {
        let value = &pair[1];
        let number = || value.parse::<u32>().map_err(|_| "option value");
        let short = || u16::try_from(number()?).map_err(|_| "option value");
        match pair[0].as_str() {
            "--gop" => cfg.gop = number()?,
            "--max-rate" => cfg.max_rate = number()?,
            "--vbv-bits" => cfg.vbv_bits = number()?,
            "--transport-stream-id" => cfg.mux.transport_stream_id = short()?,
            "--original-network-id" => cfg.mux.original_network_id = short()?,
            "--program-number" => cfg.mux.program_number = short()?,
            "--pmt-pid" => cfg.mux.pmt_pid = short()?,
            "--video-pid" => cfg.mux.video_pid = short()?,
            "--stream-type" => {
                cfg.mux.stream_type = u8::try_from(number()?).map_err(|_| "option value")?;
            }
            "--provider-name" => cfg.mux.provider_name.clone_from(value),
            "--service-name" => cfg.mux.service_name.clone_from(value),
            _ => return Err("option name"),
        }
    }
    Ok(())
}

#[cfg_attr(test, allow(dead_code))]
fn worker_main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().collect();
    let positional = match args.get(1).map(String::as_str) {
        Some("bench" | "pipeline" | "recon") => 9,
        Some("memory") => 8,
        _ => args.len(),
    };
    let operation = args
        .get(1)
        .and_then(|name| Operation::parse(name, args.len().min(positional)));
    if operation == Some(Operation::Bench) {
        // The timing command line, input and iterations first, in the order of
        // the other modes: <w> <h> <flip> <frames> <bitrate> <in.rgba> <iterations>.
        args[2..positional].rotate_left(2);
    }
    if args.len() < 7 {
        return fail("usage");
    }
    let parse = |i: usize| args[i].parse::<u32>().ok();
    let (Some(w), Some(h), Some(flip), Some(count)) = (parse(2), parse(3), parse(4), parse(5))
    else {
        return fail("geometry");
    };
    let orientation = if flip != 0 {
        Orientation::BottomUp
    } else {
        Orientation::TopDown
    };
    let count = count as usize;
    let Some(operation) = operation else {
        return fail("usage");
    };
    let (bitrate, path) = if operation == Operation::Convert {
        (Some(2_500_000), &args[6])
    } else {
        (parse(6), &args[7])
    };
    let Ok(rgba) = std::fs::read(path) else {
        return fail("input");
    };
    let Some((bitrate, frame_bytes)) = bitrate.zip(frame_bytes(w, h, count, rgba.len())) else {
        return fail("input");
    };
    let iterations = if operation == Operation::Bench {
        let Some(iterations) = parse(8).filter(|&n| n > 0) else {
            return fail("input");
        };
        iterations
    } else {
        1
    };
    let mut config = SessionConfig::new(w, h, bitrate, FrameRate::Fps30);
    if !args[positional..].is_empty()
        && let Err(error) = configure(&mut config, &args[positional..])
    {
        return fail(error);
    }
    let input = Frames {
        config,
        orientation,
        rgba,
        count,
        frame_bytes,
    };
    match operation {
        Operation::Convert => input.per_frame(&args[7], |s, out| {
            out.extend_from_slice(&s.converted().visible_yuv420());
        }),
        Operation::Recon => input.per_frame(&args[8], |s, out| {
            visible_yuv420(&s.reconstruction(), out);
        }),
        Operation::Pipeline => input.pipeline(&args[8]),
        Operation::Bench => input.bench(iterations),
        Operation::Memory => input.memory(),
    }
}

fn frame_bytes(width: u32, height: u32, count: usize, available: usize) -> Option<usize> {
    let bytes = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    (bytes.checked_mul(count)? <= available).then_some(bytes)
}

struct Frames {
    config: SessionConfig,
    orientation: Orientation,
    rgba: Vec<u8>,
    count: usize,
    frame_bytes: usize,
}

impl Frames {
    fn encode_frames(
        &self,
        session: &mut Session,
        sink: &mut impl Sink,
        mut after_frame: impl FnMut(&Session),
    ) -> Result<(), CaptureError> {
        for frame in self.rgba.chunks_exact(self.frame_bytes).take(self.count) {
            session.encode(frame, self.orientation, sink)?;
            after_frame(session);
        }
        Ok(())
    }

    fn encode(&self, sink: &mut impl Sink) -> Result<f64, CaptureError> {
        let mut session = open_session(&self.config)?;
        self.encode_frames(&mut session, sink, |_| {})?;
        Ok(session.vbv_underflow_bits())
    }

    fn per_frame(&self, path: &str, mut output: impl FnMut(&Session, &mut Vec<u8>)) -> ExitCode {
        let Ok(mut session) = open_session(&self.config) else {
            return fail("open");
        };
        let mut out = Vec::new();
        if self
            .encode_frames(&mut session, &mut HashSink::new(), |s| output(s, &mut out))
            .is_err()
        {
            return fail("encode");
        }
        if std::fs::write(path, out).is_err() {
            return fail("output");
        }
        ExitCode::SUCCESS
    }

    fn pipeline(&self, path: &str) -> ExitCode {
        let mut ts = Vec::new();
        let underflow = match self.encode(&mut ts) {
            Ok(value) => value,
            Err(error) => return fail(&error.to_string()),
        };
        let mut hash = HashSink::new();
        hash.update(&ts);
        if std::fs::write(path, &ts).is_err() {
            return fail("output");
        }
        println!(
            "{{\"bytes\":{},\"fnv1a64\":\"{:016x}\",\"vbv_underflow_bits\":{}}}",
            ts.len(),
            hash.hash,
            underflow
        );
        ExitCode::SUCCESS
    }

    fn bench(&self, iterations: u32) -> ExitCode {
        // Report the checked digest of one stream and the counts of all sessions.
        let mut stream = None;
        let start = Timer::start(true);
        for _ in 0..iterations {
            let mut sink = HashSink::new();
            if let Err(error) = self.encode(&mut sink) {
                return fail(&error.to_string());
            }
            if *stream.get_or_insert((sink.bytes, sink.hash)) != (sink.bytes, sink.hash) {
                return fail("output differs between iterations");
            }
        }
        let elapsed = start.elapsed().as_nanos();
        let (bytes, digest) = stream.unwrap_or_default();
        let iterations = u64::from(iterations);
        println!(
            "{}",
            BenchLine {
                schema: false, // The capture result line has no schema field.
                iterations,
                elapsed_ns: elapsed,
                packets: self.count as u64 * iterations,
                bytes: bytes * iterations,
                digest,
            }
        );
        ExitCode::SUCCESS
    }

    fn memory(&self) -> ExitCode {
        let mut sink = HashSink::new();
        let mut stdout = std::io::stdout();
        if Boundary::Begin.mark(&mut stdout).is_err() {
            return fail("marker");
        }
        if let Err(error) = self.encode(&mut sink) {
            return fail(&error.to_string());
        }
        if Boundary::End.mark(&mut stdout).is_err() {
            return fail("marker");
        }
        let line = format!(
            "{{\"bytes\":{},\"fnv1a64\":\"{:016x}\"}}\n",
            sink.bytes, sink.hash
        );
        match stdout.write_all(line.as_bytes()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => fail("result"),
        }
    }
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

/// The visible planes of an 8-bit 4:2:0 view, tightly packed (Y, then Cb, then Cr), as
/// `CodedPicture::visible_yuv420` lays them out.
fn visible_yuv420(view: &PictureView<'_>, out: &mut Vec<u8>) {
    for (i, plane) in view.planes.iter().enumerate() {
        let (width, height) = match i {
            0 => (view.width, view.height),
            _ => (view.width / 2, view.height / 2),
        };
        if let Plane::U8 {
            data,
            stride,
            offset,
        } = *plane
        {
            for row in data[offset..].chunks(stride).take(height) {
                out.extend_from_slice(&row[..width]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::frame_bytes;

    #[test]
    fn frame_extent_must_fit_the_loaded_input() {
        assert_eq!(frame_bytes(16, 16, 2, 2048), Some(1024));
        assert_eq!(frame_bytes(16, 16, 2, 2047), None);
        assert_eq!(frame_bytes(u32::MAX, u32::MAX, 1, usize::MAX), None);
        assert_eq!(frame_bytes(16, 16, usize::MAX, usize::MAX), None);
    }
}
