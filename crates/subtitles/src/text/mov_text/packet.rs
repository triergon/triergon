//! One tx3g sample decoded as the `mov_text` decoder decodes it: the modifier
//! boxes it reads, then the ASS event written forward from the text.
mod render;

use super::{
    Clock, Decoded, Funding, Limits, Options, Output, Subtitle,
    config::{Configuration, Style, until_nul},
    write::Writer,
};
use crate::cancelled;
use crate::text::Input;
use render::Stage;
use std::{fmt::Write, sync::atomic::AtomicBool};
use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};

/// Room for the event prefix: the read order, at most ten digits, the fixed
/// fields and a wrap tag.
const PREFIX_BYTES: usize = 64;
#[derive(Debug, Clone, Copy)]
struct Span {
    start: u16,
    end: u16,
    style: Style,
}
/// A modifier box the decoder reads; it skips every other kind.
#[derive(Debug, Clone, Copy)]
enum Modifier {
    Styles,
    Highlight,
    HighlightColour,
    Wrap,
}
impl Modifier {
    fn of(kind: [u8; 4]) -> Option<Self> {
        match &kind {
            b"styl" => Some(Self::Styles),
            b"hlit" => Some(Self::Highlight),
            b"hclr" => Some(Self::HighlightColour),
            b"twrp" => Some(Self::Wrap),
            _ => None,
        }
    }
    /// The bytes of the box's fixed fields; a shorter box is skipped.
    fn fixed_bytes(self) -> usize {
        match self {
            Self::Styles => 2,
            Self::Highlight | Self::HighlightColour => 4,
            Self::Wrap => 1,
        }
    }
}
/// The size and type fields of a box.
struct BoxHeader {
    /// The bytes of these fields.
    length: usize,
    /// The declared size of the box, saturated.
    size: usize,
    modifier: Option<Modifier>,
}
impl BoxHeader {
    /// The header `bytes` start with; `None` when they end within it.
    // Sharing the strict readers' buffered header adds 0.2241% on the UTF-8 refusal-and-retry stream.
    fn read(bytes: &[u8]) -> Option<Self> {
        let (&[a, b, c, d, kind @ ..], rest) = bytes.split_first_chunk::<8>()?;
        let (length, size) = match u32::from_be_bytes([a, b, c, d]) {
            // A size of 1 is followed by a 64-bit size.
            1 => (16, u64::from_be_bytes(*rest.first_chunk()?)),
            size => (8, u64::from(size)),
        };
        Some(Self {
            length,
            size: usize::try_from(size).unwrap_or(usize::MAX),
            modifier: Modifier::of(kind),
        })
    }
}
#[derive(Debug, Clone, Copy)]
#[repr(u8)]
enum Phase {
    Begin,
    BoxHeader,
    /// The fixed fields of a box the decoder reads.
    BoxBody(Modifier),
    /// The style records of a `styl` box still to read.
    Styles(u16),
    Skip,
    Validate,
    Prefix,
    Render,
    Freeze,
    /// Ended: an empty sample, which gives no subtitle.
    Empty,
    /// Ended: refused. `true` when its text, or a font name it would write,
    /// was refused: the call then still takes a read order.
    Refused(bool),
    /// Ended: the event is written.
    Written,
}
#[derive(Debug)]
pub(super) struct PacketJob {
    input: Input,
    clock: Clock,
    phase: Phase,
    text_end: usize,
    visible_end: usize,
    at: usize,
    box_end: usize,
    box_count: usize,
    styles: BudgetVec<Span>,
    highlight: Option<(u16, u16)>,
    highlight_color: Option<[u8; 4]>,
    wrap: Option<u8>,
    text_at: usize,
    character: usize,
    selected: usize,
    stage: Stage,
    font_at: usize,
    color: u32,
    writer: Writer<PREFIX_BYTES>,
}
impl PacketJob {
    pub(super) fn new(input: Input, clock: Clock, pool: &Budget) -> Self {
        Self {
            input,
            clock,
            phase: Phase::Begin,
            text_end: 0,
            visible_end: 0,
            at: 0,
            box_end: 0,
            box_count: 0,
            styles: BudgetVec::new(pool),
            highlight: None,
            highlight_color: None,
            wrap: None,
            text_at: 2,
            character: 0,
            selected: 0,
            stage: Stage::Reset,
            font_at: 0,
            color: 0,
            writer: Writer::new(pool),
        }
    }
    pub(super) fn ready(&self) -> bool {
        matches!(
            self.phase,
            Phase::Empty | Phase::Refused(_) | Phase::Written
        )
    }
    pub(super) fn advances_read_order(&self) -> bool {
        matches!(self.phase, Phase::Refused(true) | Phase::Written)
    }
    fn bytes(&self) -> &[u8] {
        self.input.payload.as_ref()
    }
    fn validation(&mut self) {
        self.at = 2;
        self.visible_end = self.text_end;
        self.phase = Phase::Validate;
    }

