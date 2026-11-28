use std::io::{self, Write};

pub(super) fn write_f32le(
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
