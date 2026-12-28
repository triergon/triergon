//! Strict multibyte charset profiles, each bound to one mapping table, and a
//! decoder that reads them a byte at a time. No charset is detected.
//!
//! The mapping data and licences are described in `MULTIBYTE-CONTRACT.md`.
//! A profile follows the current definition of its charset: the Encoding
//! Standard's decoder of its label, or for a `cp` label the Windows code page
//! as Windows converts it. The receiver repertoires are selected through
//! [`crate::compat::charset::Profile`].
mod tables;

use std::{num::NonZeroU8, ops::Range, sync::atomic::AtomicBool};
use triergon_core::{Error, Result, WorkBudget};

use crate::cancelled;
use crate::compat::charset::Profile;
use tables::{Kind, gb18030_ranges};

/// A multibyte charset's lead and trail bytes and Unicode mapping table.
/// Standalone ASCII bytes decode as themselves except where documented.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct MultibyteCharset(Kind);

const _: () = assert!(size_of::<MultibyteCharset>() == 1);
const _: () = assert!(size_of::<Option<MultibyteCharset>>() == 1);

impl std::fmt::Debug for MultibyteCharset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl MultibyteCharset {
    /// GBK in the Encoding Standard's fatal mode: its index gb18030 for the
    /// two-byte codes, the single byte 0x80 as U+20AC, and the four-byte codes
    /// of GB18030 by its index of ranges.
    pub const GBK: Self = Self(Kind::Gbk);
    /// Big5 in the Encoding Standard's fatal mode: its index, with the Hong Kong
    /// supplement and its plane 2 characters. The codes 88 62, 88 64, 88 A3
    /// and 88 A5 are each two characters, a letter and a combining mark.
    pub const BIG5: Self = Self(Kind::Big5);
    /// Shift_JIS in the Encoding Standard's fatal mode: its index jis0208, the
    /// user-defined codes F040–F9FC as U+E000–U+E757, and the single bytes 0x80
    /// as U+0080 and A1–DF as the halfwidth katakana. That is
    /// [`Windows932`](Self::WINDOWS_932) with 0x80.
    pub const SHIFT_JIS: Self = Self(Kind::ShiftJis);
    /// EUC-KR in the Encoding Standard's fatal mode: its index euc-kr, which
    /// holds KS X 1001 and the UHC extension pairs, the pairs of
    /// [`Windows949`](Self::WINDOWS_949); no single byte beyond ASCII. Any byte
    /// from 0x41 to 0xFE may follow a lead byte, so a pair in the gaps
    /// 0x5B–0x60 and 0x7B–0x80 is unmapped rather than a refused trail.
    pub const EUC_KR: Self = Self(Kind::EucKr);
    /// Microsoft CP932 table 2.01 plus the 1,880 user-defined codes
    /// F040–F9FC as U+E000–U+E757, as Windows converts them.
    pub const WINDOWS_932: Self = Self(Kind::Windows932);
    /// Microsoft CP949 table 2.01, including the UHC extension pairs.
    pub const WINDOWS_949: Self = Self(Kind::Windows949);
    /// Code page 950 as Windows converts it: Microsoft CP950 table 2.01, the
    /// 6,217 user-defined codes FA40–FEFE, 8E40–A0FE, 8140–8DFE and C6A1–C8FE
    /// as U+E000–U+F848 in that order, and the single bytes 0x80 and 0xFF as
    /// U+0080 and U+F8F8.
    pub const WINDOWS_950: Self = Self(Kind::Windows950);

    pub(crate) const fn decodes_outside_table(self) -> bool {
        self.0.decodes_outside_table()
    }

