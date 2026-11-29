//! The cyclic redundancy checks of the formats in this workspace.
//!
//! | Name | Polynomial | Bit order | Used by |
//! |---|---|---|---|
//! | [`Crc8`] | `0x07` | MSB first | FLAC frame headers |
//! | [`Crc16A52`] | `0x8005` | MSB first | ATSC A/52 frames, FLAC frames, MPEG audio frames |
//! | [`Crc16Ccitt`] | `0x1021` | MSB first | DTS-HD extension and XLL headers |
//! | [`Crc32Mpeg`] | `0x04c11db7` | MSB first | ITU-T H.222.0 Annex A sections, Ogg pages |
//! | [`Crc32Ieee`] | `0xedb88320` (reflected) | LSB first | EBML CRC-32 elements |

macro_rules! register {
    ($(#[$doc:meta])* $name:ident, $word:ty, $seed:expr, $shift:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug)]
        pub struct $name($word);

        impl Default for $name {
            fn default() -> Self {
                Self($seed)
            }
        }

        impl $name {
            /// Starts with a caller-supplied register value.
            #[must_use]
            pub const fn from_register(register: $word) -> Self {
                Self(register)
            }

            /// Shifts all bytes into the register.
            #[inline]
            pub fn update(&mut self, bytes: &[u8]) {
                self.0 = $shift(self.0, bytes);
            }

            /// The current register value.
            #[must_use]
            pub const fn remainder(self) -> $word {
                self.0
            }

            /// The remainder of a message from the default register value.
            #[must_use]
            pub fn of(bytes: &[u8]) -> $word {
                $shift($seed, bytes)
            }

            /// The remainder of a message from `register`.
            #[must_use]
            pub fn of_seeded(register: $word, bytes: &[u8]) -> $word {
                $shift(register, bytes)
            }
        }
    };
}

const fn msb_table(width: u32, polynomial: u32) -> [u32; 256] {
    let high = 1 << (width - 1);
    let mask = u32::MAX >> (32 - width);
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut register = (byte as u32) << (width - 8);
        let mut bit = 0;
        while bit < 8 {
            register = ((register << 1) & mask) ^ if register & high != 0 { polynomial } else { 0 };
            bit += 1;
        }
        table[byte] = register;
        byte += 1;
    }
    table
}

// Entry k is the contribution of a byte followed by k zero bytes.
macro_rules! sliced_msb_tables {
    ($register:ty, $width:expr, $polynomial:expr, $slices:expr) => {{
        let plain = msb_table($width, $polynomial);
        let mut tables = [[0; 256]; $slices];
        let mut byte = 0;
        while byte < 256 {
            tables[0][byte] = plain[byte] as $register;
            byte += 1;
        }
        let mut k = 1;
        while k < $slices {
            let mut byte = 0;
            while byte < 256 {
                let previous = tables[k - 1][byte];
                tables[k][byte] = (previous << 8) ^ tables[0][(previous >> ($width - 8)) as usize];
                byte += 1;
            }
            k += 1;
        }
        tables
    }};
}

static A52: [[u16; 256]; 4] = sliced_msb_tables!(u16, 16, 0x8005, 4);

static CRC8: [u8; 256] = {
    let wide = msb_table(8, 0x07);
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < table.len() {
        table[byte] = wide[byte] as u8;
        byte += 1;
    }
    table
};

register!(
    /// CRC-8 (x^8 + x^2 + x + 1), initially zero for a FLAC frame header
    /// (RFC 9639 section 9.1.8).
    Crc8, u8, 0, crc8
);

fn crc8(mut crc: u8, data: &[u8]) -> u8 {
    for &byte in data {
        crc = CRC8[usize::from(crc ^ byte)];
    }
    crc
}

const A52_RESIDUE_MASK: u32 = 0x7fff;

/// Reduce a polynomial of degree at most 28 modulo x^15 + x + 1.
fn a52_reduce(value: u32) -> u32 {
    let high = value >> 15;
    (value & A52_RESIDUE_MASK) ^ high ^ (high << 1)
}

/// Replace each power of x^15 with the corresponding power of x + 1.
/// The result needs at most 18 bits, so it can be shifted before reduction.
fn a52_fold_word(word: u64) -> u32 {
    let group0 = word as u32 & A52_RESIDUE_MASK;
    let group1 = (word >> 15) as u32 & A52_RESIDUE_MASK;
    let group2 = (word >> 30) as u32 & A52_RESIDUE_MASK;
    let group3 = (word >> 45) as u32 & A52_RESIDUE_MASK;
    let group4 = (word >> 60) as u32;
    let group3 = group3 ^ (group3 << 1);

    group0
        ^ group1
        ^ (group1 << 1)
        ^ group2
        ^ (group2 << 2)
        ^ group3
        ^ (group3 << 2)
        ^ group4
        ^ (group4 << 4)
}

