//! Reads the records of one modifier box forward, a byte at a time; the box
//! ranges come from the tx3g extractor or the description parser.
use super::super::{
    Modifier,
    box_header::Header,
    tx3g_config::StyleRecord,
    unicode::{Cursor, Poll, Resolved},
};
use super::{RecordSource, WrapMode};
use crate::cancelled;
use std::{ops::Range, sync::atomic::AtomicBool};
use triergon_core::{Error, Result, WorkBudget};

/// One record of a modifier box and where it was read.
#[derive(Debug)]
pub(super) struct Item {
    pub(super) source: RecordSource,
    pub(super) field: Field,
}
/// What a record declares; character ranges are as written.
#[derive(Debug)]
pub(super) enum Field {
    Style(StyleRecord),
    Highlight(Range<u16>),
    HighlightColour([u8; 4]),
    KaraokeHeader {
        start_tick: u32,
        entries: u16,
    },
    Karaoke {
        end_tick: u32,
        characters: Range<u16>,
    },
    ScrollDelay(u32),
    Hyperlink(Link),
    TextBox([i16; 4]),
    Blink(Range<u16>),
    Wrap(WrapMode),
    Disparity(i16),
}
/// An `href` box: the characters declared, and the payload ranges of its URL
/// and alternate text.
#[derive(Debug, Default)]
pub(super) struct Link {
    pub(super) characters: Range<u16>,
    pub(super) url: Range<usize>,
    pub(super) alternate: Range<usize>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Style,
    Karaoke,
    Highlight,
    HighlightColour,
    ScrollDelay,
    Hyperlink,
    TextBox,
    Blink,
    Wrap,
    Disparity,
}
impl Kind {
    fn of(kind: [u8; 4]) -> Option<Self> {
        Some(match &kind {
            b"styl" => Self::Style,
            b"krok" => Self::Karaoke,
            b"hlit" => Self::Highlight,
            b"hclr" => Self::HighlightColour,
            b"dlay" => Self::ScrollDelay,
            b"href" => Self::Hyperlink,
            b"tbox" => Self::TextBox,
            b"blnk" => Self::Blink,
            b"twrp" => Self::Wrap,
            b"disp" => Self::Disparity,
            _ => return None,
        })
    }
    /// The bytes of the fields before any records or strings.
    fn header(self) -> usize {
        match self {
            Self::Style | Self::Disparity => 2,
            Self::Karaoke => 6,
            Self::Highlight | Self::HighlightColour | Self::ScrollDelay | Self::Blink => 4,
            Self::Hyperlink => 5,
            Self::TextBox => 8,
            Self::Wrap => 1,
        }
    }
}
#[derive(Debug)]
enum Phase {
    Header,
    Records { left: usize },
    Url(Cursor),
    AltLength,
    Alt(Cursor),
    Done,
}
#[derive(Debug)]
pub(super) struct Reader {
    kind: Kind,
    index: usize,
    at: usize,
    end: usize,
    /// Where the record being read starts.
    begin: usize,
    phase: Phase,
    buffer: [u8; 12],
    read: usize,
    need: usize,
    /// The `href` box read so far.
    link: Link,
}
impl Reader {
    /// The reader of `modifier`, the box at `index`; `None` for a box it does
    /// not resolve. `Error::Truncated` when the box does not fit `bytes`.
    pub(super) fn new(bytes: &[u8], modifier: &Modifier, index: usize) -> Result<Option<Self>> {
        let start = modifier.range.start;
        let size = bytes
            .get(start..)
            .and_then(<[u8]>::first_chunk)
            .ok_or(Error::Truncated)?;
        let at = start
            .checked_add(Header::length(*size))
            .ok_or(Error::Overflow)?;
        if at > modifier.range.end || modifier.range.end > bytes.len() {
            return Err(Error::Truncated);
        }
        let Some(kind) = Kind::of(modifier.kind) else {
            return Ok(None);
        };
        Ok(Some(Self {
            kind,
            index,
            at,
            end: modifier.range.end,
            begin: at,
            phase: Phase::Header,
            buffer: [0; 12],
            read: 0,
            need: kind.header(),
            link: Link::default(),
        }))
    }
    /// The record read up to here.
    fn item(&self, field: Field) -> Item {
        Item {
            source: RecordSource {
                modifier: self.index,
                bytes: self.begin..self.at,
            },
            field,
        }
    }
    /// The last record of the box, which must end with it.
    fn finish(&mut self, field: Field) -> Result<Item> {
        if self.at != self.end {
            return Err(Error::Invalid("tx3g modifier trailing bytes"));
        }
        self.phase = Phase::Done;
        Ok(self.item(field))
    }
    fn four(&self, at: usize) -> [u8; 4] {
        [0, 1, 2, 3].map(|offset| self.buffer[at + offset])
    }
    fn u32(&self, at: usize) -> u32 {
        u32::from_be_bytes(self.four(at))
    }
    fn u16(&self, at: usize) -> u16 {
        u16::from_be_bytes([self.buffer[at], self.buffer[at + 1]])
    }
    fn characters(&self, at: usize) -> Range<u16> {
        self.u16(at)..self.u16(at + 2)
    }
    fn expect(&mut self, need: usize) {
        self.read = 0;
        self.need = need;
    }
    /// Expects `left` records of `size` bytes, the first one here.
    fn expect_records(&mut self, left: usize, size: usize) {
        self.phase = Phase::Records { left };
        self.begin = self.at;
        self.expect(size);
    }
    fn data(&mut self, bytes: &[u8], work: &mut WorkBudget, cancel: &AtomicBool) -> Result<bool> {
        while self.read < self.need {
            cancelled(cancel)?;
            if self.at == self.end {
                return Err(Error::Truncated);
            }
            if !work.try_charge(1) {
                return Ok(false);
            }
            self.buffer[self.read] = *bytes.get(self.at).ok_or(Error::Truncated)?;
            self.at += 1;
            self.read += 1;
        }
        Ok(true)
    }
    pub(super) fn poll(
        &mut self,
        bytes: &[u8],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Poll<Item>> {
        loop {
            cancelled(cancel)?;
            if let Phase::Done = self.phase {
                return Ok(Poll::End);
            }
            if work.remaining() == 0 {
                return Ok(Poll::Yield);
            }
            if let Phase::Url(cursor) | Phase::Alt(cursor) = &mut self.phase {
                match cursor.poll(bytes, work, cancel)? {
                    Poll::Yield => return Ok(Poll::Yield),
                    Poll::Ready(_) => continue,
                    Poll::End => {}
                }
                if let Phase::Url(_) = self.phase {
                    self.phase = Phase::AltLength;
                    self.expect(1);
                    continue;
                }
                let link = std::mem::take(&mut self.link);
                return self.finish(Field::Hyperlink(link)).map(Poll::Ready);
            }
            if !self.data(bytes, work, cancel)? {
                return Ok(Poll::Yield);
            }
            match self.phase {
                Phase::Records { left } => return self.record(left).map(Poll::Ready),
                Phase::AltLength => {
                    let alternate = self.string_range(self.buffer[0])?;
                    self.phase = Phase::Alt(Cursor::new(alternate.clone(), Resolved::UTF8));
                    self.link.alternate = alternate;
                }
                _ => {
                    if let Some(item) = self.header()? {
                        return Ok(Poll::Ready(item));
                    }
                }
            }
        }
    }

    fn string_range(&mut self, length: u8) -> Result<Range<usize>> {
        let end = self
            .at
            .checked_add(usize::from(length))
            .ok_or(Error::Overflow)?;
        if end > self.end {
            return Err(Error::Truncated);
        }
        let range = self.at..end;
        self.at = end;
        Ok(range)
    }

    fn record(&mut self, left: usize) -> Result<Item> {
        let field = if self.kind == Kind::Style {
            Field::Style(StyleRecord {
                start: self.u16(0),
                end: self.u16(2),
                font_id: self.u16(4),
                face_flags: self.buffer[6],
                font_size: self.buffer[7],
                rgba: self.four(8),
            })
        } else {
            Field::Karaoke {
                end_tick: self.u32(0),
                characters: self.characters(4),
            }
        };
        if left == 1 {
            return self.finish(field);
        }
        let item = self.item(field);
        self.expect_records(left - 1, self.need);
        Ok(item)
    }

    fn header(&mut self) -> Result<Option<Item>> {
        let field = match self.kind {
            Kind::Style => return self.records(0, 12, None),
            Kind::Karaoke => {
                let header = Field::KaraokeHeader {
                    start_tick: self.u32(0),
                    entries: self.u16(4),
                };
                return self.records(4, 8, Some(header));
            }
            Kind::Hyperlink => {
                let url = self.string_range(self.buffer[4])?;
                self.phase = Phase::Url(Cursor::new(url.clone(), Resolved::UTF8));
                self.link.characters = self.characters(0);
                self.link.url = url;
                return Ok(None);
            }
            Kind::Highlight => Field::Highlight(self.characters(0)),
            Kind::Blink => Field::Blink(self.characters(0)),
            Kind::HighlightColour => Field::HighlightColour(self.four(0)),
            Kind::ScrollDelay => Field::ScrollDelay(self.u32(0)),
            Kind::TextBox => Field::TextBox([0, 2, 4, 6].map(|at| self.u16(at) as i16)),
            Kind::Wrap => Field::Wrap(match self.buffer[0] {
                0 => WrapMode::NoWrap,
                1 => WrapMode::Soft,
                _ => return Err(Error::Unsupported("tx3g wrap flag")),
            }),
            Kind::Disparity => Field::Disparity(self.u16(0) as i16),
        };
        self.finish(field).map(Some)
    }

    /// Goes on to the records after a header whose record count is at
    /// `count_at`; they must fill the box. Returns the header's own record.
    fn records(
        &mut self,
        count_at: usize,
        size: usize,
        header: Option<Field>,
    ) -> Result<Option<Item>> {
        let count = usize::from(self.u16(count_at));
        if self.at.checked_add(count * size) != Some(self.end) {
            return Err(Error::Invalid("tx3g modifier record count/size"));
        }
        let header = header.map(|field| self.item(field));
        if count == 0 {
            self.phase = Phase::Done;
        } else {
            self.expect_records(count, size);
        }
        Ok(header)
    }
}