    /// The profile of `label`, matched ASCII case-insensitively with no
    /// trimming: gbk, big5, big-5, shift_jis, shift-jis,
    /// sjis, euc-kr, euc_kr, cp932, windows-932, cp949, windows-949, cp950
    /// or windows-950. `Error::Limit` for a label over 256 bytes,
    /// `Error::Unsupported` for any other.
    pub fn from_label(label: &[u8]) -> Result<Self> {
        crate::bound_bytes(label.len(), super::MAX_LABEL_BYTES)?;
        for (name, profile) in [
            ("gbk", Self::GBK),
            ("big5", Self::BIG5),
            ("big-5", Self::BIG5),
            ("shift_jis", Self::SHIFT_JIS),
            ("shift-jis", Self::SHIFT_JIS),
            ("sjis", Self::SHIFT_JIS),
            ("euc-kr", Self::EUC_KR),
            ("euc_kr", Self::EUC_KR),
            ("cp932", Self::WINDOWS_932),
            ("windows-932", Self::WINDOWS_932),
            ("cp949", Self::WINDOWS_949),
            ("windows-949", Self::WINDOWS_949),
            ("cp950", Self::WINDOWS_950),
            ("windows-950", Self::WINDOWS_950),
        ] {
            if label.eq_ignore_ascii_case(name.as_bytes()) {
                return Ok(profile);
            }
        }
        Err(Error::Unsupported("explicit multibyte charset label"))
    }
}

impl Profile {
    /// The selected repertoire for explicit multibyte conversion.
    #[must_use]
    pub const fn multibyte(self) -> MultibyteCharset {
        MultibyteCharset(match self {
            Self::Gbk => Kind::ReceiverGbk,
            Self::Big5 => Kind::ReceiverBig5,
            Self::ShiftJis => Kind::ReceiverShiftJis,
            Self::EucKr => Kind::ReceiverEucKrC1,
        })
    }
}

/// Lead bytes that stand for a combining mark still to give, the second
/// character of a [`MultibyteCharset::BIG5`] code that is two: a macron and a
/// caron. Neither is a Big5 lead byte.
const MACRON_DUE: u8 = 0x80;
const CARON_DUE: u8 = 0xff;

/// Lead bytes that stand for a four-byte [`MultibyteCharset::GBK`] code whose
/// third or fourth byte is due. Neither is a GBK lead byte.
const THIRD_DUE: u8 = 0x80;
const FOURTH_DUE: u8 = 0xff;

/// A decoded character and the bytes it was decoded from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedScalar {
    /// The Unicode scalar the bytes map to.
    pub value: char,
    /// Its byte range in the caller's stream, counted from the decoder's
    /// origin.
    pub range: Range<usize>,
}

/// What [`MultibyteDecoder::push`] did with a byte.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeStep {
    /// The byte was taken as a lead byte; push its trail byte. This is not
    /// the end of input.
    NeedInput,
    /// The byte completed a character.
    Scalar(DecodedScalar),
    /// The work budget ran out: no byte was consumed and no state changed.
    Yield,
}

/// Decodes a multibyte profile a byte at a time, holding at most one lead
/// byte and allocating nothing. Each byte costs one work unit, its table
/// lookup included, and chunk boundaries do not change the result. Only
/// [`finish`](Self::finish) ends the input: a pending lead byte is not
/// truncation before it. Errors other than cancellation are sticky.
#[derive(Debug)]
pub struct MultibyteDecoder {
    profile: Kind,
    position: usize,
    // A typed lead and four-byte pointer state costs 2–17 more instructions per input byte.
    /// The lead byte whose trail byte is due, or [`MACRON_DUE`] or
    /// [`CARON_DUE`]; no lead byte is zero.
    lead: Option<NonZeroU8>,
    /// The part of a four-byte GB18030 pointer its bytes so far give.
    four_byte: u32,
    finished: bool,
    failed: Option<Error>,
}

// Fixed inline state on both 64-bit development and 32-bit source targets.
const _: () = assert!(size_of::<MultibyteDecoder>() <= 64);
const _: () = assert!(size_of::<DecodedScalar>() <= 32);
const _: () = assert!(size_of::<DecodeStep>() <= 48);

impl MultibyteDecoder {
    /// A decoder of `profile` whose byte positions start at 0.
    pub fn new(profile: MultibyteCharset) -> Self {
        Self::at_offset(profile, 0)
    }

