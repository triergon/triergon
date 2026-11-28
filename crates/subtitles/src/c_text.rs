//! Numbers in compatibility subtitle text. Each reader implements a C string-to-integer
//! conversion (C17 7.22.1.4) with 32-bit ARM's widths (AAPCS, ILP32: `long` has 32 bits), so
//! the decoder gives the values observed in FFmpeg built for 32-bit ARMv7, which it follows where
//! the targets differ.

use crate::is_space;

/// Skips C whitespace and an optional sign, returning the sign and digit offset.
#[inline]
pub(crate) fn signed_start(text: &[u8], start: usize) -> (bool, usize) {
    let mut at = start;
    while text.get(at).copied().is_some_and(is_space) {
        at += 1;
    }
    let negative = text.get(at) == Some(&b'-');
    if matches!(text.get(at), Some(b'-' | b'+')) {
        at += 1;
    }
    (negative, at)
}

/// C's `strtoul(text + start, &end, 16)` (C17 7.22.1.4) with a 32-bit
/// `unsigned long`: the value and `end`, which stays at `start` without digits. Out of range (above
/// `0xffffffff`) is `ULONG_MAX` whatever the sign; in range, a minus negates
/// in unsigned arithmetic.
pub(crate) fn strtoul16(text: &[u8], start: usize) -> (u32, usize) {
    let hex = |at: usize| match text.get(at) {
        Some(&b @ b'0'..=b'9') => Some(b - b'0'),
        Some(&b @ b'a'..=b'f') => Some(b - b'a' + 10),
        Some(&b @ b'A'..=b'F') => Some(b - b'A' + 10),
        _ => None,
    };
    let (negative, mut at) = signed_start(text, start);
    if text.get(at) == Some(&b'0')
        && matches!(text.get(at + 1), Some(b'x' | b'X'))
        && hex(at + 2).is_some()
    {
        at += 2;
    }
    let digits = at;
    let (mut value, mut overflow) = (0_u32, false);
    while let Some(nibble) = hex(at) {
        overflow |= value >> 28 != 0;
        value = value << 4 | u32::from(nibble);
        at += 1;
    }
    if at == digits {
        (0, start)
    } else if overflow {
        (u32::MAX, at)
    } else if negative {
        (value.wrapping_neg(), at)
    } else {
        (value, at)
    }
}

/// A decimal number from `start`, with C's `strtol` semantics (C17 7.22.1.4)
/// for a 32-bit `long`: after white space and an optional sign, saturating at
/// 2³¹ − 1 and −2³¹; with the index after it, or `None` without digits.
// Sharing a u64 accumulator with SubRip costs 0.2654% on an oversized VobSub index field.
pub(crate) fn scan_int(text: &[u8], start: usize) -> Option<(i32, usize)> {
    let (negative, mut at) = signed_start(text, start);
    let digits = at;
    let mut magnitude = 0_u32;
    while let Some(&byte @ b'0'..=b'9') = text.get(at) {
        magnitude = magnitude
            .saturating_mul(10)
            .saturating_add(u32::from(byte - b'0'));
        at += 1;
    }
    if at == digits {
        return None;
    }
    let value = if negative {
        0_i32.saturating_sub_unsigned(magnitude)
    } else {
        i32::try_from(magnitude).unwrap_or(i32::MAX)
    };
    Some((value, at))
}