fn a52_fold_blocks(crc: u16, blocks: &[[u8; 16]]) -> u16 {
    // The A/52 polynomial factors into (x + 1)(x^15 + x + 1).
    // Track the residue modulo the second factor and parity modulo x + 1.
    let mut residue = a52_reduce(u32::from(crc));
    let mut parity_bits = u64::from(crc);
    for block in blocks {
        let word = u128::from_be_bytes(*block);
        let high = (word >> 64) as u64;
        let low = word as u64;
        parity_bits ^= high ^ low;

        // Modulo x^15 + x + 1, x^64 = x^8 + x^4 and x^128 = x^8 + x^2 + x.
        let upper = a52_fold_word(high);
        let input = a52_fold_word(low) ^ (upper << 8) ^ (upper << 4);
        // Shift the input by x^16 = x^2 + x. One reduction covers both terms.
        residue = a52_reduce(
            (residue << 8) ^ (residue << 2) ^ (residue << 1) ^ (input << 2) ^ (input << 1),
        );
    }
    // x^15 + x + 1 has odd parity, so adding it changes only the parity residue.
    let extra = ((parity_bits ^ u64::from(residue)).count_ones() & 1) as u16;
    residue as u16 ^ (extra * 0x8003)
}

register!(
    /// CRC-16/A-52 (x^16 + x^15 + x^2 + 1), initially zero for A/52 section
    /// 7.10.1 and FLAC frames (RFC 9639 section 9.3). MPEG audio frames
    /// (ISO/IEC 11172-3 section 2.4.3.1) start from an all-ones register.
    Crc16A52, u16, 0, crc16_a52
);

fn crc16_a52(mut crc: u16, data: &[u8]) -> u16 {
    let (blocks, tail) = data.as_chunks::<16>();
    if !blocks.is_empty() {
        crc = a52_fold_blocks(crc, blocks);
    }
    let t = &A52;
    let mut chunks = tail.chunks_exact(4);
    for c in &mut chunks {
        let hi = (crc >> 8) as u8 ^ c[0];
        let lo = crc as u8 ^ c[1];
        crc = t[3][hi as usize] ^ t[2][lo as usize] ^ t[1][c[2] as usize] ^ t[0][c[3] as usize];
    }
    for &byte in chunks.remainder() {
        crc = (crc << 8) ^ t[0][((crc >> 8) as u8 ^ byte) as usize];
    }
    crc
}

register!(
    /// CRC-16/CCITT (x^16 + x^12 + x^5 + 1), initially all ones with no
    /// final inversion as used in DTS-HD.
    Crc16Ccitt, u16, u16::MAX, crc16_ccitt
);

fn crc16_ccitt(mut crc: u16, bytes: &[u8]) -> u16 {
    for &byte in bytes {
        let high = (crc >> 8) ^ u16::from(byte);
        let folded = high ^ (high >> 4);
        crc = (crc << 8) ^ (folded << 12) ^ (folded << 5) ^ folded;
    }
    crc
}

static MPEG: [[u32; 256]; 8] = sliced_msb_tables!(u32, 32, 0x04c1_1db7, 8);

/// The MPEG-2 section checksum (ITU-T H.222.0 Annex A): MSB first, register preset to all
/// ones, no final inversion. A section with its CRC leaves a zero remainder.
#[derive(Clone, Copy, Debug)]
pub struct Crc32Mpeg(u32);

impl Default for Crc32Mpeg {
    fn default() -> Self {
        Self(0xffff_ffff)
    }
}

impl Crc32Mpeg {
    /// A register preset to `value`; an Ogg page (RFC 3533 section 6) starts from zero.
    #[must_use]
    pub fn from_register(value: u32) -> Self {
        Self(value)
    }

    /// Shifts `bytes` through the register, eight bytes per step.
    #[inline]
    pub fn update(&mut self, bytes: &[u8]) {
        let t = &MPEG;
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            let x = self.0 ^ u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
            self.0 = t[7][(x >> 24) as usize]
                ^ t[6][(x >> 16) as usize & 0xff]
                ^ t[5][(x >> 8) as usize & 0xff]
                ^ t[4][x as usize & 0xff]
                ^ t[3][usize::from(c[4])]
                ^ t[2][usize::from(c[5])]
                ^ t[1][usize::from(c[6])]
                ^ t[0][usize::from(c[7])];
        }
        for &byte in chunks.remainder() {
            self.update_byte(byte);
        }
    }

    /// Shifts one byte through the register.
    #[inline]
    pub fn update_byte(&mut self, byte: u8) {
        let index = (self.0 >> 24) as u8 ^ byte;
        self.0 = (self.0 << 8) ^ MPEG[0][usize::from(index)];
    }

    /// The current register value.
    #[must_use]
    pub fn remainder(self) -> u32 {
        self.0
    }

    /// The remainder of a complete message.
    #[must_use]
    pub fn of(bytes: &[u8]) -> u32 {
        let mut crc = Self::default();
        crc.update(bytes);
        crc.remainder()
    }
}

