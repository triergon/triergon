//! The decoder commands with the decoder worker's protocol.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufWriter, Write};

use triergon_harness_protocol::interleaved::InterleavedDigest;
use triergon_harness_runner::{BenchLine, Boundary, Mode, Timer, read_input};
use views_worker::Result;

/// The decoded blocks of a command, counted, folded and, in `raw` mode, stored.
#[derive(Default)]
pub(super) struct Output {
    packets: u64,
    bytes: u64,
    digest: InterleavedDigest,
    raw: Option<BufWriter<File>>,
}

impl Output {
    pub(super) fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.packets += 1;
        self.bytes += bytes.len() as u64;
        self.digest.update(bytes);
        self.raw.as_mut().map_or(Ok(()), |raw| raw.write_all(bytes))
    }
}

/// Serve `fold FILE`, `memory FILE`, `bench FILE ITERATIONS` or `raw FILE OUTPUT` with
/// `decode`, which hands every decoded block of the file to its output.
pub(super) fn serve(
    mode: &str,
    arguments: &[&str],
    mut decode: impl FnMut(&[u8], &mut Output) -> Result,
) -> Result {
    let (path, rest) = arguments.split_first().ok_or("missing decoder input")?;
    let (mode, iterations, raw) = match (mode, rest) {
        ("fold", []) => (Mode::Fold, 1, None),
        ("raw", [path]) => (Mode::Fold, 1, Some(*path)),
        ("memory", []) => (Mode::Memory, 1, None),
        ("bench", [count]) => {
            let count = count
                .parse()
                .ok()
                .filter(|count| (1..=1_000_000).contains(count));
            (Mode::Bench, count.ok_or("invalid iteration count")?, None)
        }
        _ => return Err("expected FILE [ITERATIONS|OUTPUT]".into()),
    };
    let input = read_input(OsStr::new(path))?;
    let mut output = Output {
        raw: raw.map(File::create).transpose()?.map(BufWriter::new),
        ..Output::default()
    };
    let mut stdout = io::stdout().lock();
    if mode == Mode::Memory {
        Boundary::Begin.mark(&mut stdout)?;
    }
    let start = Timer::start(mode == Mode::Bench);
    for _ in 0..iterations {
        decode(&input, &mut output)?;
    }
    let elapsed = start.elapsed().as_nanos();
    let (packets, bytes, digest) = (output.packets, output.bytes, output.digest.finish());
    if let Some(raw) = &mut output.raw {
        raw.flush()?;
    }
    match mode {
        Mode::Bench => {
            let totals = (packets, bytes, digest);
            writeln!(
                stdout,
                "{}",
                BenchLine::with_schema(iterations, elapsed, totals)
            )?;
        }
        Mode::Memory => {
            Boundary::End.mark(&mut stdout)?;
            writeln!(stdout, "{{\"packets\":{packets},\"bytes\":{bytes}}}")?;
            eprintln!("{{\"digest\":{digest}}}");
        }
        Mode::Fold | Mode::Trace => writeln!(
            stdout,
            "{{\"packets\":{packets},\"bytes\":{bytes},\"digest\":{digest}}}"
        )?,
    }
    Ok(())
}
