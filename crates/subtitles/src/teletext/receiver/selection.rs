//! Which completed pages become subtitles.

use crate::teletext::packet::{Header, PageNumber};

/// Which pages become subtitles (`txt_page`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageSelection {
    /// `*`: every page.
    #[default]
    All,
    /// `subtitle`: the pages whose latest header has C6 (subtitle) and C7
    /// (suppress header) but not C5 (newsflash).
    Subtitles,
    /// Any other text: the pages whose three-digit number occurs in it.
    Numbers(PageNumbers),
}

impl PageSelection {
    /// Reads a `txt_page` value: `*`, `subtitle`, or any other text as a list
    /// of page numbers.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        match text {
            "*" => Self::All,
            "subtitle" => Self::Subtitles,
            other => Self::Numbers(PageNumbers::parse(other)),
        }
    }

    pub(super) fn selects(&self, page: PageNumber, subtitle: bool) -> bool {
        match self {
            Self::All => true,
            Self::Subtitles => subtitle,
            Self::Numbers(list) => list.contains(page),
        }
    }
}

/// A set of displayable decimal pages (100 through 899).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageNumbers([u64; 800usize.div_ceil(64)]);

impl PageNumbers {
    /// Includes every three consecutive decimal digits forming a displayable page.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut pages = Self([0; 800usize.div_ceil(64)]);
        for digits in text.as_bytes().windows(3) {
            if matches!(digits[0], b'1'..=b'8') && digits[1..].iter().all(u8::is_ascii_digit) {
                let page = usize::from(digits[0] - b'1') * 100
                    + usize::from(digits[1] - b'0') * 10
                    + usize::from(digits[2] - b'0');
                pages.0[page / 64] |= 1 << (page % 64);
            }
        }
        pages
    }

    fn contains(&self, page: PageNumber) -> bool {
        debug_assert!(page.is_decimal());
        let index = page.magazine.index() * 100
            + usize::from(page.page >> 4) * 10
            + usize::from(page.page & 0xF);
        self.0[index / 64] & (1 << (index % 64)) != 0
    }
}

/// The pages whose latest header marks them as subtitles: C6 (subtitle) and
/// C7 (suppress header) without C5 (newsflash). Selection and the output
/// follow it as it stands after all headers of the packet that completed a page.
#[derive(Clone, Copy, Debug)]
pub(super) struct SubtitlePages([u64; 32]);

impl SubtitlePages {
    pub(super) const NONE: Self = Self([0; 32]);

    fn bit(page: PageNumber) -> (usize, u64) {
        let index = usize::from(page.hex() - 0x100);
        (index / 64, 1 << (index % 64))
    }

    pub(super) fn observe(&mut self, header: &Header) {
        let control = header.control;
        let (word, bit) = Self::bit(header.page);
        if control.subtitle && control.suppress_header && !control.newsflash {
            self.0[word] |= bit;
        } else {
            self.0[word] &= !bit;
        }
    }

    pub(super) fn contains(&self, page: PageNumber) -> bool {
        let (word, bit) = Self::bit(page);
        self.0[word] & bit != 0
    }
}