static IEEE: [u32; 256] = {
    let normal = msb_table(32, 0x04c1_1db7);
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        table[byte] = normal[(byte as u8).reverse_bits() as usize].reverse_bits();
        byte += 1;
    }
    table
};

/// The EBML CRC-32: LSB first, register preset to all ones, inverted when finished.
#[derive(Clone, Copy, Debug)]
pub struct Crc32Ieee(u32);

impl Default for Crc32Ieee {
    fn default() -> Self {
        Self(u32::MAX)
    }
}

impl Crc32Ieee {
    /// Shifts `bytes` through the register.
    #[inline]
    pub fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 >> 8) ^ IEEE[usize::from(self.0 as u8 ^ byte)];
        }
    }

    /// The checksum of everything shifted in so far.
    #[must_use]
    pub fn finish(self) -> u32 {
        !self.0
    }

    /// The checksum of a complete message.
    #[must_use]
    pub fn of(bytes: &[u8]) -> u32 {
        let mut crc = Self::default();
        crc.update(bytes);
        crc.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(length: u32) -> Vec<u8> {
        (0..length)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect()
    }

    #[test]
    fn check_values() {
        assert_eq!(Crc16A52::of(b"123456789"), 0xfee8);
        assert_eq!(Crc16Ccitt::of(b"123456789"), 0x29b1);
        assert_eq!(Crc32Mpeg::of(b"123456789"), 0x0376_e6e7);
        assert_eq!(Crc32Ieee::of(b"123456789"), 0xcbf4_3926);
        assert_eq!(Crc8::of(b"123456789"), 0xf4);
        let mut ogg = Crc32Mpeg::from_register(0);
        ogg.update(b"123456789");
        assert_eq!(ogg.remainder(), 0x89a1_897f);
    }

    #[test]
    fn a52_matches_the_bitwise_register() {
        for length in (0..65).chain([511, 1001, 1534, 4094]) {
            let data = message(length + 1);
            let data = &data[1..];
            for seed in [0u16, 0x1234, 0x8000, 0xffff] {
                let mut register = seed;
                for &byte in data {
                    for k in 0..8 {
                        let feedback = ((register >> 15) as u8 ^ (byte >> (7 - k))) & 1;
                        register <<= 1;
                        if feedback != 0 {
                            register ^= 0x8005;
                        }
                    }
                }
                assert_eq!(
                    Crc16A52::of_seeded(seed, data),
                    register,
                    "length {length}, seed {seed:#06x}"
                );
            }
        }
    }

    #[test]
    fn sliced_mpeg_matches_bytewise_updates() {
        for length in [0, 1, 7, 8, 9, 16, 1001] {
            let data = message(length);
            let mut sliced = Crc32Mpeg::from_register(0x1234_5678);
            sliced.update(&data);
            let mut bytewise = Crc32Mpeg::from_register(0x1234_5678);
            for &byte in &data {
                bytewise.update_byte(byte);
            }
            assert_eq!(sliced.remainder(), bytewise.remainder(), "{length}");
        }
    }

    #[test]
    fn a52_continues_from_a_register() {
        let data = message(1001);
        let expected = Crc16A52::of_seeded(0x1234, &data);
        for split in [0, 1, 3, 15, 16, 17, 31, 32, 64, 999, data.len()] {
            let (head, tail) = data.split_at(split);
            let mut crc = Crc16A52::from_register(0x1234);
            crc.update(head);
            crc.update(tail);
            assert_eq!(expected, crc.remainder());
        }
    }

    #[test]
    fn appended_checksums_leave_a_zero_remainder() {
        let message = b"triergon crc";
        let crc = Crc16A52::of(message);
        let mut full = message.to_vec();
        full.extend_from_slice(&crc.to_be_bytes());
        assert_eq!(Crc16A52::of(&full), 0);

        let crc = Crc32Mpeg::of(message);
        let mut full = message.to_vec();
        full.extend_from_slice(&crc.to_be_bytes());
        assert_eq!(Crc32Mpeg::of(&full), 0);
    }

    #[test]
    fn ieee_matches_the_bitwise_register_in_pieces() {
        let data = message(1001);
        let mut register = u32::MAX;
        for &byte in &data {
            register ^= u32::from(byte);
            for _ in 0..8 {
                register = (register >> 1) ^ if register & 1 == 1 { 0xedb88320 } else { 0 };
            }
        }
        let mut crc = Crc32Ieee::default();
        crc.update(&data[..17]);
        crc.update(&data[17..]);
        assert_eq!(crc.finish(), !register);
    }
}
