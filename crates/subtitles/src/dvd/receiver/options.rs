//! The receiver's settings, and the texts and files FFmpeg reads them from: the
//! stream configuration, the `palette` option and a DVD-Video IFO.
use crate::c_text::{scan_int, strtoul16};
use crate::is_space;
use triergon_core::{Error, Result};
use triergon_pixel::{ChannelRounding, YcbcrMatrix};

/// The receiver's colour and selection settings and its canvas: the decoder
/// options and the `palette:` and `size:` lines of the stream configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Sixteen `0xRRGGBB` colours, or `None` for the receiver's automatic greys.
    pub palette: Option<[u32; 16]>,
    /// The width and height the subpictures are placed on, from the last
    /// `size:` line; `None` without one, when the container's size applies.
    pub canvas: Option<[u32; 2]>,
    /// Drop every subpicture without a forced start (`forced_subs_only`).
    pub forced_only: bool,
}

impl Options {
    /// Options from VobSub-style configuration text, read as the reference
    /// reads it: up to the first NUL, a line at a time (CR and LF both end a
    /// line). A line beginning `palette:` replaces the palette and one
    /// beginning `size:` the canvas; other lines are ignored. Both values are
    /// scanned from the rest of the text, so they can continue on the next
    /// line. A `size:` line without two numbers is ignored, and one with a number beyond
    /// 2³¹ − 1 or below −2³¹ is refused, as observed in FFmpeg built for 32-bit ARMv7
    /// (FFmpeg for AArch64 keeps the number's low 32 bits).
    ///
    /// # Errors
    ///
    /// `Error::Invalid` for a size the reference refuses to open a decoder
    /// with: a dimension of zero or less, or a picture too large to address.
    pub fn from_configuration(text: &[u8]) -> Result<Self> {
        // Every `palette:` line replaces the whole palette, so only the last
        // one is read. The scans stop at a NUL by themselves.
        let mut palette = None;
        let mut canvas = None;
        let mut line = |start: usize| -> Result<()> {
            let rest = &text[start..];
            match rest.first() {
                Some(b'p') => palette = rest.strip_prefix(b"palette:").or(palette),
                Some(b's') => {
                    if let Some(size) = rest.strip_prefix(b"size:").and_then(scan_size) {
                        canvas = Some(checked_canvas(size)?);
                    }
                }
                _ => {}
            }
            Ok(())
        };
        // Lines start after each LF or CR. A word without a byte below 0x0e
        // has neither, nor a NUL, and is passed over whole.
        let mut start = 0;
        let mut at = 0;
        while at < text.len() {
            let end = text.len().min(at + 8);
            let chunk = &text[at..end];
            if let Ok(&word) = <&[u8; 8]>::try_from(chunk)
                && below_0e(u64::from_le_bytes(word)) == 0
            {
                at = end;
                continue;
            }
            for (offset, &byte) in chunk.iter().enumerate() {
                if matches!(byte, b'\n' | b'\r' | 0) {
                    line(start)?;
                    if byte == 0 {
                        return Ok(Self::configured(palette, canvas));
                    }
                    start = at + offset + 1;
                }
            }
            at = end;
        }
        line(start)?;
        Ok(Self::configured(palette, canvas))
    }

    fn configured(palette: Option<&[u8]>, canvas: Option<[u32; 2]>) -> Self {
        Self {
            palette: palette.map(parse_colour_list),
            canvas,
            forced_only: false,
        }
    }

    /// The `palette` option: up to sixteen hexadecimal colours separated by
    /// commas. It takes precedence over the configuration and the IFO palette.
    /// Each number keeps its low 24 bits. A negative one is negated modulo 2³², and one
    /// beyond 32 bits is white (`0xffffff`) whatever its sign, as observed in FFmpeg built
    /// for 32-bit ARMv7 (FFmpeg for AArch64 keeps the low bits of a number up to 64 bits).
    /// A `palette:` line of the configuration is read the same way.
    pub fn apply_palette_option(&mut self, text: &[u8]) {
        self.palette = Some(parse_colour_list(text));
    }

    /// The `ifo_palette` option, given the IFO file's bytes, or `None` when it
    /// could not be read. A file without a usable colour table removes the
    /// palette, as the reference does.
    pub fn apply_ifo(&mut self, ifo: Option<&[u8]>) {
        self.palette = ifo.and_then(ifo_palette);
    }
}

/// Non-zero when some byte of `word` is below 0x0e: subtracting 0x0e from
/// each byte then borrows into its top bit while the byte's own top bit is
/// clear.
fn below_0e(word: u64) -> u64 {
    const ONES: u64 = u64::from_le_bytes([0x01; 8]);
    const HIGHS: u64 = u64::from_le_bytes([0x80; 8]);
    word.wrapping_sub(ONES * 0x0e) & !word & HIGHS
}

