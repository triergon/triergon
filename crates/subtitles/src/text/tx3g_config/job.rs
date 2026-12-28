//! The parse of a sample description: its fixed fields, then its child boxes.
use super::{ConfigLayout, ConfigLimits, Configuration, Defaults, FontRecord, StyleRecord};
use crate::cancelled;
use crate::text::{
    Modifier,
    box_header::Header,
    unicode::{Cursor, Poll, Probe, Resolved, Selector},
};
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, BudgetVec, Bytes, Error, Result, WorkBudget};

/// What a [`ConfigJob::poll`] reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigStatus {
    /// The work budget ran out; poll again.
    Yield,
    /// The description is parsed; take it with [`ConfigJob::take_output`].
    Ready,
}
/// The decoder of a font name: its encoding selector first, where names may
/// be UTF-16, then its characters.
#[derive(Debug)]
enum Name {
    Probe(Probe),
    Scalars(Cursor),
}

#[derive(Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "stepped in place; a box would be an allocation the pool does not charge"
)]
enum Phase {
    /// The fixed fields read so far: 38 bytes of a sample entry body, 30 of a
    /// defaults record.
    Fixed {
        bytes: [u8; 38],
        read: usize,
    },
    Children(Children),
    /// It failed or was taken: what every later call returns.
    Ended(Error),
}

