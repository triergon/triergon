//! Budget-charged UTF-8 output.

use crate::decimal::decimal;
use crate::text_buffer::TextBuffer;
use triergon_core::Result;

/// The text of an event.
pub(super) type Out = TextBuffer<1024>;

impl Out {
    pub(super) fn str(&mut self, text: &str) -> Result<()> {
        self.put(text.as_bytes())
    }

    pub(super) fn char(&mut self, c: char) -> Result<()> {
        self.str(c.encode_utf8(&mut [0; 4]))
    }

    /// A decimal number.
    pub(super) fn number(&mut self, value: u32) -> Result<()> {
        decimal(value, |digits| self.put(digits))
    }

    /// Six uppercase hexadecimal digits.
    pub(super) fn hex24(&mut self, value: u32) -> Result<()> {
        const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
        let digits: [u8; 6] =
            std::array::from_fn(|i| DIGITS[(value >> (20 - 4 * i) & 0xF) as usize]);
        self.put(&digits)
    }
}
