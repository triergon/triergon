//! Stored zlib streams, fixture output pins and checksums (RFC 1950/1951).
//!
//! The level-0 stored-block layout is adapted from zlib's `deflate.c` for the
//! single-input fixture writer. The zlib notice follows.

// Copyright (C) 1995-2022 Jean-loup Gailly and Mark Adler
//
// This software is provided 'as-is', without any express or implied
// warranty.  In no event will the authors be held liable for any damages
// arising from the use of this software.
//
// Permission is granted to anyone to use this software for any purpose,
// including commercial applications, and to alter it and redistribute it
// freely, subject to the following restrictions:
//
// 1. The origin of this software must not be misrepresented; you must not
//    claim that you wrote the original software. If you use this software
//    in a product, an acknowledgment in the product documentation would be
//    appreciated but is not required.
// 2. Altered source versions must be plainly marked as such, and must not be
//    misrepresented as being the original software.
// 3. This notice may not be removed or altered from any source distribution.
//
// Jean-loup Gailly        Mark Adler
// jloup@gzip.org          madler@alumni.caltech.edu

/// Largest input supported by the stored fixture writer.
pub const MAX_INPUT: usize = 65_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Strategy {
    Default,
    Fixed,
}

const PINNED_OUTPUTS: &str = include_str!("../../harness/fixtures/zlib-outputs.json");

fn pin_key(input: &[u8], strategy: Strategy) -> String {
    let strategy = match strategy {
        Strategy::Default => "default",
        Strategy::Fixed => "fixed",
    };
    format!("{}-6-{strategy}", crate::sha256::hex(input))
}

/// Write a stored stream or return the pinned level-6 stream for this input.
pub fn compress(data: &[u8], level: u32, strategy: Strategy) -> Result<Vec<u8>, String> {
    if data.len() > MAX_INPUT {
        return Err(format!(
            "zlib input of {} bytes exceeds {MAX_INPUT}",
            data.len()
        ));
    }
    match level {
        0 => Ok(stored(data)),
        6 => {
            let key = pin_key(data, strategy);
            let pins = crate::json::parse(PINNED_OUTPUTS)
                .map_err(|error| format!("zlib fixture output table: {error}"))?;
            crate::files::unhex(
                pins.get(&key)
                    .and_then(crate::json::Value::as_str)
                    .ok_or_else(|| format!("no zlib fixture stream for {key}"))?,
            )
        }
        _ => Err(format!("zlib level {level} is not implemented")),
    }
}

/// The stored layout emits a non-final block when at least 32 KiB remains,
/// then a final block, which may be empty.
fn stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    out.extend_from_slice(&[0x78, 0x01]);
    let mut rest = data;
    if rest.len() >= 32_768 {
        stored_block(&mut out, rest, false);
        rest = &[];
    }
    stored_block(&mut out, rest, true);
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn stored_block(out: &mut Vec<u8>, data: &[u8], last: bool) {
    let len = data.len() as u16;
    out.push(u8::from(last));
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(!len).to_le_bytes());
    out.extend_from_slice(data);
}

pub fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

pub fn crc32(data: &[u8]) -> u32 {
    crc32_extend(0, data)
}

/// The CRC-32 of the bytes summarised by `crc` (0 for none) followed by `data`.
pub fn crc32_extend(crc: u32, data: &[u8]) -> u32 {
    let mut crc = !crc;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub(crate) fn pinned_inputs() -> [(Vec<u8>, Strategy); 7] {
        use Strategy::{Default, Fixed};

        let text = crate::corpus::zlib_payload();
        [
            (text.clone(), Default),
            (text.clone(), Fixed),
            (text[4..].to_vec(), Default),
            (Vec::new(), Default),
            (b"abcd".to_vec(), Default),
            (b"\x11\x88\x56\xe5\x00".to_vec(), Default),
            (b"\0\xff\0\0\xff".to_vec(), Default),
        ]
    }

    #[test]
    fn checksums_match_known_values() {
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn small_streams_match_zlib() {
        // Outputs of zlib 1.2.12 for the same calls.
        assert_eq!(
            hex(&compress(b"", 6, Strategy::Default).unwrap()),
            "789c030000000001"
        );
        assert_eq!(
            hex(&compress(b"", 0, Strategy::Default).unwrap()),
            "7801010000ffff00000001"
        );
        assert_eq!(
            hex(&compress(b"abcd", 0, Strategy::Default).unwrap()),
            "7801010400fbff6162636403d8018b"
        );
        assert_eq!(
            hex(&compress(b"\0\xff\0\0\xff", 6, Strategy::Default).unwrap()),
            "789c63f8cfc0f01f00050001ff"
        );
    }

    #[test]
    fn large_stored_input_splits_like_zlib() {
        let data = vec![7u8; 32_768];
        let out = compress(&data, 0, Strategy::Default).unwrap();
        assert_eq!(out.len(), 2 + 5 + 32_768 + 5 + 4);
        assert_eq!(&out[2..7], &[0, 0, 0x80, 0xff, 0x7f]);
        assert_eq!(&out[32_775..32_780], &[1, 0, 0, 0xff, 0xff]);
    }

    #[test]
    fn rejects_unimplemented_parameters() {
        assert!(compress(b"x", 9, Strategy::Default).is_err());
        assert!(compress(b"x", 6, Strategy::Default).is_err());
        assert!(compress(&vec![0; MAX_INPUT + 1], 6, Strategy::Default).is_err());
    }
}