#[derive(Debug)]
struct Children {
    defaults: Defaults,
    at: usize,
    boxes: BudgetVec<Modifier>,
    fonts: BudgetVec<FontRecord>,
    font_table: FontTable,
    step: Child,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FontTable {
    Missing,
    Present,
}

#[derive(Debug)]
enum Child {
    /// The current box's header read so far, up to 8 or 16 bytes.
    Header { bytes: [u8; 16], read: usize },
    /// The entry count of the `ftab` that ends at `end`.
    FontCount {
        end: usize,
        bytes: [u8; 2],
        read: usize,
    },
    /// The identifier and name length of the next of `left` entries.
    FontHeader {
        end: usize,
        left: usize,
        bytes: [u8; 3],
        read: usize,
    },
    FontName {
        end: usize,
        left: usize,
        font: FontRecord,
        name: Name,
    },
    /// Every byte is read.
    Done,
}

impl Child {
    const HEADER: Self = Self::Header {
        bytes: [0; 16],
        read: 0,
    };
}

/// Parses one tx3g sample description in a layout the caller names.
#[derive(Debug)]
pub struct ConfigJob {
    raw: Bytes,
    layout: ConfigLayout,
    budget: Budget,
    limits: ConfigLimits,
    unicode_font_names: bool,
    phase: Phase,
}
impl ConfigJob {
    /// Like [`Self::new`], but a font name may also be UTF-16BE after a FEFF
    /// byte-order mark, as TS 126 245 strings may be.
    pub fn new_unicode_fonts(
        pool: &Budget,
        raw: &Bytes,
        layout: ConfigLayout,
        limits: ConfigLimits,
    ) -> Result<Self> {
        let mut job = Self::new(pool, raw, layout, limits)?;
        job.unicode_font_names = true;
        Ok(job)
    }
    /// Starts on `raw` in `layout`; font names must be UTF-8. Fails with
    /// `Error::ForeignPool` when `raw` is not charged to `pool` and
    /// `Error::Limit` when it is longer than `limits.max_bytes`.
    pub fn new(
        pool: &Budget,
        raw: &Bytes,
        layout: ConfigLayout,
        limits: ConfigLimits,
    ) -> Result<Self> {
        if !raw.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        crate::bound_bytes(raw.len(), limits.max_bytes)?;
        Ok(Self {
            raw: raw.clone(),
            layout,
            budget: pool.clone(),
            limits,
            unicode_font_names: false,
            phase: Phase::Fixed {
                bytes: [0; 38],
                read: 0,
            },
        })
    }
    fn u16(bytes: &[u8], at: usize) -> u16 {
        u16::from_be_bytes([bytes[at], bytes[at + 1]])
    }
    /// The fixed fields of `layout` in `fixed`.
    fn defaults(layout: ConfigLayout, fixed: &[u8; 38]) -> Result<Defaults> {
        let offset = if layout == ConfigLayout::SampleEntryBody {
            8
        } else {
            0
        };
        if offset == 8 && fixed[..6] != [0; 6] {
            return Err(Error::Invalid("tx3g SampleEntry reserved bytes"));
        }
        let b = &fixed[offset..offset + 30];
        let style = StyleRecord {
            start: Self::u16(b, 18),
            end: Self::u16(b, 20),
            font_id: Self::u16(b, 22),
            face_flags: b[24],
            font_size: b[25],
            rgba: [b[26], b[27], b[28], b[29]],
        };
        if style.start != 0 || style.end != 0 {
            return Err(Error::Invalid("tx3g default character range"));
        }
        let horizontal = b[4] as i8;
        let vertical = b[5] as i8;
        if !(-1..=1).contains(&horizontal) || !(-1..=1).contains(&vertical) {
            return Err(Error::Invalid("tx3g justification"));
        }
        Ok(Defaults {
            data_reference_index: (offset == 8).then(|| Self::u16(fixed, 6)),
            display_flags: u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
            horizontal,
            vertical,
            background: [b[6], b[7], b[8], b[9]],
            text_box: [
                Self::u16(b, 10) as i16,
                Self::u16(b, 12) as i16,
                Self::u16(b, 14) as i16,
                Self::u16(b, 16) as i16,
            ],
            style,
        })
    }
    /// Advances by at most `work` units: one per byte read and one per box or
    /// font stored.
    ///
    /// Fails with `Error::Truncated` when the bytes end inside a field, box or
    /// font name, `Error::Invalid` when a fixed field is out of range, a box is
    /// smaller than its header, a font name does not decode, or the `ftab` is
    /// missing, repeated or has bytes after its entries, and `Error::Policy` when
    /// a font or child-box count exceeds its limit. Every later call returns
    /// such an error; after cancellation and backpressure the job resumes.
    /// After [`Self::take_output`] the call fails with `Error::Invalid`.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<ConfigStatus> {
        let result = self.inner(work, cancel);
        if let Err(error) = result
            && !matches!(error, Error::Cancelled | Error::Backpressure { .. })
        {
            self.phase = Phase::Ended(error);
        }
        result
    }
    fn inner(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<ConfigStatus> {
        loop {
            cancelled(cancel)?;
            match &mut self.phase {
                Phase::Children(children) => {
                    return children.read(
                        self.raw.as_ref(),
                        self.limits,
                        self.unicode_font_names,
                        work,
                        cancel,
                    );
                }
                Phase::Ended(error) => return Err(*error),
                Phase::Fixed { .. } if work.remaining() == 0 => return Ok(ConfigStatus::Yield),
                Phase::Fixed { bytes, read } => {
                    let count = if self.layout == ConfigLayout::SampleEntryBody {
                        38
                    } else {
                        30
                    };
                    if *read < count {
                        read_byte(self.raw.as_ref(), *read, bytes, read, work)?;
                    } else {
                        self.phase = Phase::Children(Children {
                            defaults: Self::defaults(self.layout, bytes)?,
                            at: count,
                            boxes: BudgetVec::new(&self.budget),
                            fonts: BudgetVec::new(&self.budget),
                            font_table: FontTable::Missing,
                            step: Child::HEADER,
                        });
                    }
                }
            }
        }
    }
    /// Hands over the description once [`Self::poll`] returned
    /// [`ConfigStatus::Ready`]; `Error::Invalid` before that and on a second
    /// call, and the job's error after a failure.
    pub fn take_output(&mut self, cancel: &AtomicBool) -> Result<Configuration> {
        cancelled(cancel)?;
        let taken = Phase::Ended(Error::Invalid("tx3g config already taken"));
        let children = match std::mem::replace(&mut self.phase, taken) {
            Phase::Children(children) if matches!(children.step, Child::Done) => children,
            phase => {
                let error = match phase {
                    Phase::Ended(error) => error,
                    _ => Error::Invalid("tx3g config not ready"),
                };
                self.phase = phase;
                return Err(error);
            }
        };
        Ok(Configuration {
            raw: self.raw.clone(),
            layout: self.layout,
            defaults: children.defaults,
            fonts: children.fonts,
            boxes: children.boxes,
        })
    }
}

impl Children {
    /// Reads the boxes, each step while any work is left.
    fn read(
        &mut self,
        raw: &[u8],
        limits: ConfigLimits,
        unicode_font_names: bool,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ConfigStatus> {
        loop {
            cancelled(cancel)?;
            match &mut self.step {
                Child::Done => return Ok(ConfigStatus::Ready),
                _ if work.remaining() == 0 => return Ok(ConfigStatus::Yield),
                Child::Header { bytes, read } => {
                    if self.at == raw.len() && *read == 0 {
                        // TS 126 245 §5.16 requires a font table in the sample description.
                        if self.font_table == FontTable::Missing {
                            return Err(Error::Invalid("tx3g font table absent"));
                        }
                        self.step = Child::Done;
                        continue;
                    }
                    let header = match *read {
                        0..8 => 8,
                        _ => Header::length([bytes[0], bytes[1], bytes[2], bytes[3]]),
                    };
                    if *read < header {
                        let offset = self.at.checked_add(*read).ok_or(Error::Overflow)?;
                        read_byte(raw, offset, bytes, read, work)?;
                        continue;
                    }
                    let modifier = box_header(*bytes, self.at, header, raw.len())?;
                    if self.boxes.len() >= limits.max_boxes {
                        return Err(Error::Policy("tx3g configuration box count"));
                    }
                    let Modifier { kind, range } = modifier.clone();
                    self.boxes.try_push(modifier)?;
                    work.take(1);
                    if kind == *b"ftab" {
                        if self.font_table == FontTable::Present {
                            return Err(Error::Invalid("duplicate tx3g font table"));
                        }
                        self.font_table = FontTable::Present;
                        self.at = range.start + header;
                        self.step = Child::FontCount {
                            end: range.end,
                            bytes: [0; 2],
                            read: 0,
                        };
                    } else {
                        self.at = range.end;
                        self.step = Child::HEADER;
                    }
                }
                Child::FontCount { end, bytes, read } => {
                    if *read < 2 {
                        read_byte(&raw[..*end], self.at, bytes, read, work)?;
                        self.at += 1;
                    } else {
                        let left = usize::from(u16::from_be_bytes(*bytes));
                        if left > limits.max_fonts {
                            return Err(Error::Policy("tx3g font count"));
                        }
                        self.step = Child::FontHeader {
                            end: *end,
                            left,
                            bytes: [0; 3],
                            read: 0,
                        };
                    }
                }
                Child::FontHeader {
                    end,
                    left,
                    bytes,
                    read,
                } => {
                    if *left == 0 {
                        if self.at != *end {
                            return Err(Error::Invalid("tx3g font table trailing bytes"));
                        }
                        self.step = Child::HEADER;
                        continue;
                    }
                    if *read < 3 {
                        read_byte(&raw[..*end], self.at, bytes, read, work)?;
                        self.at += 1;
                    } else {
                        let [id_high, id_low, length] = *bytes;
                        let name_end = self
                            .at
                            .checked_add(usize::from(length))
                            .ok_or(Error::Overflow)?;
                        if name_end > *end {
                            return Err(Error::Truncated);
                        }
                        let name = self.at..name_end;
                        let decoder = if unicode_font_names {
                            Name::Probe(Probe::new(name.clone(), Selector::Tx3g))
                        } else {
                            Name::Scalars(Cursor::new(name.clone(), Resolved::UTF8))
                        };
                        self.at = name.end;
                        self.step = Child::FontName {
                            end: *end,
                            left: *left,
                            font: FontRecord {
                                id: u16::from_be_bytes([id_high, id_low]),
                                name_range: name,
                            },
                            name: decoder,
                        };
                    }
                }
                Child::FontName {
                    end,
                    left,
                    font,
                    name,
                } => match name {
                    Name::Probe(probe) => {
                        let Some((encoding, range)) = probe.poll(raw, work, cancel)? else {
                            return Ok(ConfigStatus::Yield);
                        };
                        *name = Name::Scalars(Cursor::new(range, encoding));
                    }
                    Name::Scalars(cursor) => match cursor.poll(raw, work, cancel)? {
                        Poll::Yield => return Ok(ConfigStatus::Yield),
                        Poll::Ready(_) => {}
                        Poll::End => {
                            self.fonts.try_push(font.clone())?;
                            work.take(1);
                            self.step = Child::FontHeader {
                                end: *end,
                                left: *left - 1,
                                bytes: [0; 3],
                                read: 0,
                            };
                        }
                    },
                },
            }
        }
    }
}

/// Reads one fixed-field byte after the poll loop has established available work.
fn read_byte(
    raw: &[u8],
    at: usize,
    buffer: &mut [u8],
    read: &mut usize,
    work: &mut WorkBudget,
) -> Result<()> {
    let byte = *raw.get(at).ok_or(Error::Truncated)?;
    work.take(1);
    buffer[*read] = byte;
    *read += 1;
    Ok(())
}

/// Reads the size and type of a complete box header within a sample description.
fn box_header(bytes: [u8; 16], start: usize, header: usize, length: usize) -> Result<Modifier> {
    let (wire, extension) = Header::buffered(bytes);
    let header = header + if wire.kind == *b"uuid" { 16 } else { 0 };
    let end = wire.end(extension, start, header, length)?;
    Ok(Modifier {
        kind: wire.kind,
        range: start..end,
    })
}