    /// A decoder of `profile` whose byte positions start at `offset`.
    pub fn at_offset(profile: MultibyteCharset, offset: usize) -> Self {
        Self {
            profile: profile.0,
            position: offset,
            lead: None,
            four_byte: 0,
            finished: false,
            failed: None,
        }
    }

    pub(crate) fn profile(&self) -> MultibyteCharset {
        MultibyteCharset(self.profile)
    }

    /// The position of the next byte to push.
    pub fn position(&self) -> usize {
        self.position
    }

    /// Decodes `byte`, the byte at [`position`](Self::position). The trail
    /// byte of a [`MultibyteCharset::BIG5`] code that is two characters gives
    /// the letter and stays the next byte to push; pushed again it gives the
    /// combining mark. The first three bytes of a four-byte
    /// [`MultibyteCharset::GBK`] code need input. `Error::Invalid` for input after
    /// [`finish`](Self::finish), a trail byte the profile refuses, or a byte
    /// or pair its table does not map; `Error::Overflow` when the position
    /// does not fit `usize`.
    pub fn push(
        &mut self,
        byte: u8,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<DecodeStep> {
        let fresh = self.failed.is_none();
        match self.push_table(byte, work, cancel) {
            Err(error @ Error::Invalid(_)) if fresh => self.outside_table(byte).ok_or(error),
            step => step,
        }
    }

    /// [`push`](Self::push) for what the profile's table and lead bytes hold;
    /// what else [`MultibyteCharset::BIG5`] and [`MultibyteCharset::GBK`]
    /// decode is refused here and taken by
    /// [`outside_table`](Self::outside_table).
    pub(crate) fn push_table(
        &mut self,
        byte: u8,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<DecodeStep> {
        cancelled(cancel)?;
        if let Some(error) = self.failed {
            return Err(error);
        }
        if !work.try_charge(1) {
            return Ok(DecodeStep::Yield);
        }
        let result = self.consume(byte);
        if let Err(error) = result {
            self.failed = Some(error);
        }
        result
    }

    fn consume(&mut self, byte: u8) -> Result<DecodeStep> {
        if self.finished {
            return Err(Error::Invalid("multibyte input after finish"));
        }
        let next = self.position.checked_add(1).ok_or(Error::Overflow)?;
        if let Some(lead) = self.lead {
            if !self.profile.trail(byte) {
                return Err(Error::Invalid("invalid multibyte trail"));
            }
            let code = u16::from_be_bytes([lead.get(), byte]);
            let value = self
                .profile
                .lookup(code)
                .ok_or(Error::Invalid("unmapped multibyte pair"))?;
            let start = self.position.checked_sub(1).ok_or(Error::Overflow)?;
            self.lead = None;
            self.position = next;
            return Ok(DecodeStep::Scalar(DecodedScalar {
                value,
                range: start..next,
            }));
        }
        // Historical Shift-JIS maps 0x5C to yen and 0x7E to overline.
        let single = if byte.is_ascii() {
            Some(match (self.profile, byte) {
                (Kind::ReceiverShiftJis, b'\\') => '\u{00a5}',
                (Kind::ReceiverShiftJis, b'~') => '\u{203e}',
                _ => char::from(byte),
            })
        } else {
            self.profile.lookup(u16::from(byte))
        };
        if let Some(value) = single {
            let start = self.position;
            self.position = next;
            return Ok(DecodeStep::Scalar(DecodedScalar {
                value,
                range: start..next,
            }));
        }
        if self.profile.lead(byte) {
            self.lead = NonZeroU8::new(byte);
            self.position = next;
            return Ok(DecodeStep::NeedInput);
        }
        Err(Error::Invalid("unmapped multibyte byte"))
    }

    /// The step for `byte`, which [`push_table`](Self::push_table) has just
    /// refused, where the profile decodes it all the same:
    /// [`MultibyteCharset::BIG5`] a lead byte of the supplement, a plane 2
    /// character or one of the codes that are two characters,
    /// [`MultibyteCharset::GBK`] a byte of a four-byte code. `None` leaves the
    /// refusal standing.
    #[cold]
    pub(crate) fn outside_table(&mut self, byte: u8) -> Option<DecodeStep> {
        if !self.profile.decodes_outside_table() || self.finished {
            return None;
        }
        self.failed?;
        let next = self.position.checked_add(1)?;
        if self.profile == Kind::Gbk {
            return self.four_byte(byte, next);
        }
        let Some(lead) = self.lead else {
            if !matches!(byte, 0x81..=0xa0 | 0xfa..=0xfe) {
                return None;
            }
            self.failed = None;
            self.lead = NonZeroU8::new(byte);
            self.position = next;
            return Some(DecodeStep::NeedInput);
        };
        if !self.profile.trail(byte) {
            return None;
        }
        let start = self.position.checked_sub(1)?;
        let (value, range, lead) = match [lead.get(), byte] {
            // The mark of a letter already given: the trail byte's second turn.
            [MACRON_DUE, _] => ('\u{304}', self.position..next, None),
            [CARON_DUE, _] => ('\u{30c}', self.position..next, None),
            // The letter, with the trail byte left for its mark.
            [0x88, 0x62] => ('\u{ca}', start..self.position, Some(MACRON_DUE)),
            [0x88, 0x64] => ('\u{ca}', start..self.position, Some(CARON_DUE)),
            [0x88, 0xa3] => ('\u{ea}', start..self.position, Some(MACRON_DUE)),
            [0x88, 0xa5] => ('\u{ea}', start..self.position, Some(CARON_DUE)),
            code => (
                Kind::big5_plane2(u16::from_be_bytes(code))?,
                start..next,
                None,
            ),
        };
        self.failed = None;
        self.lead = lead.and_then(NonZeroU8::new);
        self.position = range.end;
        Some(DecodeStep::Scalar(DecodedScalar { value, range }))
    }

    /// A byte of a four-byte GB18030 code after its lead byte: a second byte
    /// 0x30 to 0x39, a third 0x81 to 0xFE, a fourth 0x30 to 0x39. The pointer
    /// is ((first − 0x81) × 10 + second − 0x30) × 1260 + (third − 0x81) × 10 +
    /// fourth − 0x30.
    fn four_byte(&mut self, byte: u8, next: usize) -> Option<DecodeStep> {
        let (pointer, lead) = match (self.lead?.get(), byte) {
            (FOURTH_DUE, 0x30..=0x39) => {
                let pointer = self.four_byte * 10 + u32::from(byte - 0x30);
                let value = gb18030_ranges(pointer)?;
                let start = self.position.checked_sub(3)?;
                self.failed = None;
                self.lead = None;
                self.position = next;
                return Some(DecodeStep::Scalar(DecodedScalar {
                    value,
                    range: start..next,
                }));
            }
            (THIRD_DUE, 0x81..=0xfe) => (self.four_byte * 126 + u32::from(byte - 0x81), FOURTH_DUE),
            (first @ 0x81..=0xfe, 0x30..=0x39) => (
                u32::from(first - 0x81) * 10 + u32::from(byte - 0x30),
                THIRD_DUE,
            ),
            _ => return None,
        };
        self.four_byte = pointer;
        self.failed = None;
        self.lead = NonZeroU8::new(lead);
        self.position = next;
        Some(DecodeStep::NeedInput)
    }

    /// Ends the input. A pending lead byte is a sticky `Error::Truncated`;
    /// cancellation is resumable, and finishing again succeeds.
    pub fn finish(&mut self, cancel: &AtomicBool) -> Result<()> {
        cancelled(cancel)?;
        if let Some(error) = self.failed {
            return Err(error);
        }
        if self.lead.is_some() {
            self.failed = Some(Error::Truncated);
            return Err(Error::Truncated);
        }
        self.finished = true;
        Ok(())
    }
}
