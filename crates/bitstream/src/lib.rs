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

pub mod cabac;
mod checked;
pub mod crc;
mod lsb;
mod rbsp;
mod reader;
mod rice;

pub use checked::{BitCursor, BitError, BitSource, bits_at};
pub use lsb::{LsbReader, LsbWindow};
pub use rbsp::{Rbsp, Runs, runs};
pub use reader::{BitReader, Cached, CachedBitReader, Direct, Reader, Window};
pub use rice::RiceReader;

/// Number of bytes before the first zero byte: `bytes.len()` when there is none.
#[inline]
pub fn nonzero_prefix_len(bytes: &[u8]) -> usize {
    let (words, tail) = bytes.as_chunks::<8>();
    for (index, &chunk) in words.iter().enumerate() {
        let word = u64::from_le_bytes(chunk);
        let zeroes = word.wrapping_sub(0x0101_0101_0101_0101) & !word & 0x8080_8080_8080_8080;
        if zeroes != 0 {
            // Borrow can mark a following byte, so use the lowest marked octet.
            return index * 8 + zeroes.trailing_zeros() as usize / 8;
        }
    }
    bytes.len() - tail.len()
        + tail
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(tail.len())
}

#[cfg(test)]
mod tests {
    use super::nonzero_prefix_len;

    #[test]
    fn nonzero_prefix_stops_at_the_first_zero_in_groups_and_tails() {
        for fill in [1, 0x80, 0xff] {
            for offset in 0..16 {
                for length in 0..=80 {
                    for zero in 0..=length {
                        let mut data = [fill; 97];
                        data[offset + zero] = 0;
                        let view = &data[offset..offset + length];
                        assert_eq!(nonzero_prefix_len(view), zero);
                    }
                }
            }
        }
    }
}
