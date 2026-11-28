use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use triergon_harness_protocol::interleaved::InterleavedDigest;
use triergon_harness_runner::{BenchLine, Boundary, Mode, Timer};

#[derive(Default)]
pub(super) struct Output {
    packets: u64,
    bytes: u64,
    digest: InterleavedDigest,
    raw: Option<BufWriter<File>>,
}

impl Output {
    pub(super) fn start(raw: Option<&Path>) -> io::Result<Self> {
        Ok(Self {
            raw: raw
                .map(|path| File::create(path).map(BufWriter::new))
                .transpose()?,
            ..Self::default()
        })
    }

    pub(super) fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.packets += 1;
        self.bytes += bytes.len() as u64;
        self.digest.update(bytes);
        if let Some(raw) = &mut self.raw {
            raw.write_all(bytes)?;
        }
        Ok(())
    }

    pub(super) fn run(
        mut self,
        mode: Mode,
        iterations: u64,
        mut decode: impl FnMut(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut stdout = io::stdout().lock();
        let marker =
            |boundary: Boundary, out: &mut _| boundary.mark(out).map_err(|error| error.to_string());
        if mode == Mode::Memory {
            marker(Boundary::Begin, &mut stdout)?;
        }
        let start = Timer::start(mode == Mode::Bench);
        for _ in 0..iterations {
            decode(&mut self)?;
        }
        let elapsed = start.elapsed().as_nanos();
        let (packets, bytes, digest) = (self.packets, self.bytes, self.digest.finish());
        match mode {
            Mode::Bench => writeln!(
                stdout,
                "{}",
                BenchLine::with_schema(iterations, elapsed, (packets, bytes, digest))
            ),
            Mode::Memory => {
                marker(Boundary::End, &mut stdout)?;
                writeln!(stdout, "{{\"packets\":{packets},\"bytes\":{bytes}}}")
                    .map_err(|error| error.to_string())?;
                eprintln!("{{\"digest\":{digest}}}");
                Ok(())
            }
            _ => {
                if let Some(raw) = &mut self.raw {
                    raw.flush().map_err(|error| error.to_string())?;
                }
                writeln!(
                    stdout,
                    "{{\"packets\":{packets},\"bytes\":{bytes},\"digest\":{digest}}}"
                )
            }
        }
        .map_err(|error| error.to_string())
    }
}