/// Sixteen colours from a colour list: each number read with C's `strtoul` semantics in
/// base 16 (C17 7.22.1.4: after white space, with an optional sign and `0x`) for a 32-bit
/// `unsigned long` (AAPCS) and kept to its low 24 bits, then any run of commas and white
/// space skipped. A number beyond 32 bits is therefore white whatever its sign, as observed
/// in FFmpeg built for 32-bit ARMv7.
/// An entry without digits is black and leaves the text where it was, so once
/// the skip cannot move either, the rest are black.
fn parse_colour_list(text: &[u8]) -> [u32; 16] {
    let mut colours = [0; 16];
    let mut at = 0;
    for colour in &mut colours {
        let start = at;
        let (value, end) = strtoul16(text, at);
        *colour = value & 0x00ff_ffff;
        at = end;
        while text.get(at).is_some_and(|&b| b == b',' || is_space(b)) {
            at += 1;
        }
        // Stuck: every later entry reads the same nothing.
        if at == start {
            break;
        }
    }
    colours
}

/// Two decimal numbers separated by an `x` right after the first, each after
/// optional white space and with an optional sign ([`scan_int`]).
fn scan_size(text: &[u8]) -> Option<[i32; 2]> {
    let (width, end) = scan_int(text, 0)?;
    if text.get(end) != Some(&b'x') {
        return None;
    }
    let (height, _) = scan_int(text, end + 1)?;
    Some([width, height])
}

/// A `size:` line's canvas, refused unless both numbers are positive and the
/// reference accepts the size ([`crate::canvas::accepts`]).
fn checked_canvas([width, height]: [i32; 2]) -> Result<[u32; 2]> {
    match (u32::try_from(width), u32::try_from(height)) {
        (Ok(width), Ok(height)) if crate::canvas::accepts(width, height) => Ok([width, height]),
        _ => Err(Error::Invalid("DVD configuration size")),
    }
}

/// The colour table of the first program chain of a DVD-Video title set IFO
/// (`DVDVIDEO-VTS`), converted to RGB as the reference does. The program
/// chain table's sector is turned into a byte offset in 32 bits, as the
/// reference does: a sector of 2²¹ or more wraps to an offset in the file.
/// `None` when the table or its colours lie past the end of the file.
pub fn ifo_palette(ifo: &[u8]) -> Option<[u32; 16]> {
    if ifo.get(..12)? != b"DVDVIDEO-VTS" {
        return None;
    }
    let word = |at: usize| -> Option<u32> {
        Some(u32::from_be_bytes(
            ifo.get(at..at.checked_add(4)?)?.try_into().ok()?,
        ))
    };
    let table = usize::try_from(word(0xcc)?.wrapping_mul(0x800)).ok()?;
    let first = table.checked_add(usize::try_from(word(table.checked_add(12)?)?).ok()?)?;
    let clut = ifo.get(first.checked_add(0xa4)?..first.checked_add(0xe4)?)?;
    let mut colours = [0; 16];
    for (colour, entry) in colours.iter_mut().zip(clut.chunks_exact(4)) {
        *colour = YcbcrMatrix::BT601.rgb(entry[1], entry[2], entry[3], ChannelRounding::Nearest);
    }
    Some(colours)
}

#[cfg(test)]
mod tests {
    use super::{Options, below_0e};

    #[test]
    fn below_0e_flags_exactly_the_words_with_a_low_byte() {
        for byte in 0..=u8::MAX {
            for at in 0..8 {
                for fill in [b'a', 0x0e, 0x80, 0xff] {
                    let mut bytes = [fill; 8];
                    bytes[at] = byte;
                    let word = u64::from_le_bytes(bytes);
                    assert_eq!(below_0e(word) != 0, byte < 0x0e, "{bytes:?}");
                }
            }
        }
    }

    /// Line starts are found at every alignment, after LF and CR alike, and
    /// nothing after a NUL is read.
    #[test]
    fn lines_start_after_every_break_at_every_offset() {
        for prefix in 0..20 {
            for (stop, found) in [(b'\n', true), (b'\r', true), (0, false), (b'\t', false)] {
                let mut text = vec![b'.'; prefix];
                text.push(stop);
                text.extend_from_slice(b"palette: 7");
                let palette = Options::from_configuration(&text).unwrap().palette;
                assert_eq!(palette.map(|p| p[0]), found.then_some(7), "{text:?}");
            }
        }
    }
}