    // Splitting the modifier header and body reads costs up to 0.165% more instructions.
    pub(super) fn poll(
        &mut self,
        config: &Configuration,
        limits: Limits,
        read_order: i32,
        funding: &mut Funding,
        caller: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        loop {
            cancelled(cancel)?;
            match self.phase {
                Phase::Empty | Phase::Refused(_) | Phase::Written => return Ok(true),
                Phase::Begin => {
                    let size = self.bytes().len();
                    if !funding.pay(size.clamp(1, 2), caller)? {
                        return Ok(false);
                    }
                    if size == 0 {
                        self.phase = Phase::Empty;
                    } else if size < 2 {
                        self.phase = Phase::Refused(false);
                    } else {
                        let length =
                            usize::from(u16::from_be_bytes([self.bytes()[0], self.bytes()[1]]));
                        if size == 2 {
                            self.phase = if length == 0 {
                                Phase::Empty
                            } else {
                                Phase::Refused(false)
                            };
                        } else {
                            self.text_end = (length + 2).min(size);
                            self.at = self.text_end;
                            self.phase = Phase::BoxHeader;
                        }
                    }
                    funding.commit();
                }
                Phase::BoxHeader => {
                    let rest = &self.bytes()[self.at..];
                    let remaining = rest.len();
                    let header = BoxHeader::read(rest);
                    let read = header.as_ref().map_or(remaining.max(1), |h| h.length);
                    if !funding.pay(read, caller)? {
                        return Ok(false);
                    }
                    let Some(header) = header.filter(|h| h.size <= remaining) else {
                        funding.commit();
                        self.validation();
                        continue;
                    };
                    if header.size < header.length {
                        funding.commit();
                        self.phase = Phase::Refused(false);
                        continue;
                    }
                    if self.box_count >= limits.max_boxes {
                        return Err(Error::Policy("mov_text modifier box count"));
                    }
                    self.box_end = self.at + header.size;
                    self.at += header.length;
                    self.box_count += 1;
                    self.phase = header.modifier.map_or(Phase::Skip, Phase::BoxBody);
                    funding.commit();
                }
                Phase::BoxBody(modifier) => {
                    let available = self.box_end - self.at;
                    let needed = modifier.fixed_bytes();
                    if available < needed {
                        self.phase = Phase::Skip;
                        continue;
                    }
                    if !funding.pay(needed, caller)? {
                        return Ok(false);
                    }
                    let bytes = &self.bytes()[self.at..self.at + needed];
                    let next = match modifier {
                        Modifier::Styles => {
                            let count = u16::from_be_bytes([bytes[0], bytes[1]]);
                            if 12 * usize::from(count) + 2 <= available {
                                if usize::from(count) > limits.max_styles {
                                    return Err(Error::Policy("mov_text style record count"));
                                }
                                self.styles.clear();
                                Phase::Styles(count)
                            } else {
                                Phase::Skip
                            }
                        }
                        Modifier::Highlight => {
                            self.highlight = Some((
                                u16::from_be_bytes([bytes[0], bytes[1]]),
                                u16::from_be_bytes([bytes[2], bytes[3]]),
                            ));
                            Phase::Skip
                        }
                        Modifier::HighlightColour => {
                            self.highlight_color = Some([bytes[0], bytes[1], bytes[2], bytes[3]]);
                            Phase::Skip
                        }
                        Modifier::Wrap => {
                            self.wrap = Some(bytes[0]);
                            Phase::Skip
                        }
                    };
                    self.phase = next;
                    self.at += needed;
                    funding.commit();
                }
                Phase::Styles(left) => {
                    if left == 0 {
                        self.phase = Phase::Skip;
                        continue;
                    }
                    let moving = if self.styles.len() == self.styles.capacity() {
                        self.styles
                            .len()
                            .checked_mul(size_of::<Span>())
                            .ok_or(Error::Overflow)?
                    } else {
                        0
                    };
                    if !funding.pay(12usize.checked_add(moving).ok_or(Error::Overflow)?, caller)? {
                        return Ok(false);
                    }
                    let b = &self.bytes()[self.at..self.at + 12];
                    let span = Span {
                        start: u16::from_be_bytes([b[0], b[1]]),
                        end: u16::from_be_bytes([b[2], b[3]]),
                        style: Style::read(&b[4..12]),
                    };
                    let previous = self.styles.as_mut_slice().last_mut();
                    if span.end < span.start
                        || previous.as_ref().is_some_and(|p| span.start < p.end)
                    {
                        self.styles.clear();
                        self.phase = Phase::Skip;
                    } else {
                        if span.start != span.end && span.style != config.style {
                            match previous {
                                Some(p) if p.end == span.start && p.style == span.style => {
                                    p.end = span.end;
                                }
                                _ => self.styles.try_push(span)?,
                            }
                        }
                        self.phase = Phase::Styles(left - 1);
                    }
                    self.at += 12;
                    funding.commit();
                }
                Phase::Skip => {
                    if !funding.pay((self.box_end - self.at).max(1), caller)? {
                        return Ok(false);
                    }
                    self.at = self.box_end;
                    self.phase = Phase::BoxHeader;
                    funding.commit();
                }
                Phase::Validate => {
                    // The visible text runs to the first NUL; it must be UTF-8
                    // without U+FFFE.
                    if !funding.pay((self.text_end - self.at).max(1), caller)? {
                        return Ok(false);
                    }
                    funding.commit();
                    let text = &self.bytes()[self.at..self.text_end];
                    let visible = until_nul(text);
                    if is_valid_text(visible) {
                        self.visible_end = self.at + visible.len();
                        self.phase = Phase::Prefix;
                    } else {
                        self.phase = Phase::Refused(true);
                    }
                }
                Phase::Prefix => {
                    if !funding.pay(1, caller)? {
                        return Ok(false);
                    }
                    write!(self.writer.pending, "{read_order},0,Default,,0,0,0,,")
                        .map_err(|_| Error::Overflow)?;
                    if self.text_end > 2
                        && let Some(wrap) = self.wrap
                    {
                        self.writer.pending.append(if wrap == 1 {
                            b"{\\q1}"
                        } else {
                            b"{\\q2}"
                        })?;
                    }
                    self.color = config.style.color;
                    // The prefix and the text, as most events are; tags and
                    // line breaks grow it further.
                    self.writer
                        .reserve(64 + (self.visible_end - self.text_at).min(limits.max_ass_bytes))
                        .inspect_err(|_| self.writer.pending.clear())?;
                    self.phase = Phase::Render;
                    funding.commit();
                }
                Phase::Render => {
                    if !self.writer.drain(limits.max_ass_bytes, funding, caller)? {
                        return Ok(false);
                    }
                    let boundary = self.next_boundary();
                    let transition = self.stage != Stage::Reset || boundary == self.character;
                    // A NUL ends the visible text after the transitions at
                    // it; the end of the text has none.
                    if self.text_at == self.visible_end
                        && !(transition && self.visible_end < self.text_end)
                    {
                        self.phase = Phase::Freeze;
                        continue;
                    }
                    if transition {
                        if !self.render_transition(config, limits, funding, caller)? {
                            return Ok(false);
                        }
                    } else if !self.render_run(boundary, limits, funding, caller)? {
                        return Ok(false);
                    }
                }
                Phase::Freeze => {
                    if !self.writer.freeze(funding, caller)? {
                        return Ok(false);
                    }
                    self.phase = Phase::Written;
                }
            }
        }
    }
    /// The output: the subtitle of the written event, a refusal, or nothing
    /// for an empty sample.
    pub(super) fn take_output(mut self, options: Options) -> Result<Output> {
        let decoded = match self.writer.frozen.take() {
            Some(ass) => Decoded::Ready(Subtitle::at(ass, self.clock, options.packet_timebase)?),
            None if matches!(self.phase, Phase::Refused(_)) => Decoded::Refused,
            None => Decoded::Nothing,
        };
        Ok(Output {
            input: self.input,
            clock: self.clock,
            decoded,
        })
    }
}
/// Whether text the reference writes is accepted: UTF-8 without U+FFFE.
fn is_valid_text(bytes: &[u8]) -> bool {
    bytes.is_ascii() || crate::text::is_ass_utf8!(bytes)
}
