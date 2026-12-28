//! Little-endian PCM output for decode comparisons.

use std::io::{self, Write};

/// Write `samples` interleaved frames as little-endian `f32`.
/// Reuses `bytes` as a scratch buffer. Each plane must contain at least `samples` samples.
///
/// # Errors
///
/// Returns the writer's I/O error.
///
/// # Panics
///
/// Panics when any plane is shorter than `samples`.
#[inline]
pub fn write_f32le(
    planes: &[Vec<f32>],
    samples: usize,
    bytes: &mut Vec<u8>,
    sink: &mut (impl Write + ?Sized),
) -> io::Result<()> {
    bytes.clear();
    for i in 0..samples {
        for plane in planes {
            bytes.extend_from_slice(&plane[i].to_le_bytes());
        }
    }
    sink.write_all(bytes)
}
