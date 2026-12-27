//! ASS packets converted with the charset labels FFmpeg accepts through
//! Linux/glibc `iconv`, re-exported as [`crate::compat::charset`].
//!
//! The source stays an [`Format::OpaqueAss`] cue with every byte. This
//! operation does not render ASS or reproduce decoder return codes, and its
//! labels hold for that repertoire only.
use super::charset::{
    Charset, CharsetJob, CharsetStatus, ConvertedText, MAX_LABEL_BYTES,
    multibyte::MultibyteCharset as M,
};
use super::{Cue, Encoding, Format, Input, Limits, session::Session, validate_input};
use crate::cancelled;
use std::{ops::Range, sync::atomic::AtomicBool};
use triergon_core::{Backpressure, Budget, Error, Result, WorkBudget};

/// A multibyte repertoire of the subtitle receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// CP936 with the single-byte euro and no GB18030 four-byte codes.
    Gbk,
    /// GNU Big5 charmap 0.92, used for the `big5` and `cp950` labels.
    Big5,
    /// Historical Shift-JIS with yen at 0x5C and overline at 0x7E.
    ShiftJis,
    /// KS X 1001:2002 with C1 controls at 0x80–0x9F.
    EucKr,
}

/// The charset FFmpeg with Linux/glibc `iconv` converts for `label`, matched
/// ASCII case-insensitively: gbk, cp936, windows-936, big5, big-5,
/// shift_jis, shift-jis, sjis, euc-kr, cp932, cp949, cp950, latin1,
/// iso-8859-1, windows-1251 or windows-1252. `Error::Limit` for a label over
/// 256 bytes, `Error::Unsupported` for any other. It differs from
/// [`Charset::from_label`] and
/// [`MultibyteCharset::from_label`](M::from_label): gbk, cp936, windows-936,
/// big5, big-5, shift_jis, shift-jis, sjis, cp950 and euc-kr resolve to the
/// receiver [`Profile`]s.
#[inline]
pub fn receiver_charset(label: &[u8]) -> Result<Charset> {
    // The decoders open with euc-kr most; its test is inlined into them.
    if label.eq_ignore_ascii_case(b"euc-kr") {
        return Ok(Charset::Multibyte(Profile::EucKr.multibyte()));
    }
    other_receiver_charset(label)
}

/// [`receiver_charset`] for every label but euc-kr.
fn other_receiver_charset(label: &[u8]) -> Result<Charset> {
    crate::bound_bytes(label.len(), MAX_LABEL_BYTES)?;
    let is = |name: &[u8]| label.eq_ignore_ascii_case(name);
    let profile = if is(b"gbk") || is(b"cp936") || is(b"windows-936") {
        Profile::Gbk.multibyte()
    } else if is(b"big5") || is(b"big-5") {
        Profile::Big5.multibyte()
    } else if is(b"shift_jis") || is(b"shift-jis") || is(b"sjis") {
        Profile::ShiftJis.multibyte()
    } else if is(b"cp932") {
        M::WINDOWS_932
    } else if is(b"cp949") {
        M::WINDOWS_949
    } else if is(b"cp950") {
        // glibc converts cp950 with its Big5 charmap.
        Profile::Big5.multibyte()
    } else if is(b"latin1") || is(b"iso-8859-1") {
        // Latin-1 keeps 0x80 to 0x9F as the C1 controls; the Windows code
        // pages below refuse the bytes their tables leave undefined.
        return Ok(Charset::Latin1);
    } else if is(b"windows-1251") {
        return Ok(Charset::Windows1251);
    } else if is(b"windows-1252") {
        return Ok(Charset::Windows1252);
    } else {
        return Err(Error::Unsupported("charset label the receiver lacks"));
    };
    Ok(Charset::Multibyte(profile))
}

/// How a packet's conversion ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The packet converted to UTF-8.
    Converted,
    /// The packet has no charset label, or one the repertoire lacks; nothing
    /// was converted.
    UnsupportedLabel,
    /// The conversion failed with this error, neither cancellation nor
    /// backpressure; nothing was converted.
    ConversionRefused(Error),
}
/// What [`AssPacketJob::poll`] reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketStatus {
    /// The work budget ran out. Poll again with more work.
    Yield,
    /// The pool is short of room. The packet stays pending.
    Backpressure(Backpressure),
    /// The view is ready; take it with
    /// [`take_output`](AssPacketJob::take_output).
    Ready,
}
/// A converted ASS packet: its source cue, the outcome, the whole converted
/// text, the part before its first NUL, which FFmpeg keeps, and the text
/// after the eighth comma. The ASS fields are not validated.
#[derive(Debug)]
pub struct PacketView {
    source: Cue,
    outcome: Outcome,
    converted: Option<ConvertedText>,
    visible: Range<usize>,
    text: Option<Range<usize>>,
}
impl PacketView {
    /// The cue the packet was read into, its input unchanged.
    pub fn source(&self) -> &Cue {
        &self.source
    }
    /// How the conversion ended.
    pub fn outcome(&self) -> Outcome {
        self.outcome
    }
    /// The whole conversion, NULs included; `None` unless converted.
    pub fn converted(&self) -> Option<&ConvertedText> {
        self.converted.as_ref()
    }
    /// The converted text before its first NUL; `None` unless converted.
    pub fn visible(&self) -> Option<&[u8]> {
        self.converted
            .as_ref()
            .map(|c| &c.utf8.as_ref()[self.visible.clone()])
    }
    /// The visible text after its eighth comma, the event's `Text` field;
    /// `None` with fewer than eight commas or nothing converted.
    pub fn text(&self) -> Option<&[u8]> {
        self.text
            .as_ref()
            .and_then(|r| self.converted.as_ref().map(|c| &c.utf8.as_ref()[r.clone()]))
    }
}
/// Converts one complete ASS packet with its charset label, as FFmpeg's
/// `sub_charenc` conversion does, into a [`PacketView`]. The input is
/// checked as [`super::Extractor::provide`] checks it. Backpressure and
/// cancellation are resumable.
#[derive(Debug)]
pub struct AssPacketJob {
    pool: Budget,
    limits: Limits,
    state: State,
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "The state is stepped in place; the conversion stays inline rather than in an allocation the pool does not charge."
)]
enum State {
    /// Reading the packet into its cue.
    Extract(Input, Session),
    /// The cue, how far its conversion has got and, once it is over, how it
    /// ended.
    Packet(Cue, Step, Option<Outcome>),
    /// It failed or was taken: what every later call returns.
    Ended(Error),
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "The step is advanced in place; the conversion stays inline rather than in an allocation the pool does not charge."
)]
enum Step {
    /// The charset label is not resolved yet.
    Label,
    /// Converting the payload.
    Convert(CharsetJob),
    /// Scanning the conversion for its first NUL and its eighth comma.
    Scan {
        converted: ConvertedText,
        at: usize,
        commas: u8,
        text_at: Option<usize>,
    },
}

impl AssPacketJob {
    /// A job converting `input`, whose label resolves with
    /// [`receiver_charset`]. `Error::Unsupported` unless the input is
    /// [`Format::OpaqueAss`] with [`Encoding::Opaque`]; an input that
    /// [`super::Extractor::provide`] refuses for `generation` and `limits` fails
    /// with its error.
    pub fn new(pool: &Budget, input: Input, limits: Limits, generation: u64) -> Result<Self> {
        if input.format != Format::OpaqueAss || input.encoding != Encoding::Opaque {
            return Err(Error::Unsupported("receiver requires opaque ASS packet"));
        }
        validate_input(pool, limits, generation, &input)?;
        let session = Session::new(&input, false);
        Ok(Self {
            pool: pool.clone(),
            limits,
            state: State::Extract(input, session),
        })
    }
    /// Reads, converts and scans the packet, spending `work`: the
    /// conversion's units and one per converted byte scanned for commas and
    /// NUL. `Error::Invalid` once the view is taken. An error other than
    /// cancellation ends the job, and every later call returns it.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<PacketStatus> {
        match self.advance(work, cancel) {
            Err(Error::Backpressure(pressure)) => Ok(PacketStatus::Backpressure(pressure)),
            Err(error) if error != Error::Cancelled => {
                self.state = State::Ended(error);
                Err(error)
            }
            result => result,
        }
    }

    fn advance(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<PacketStatus> {
        loop {
            cancelled(cancel)?;
            match &mut self.state {
                State::Ended(error) => return Err(*error),
                State::Packet(_, _, Some(_)) => return Ok(PacketStatus::Ready),
                _ if work.remaining() == 0 => return Ok(PacketStatus::Yield),
                State::Extract(input, session) => {
                    let Some(cue) = session.step(input, &self.pool, self.limits, work, cancel)?
                    else {
                        return Ok(PacketStatus::Yield);
                    };
                    self.state = State::Packet(cue, Step::Label, None);
                }
                State::Packet(source, step, outcome) => {
                    *outcome = step.advance(source, &self.pool, self.limits, work, cancel)?;
                    if outcome.is_none() {
                        return Ok(PacketStatus::Yield);
                    }
                }
            }
        }
    }
    /// The view, once [`poll`](Self::poll) reported
    /// [`PacketStatus::Ready`]; `Error::Invalid` before then and once taken.
    pub fn take_output(&mut self, cancel: &AtomicBool) -> Result<PacketView> {
        cancelled(cancel)?;
        let taken = State::Ended(Error::Invalid("receiver output already taken"));
        match std::mem::replace(&mut self.state, taken) {
            State::Packet(source, step, Some(outcome)) => {
                Ok(PacketView::new(source, outcome, step))
            }
            state => {
                let error = match state {
                    State::Ended(error) => error,
                    _ => Error::Invalid("receiver output not ready"),
                };
                self.state = state;
                Err(error)
            }
        }
    }
}

impl Step {
    /// Advances the conversion of `source`; the outcome once it has ended,
    /// `None` when `work` runs out first.
    fn advance(
        &mut self,
        source: &Cue,
        pool: &Budget,
        limits: Limits,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<Outcome>> {
        loop {
            match self {
                Self::Label => {
                    if !work.try_charge(1) {
                        return Ok(None);
                    }
                    let charset = match source.input.charset_label.as_ref() {
                        Some(name) => receiver_charset(name.as_ref()),
                        None => Err(Error::Unsupported("receiver charset declaration absent")),
                    };
                    let charset = match charset {
                        Err(Error::Unsupported(_)) => return Ok(Some(Outcome::UnsupportedLabel)),
                        result => result?,
                    };
                    *self = Self::Convert(CharsetJob::new(
                        pool,
                        &source.input.payload,
                        source.input.charset_label.as_ref(),
                        charset,
                        limits,
                    )?);
                }
                Self::Convert(converter) => match converter.poll(work, cancel) {
                    Ok(CharsetStatus::Yield) => return Ok(None),
                    Ok(CharsetStatus::Ready) => {
                        *self = Self::Scan {
                            converted: converter.take_output(cancel)?,
                            at: 0,
                            commas: 0,
                            text_at: None,
                        };
                    }
                    Err(e @ (Error::Cancelled | Error::Backpressure { .. })) => return Err(e),
                    Err(e) => return Ok(Some(Outcome::ConversionRefused(e))),
                },
                Self::Scan {
                    converted,
                    at,
                    commas,
                    text_at,
                } => {
                    let bytes = converted.utf8.as_ref();
                    while *at < bytes.len() {
                        cancelled(cancel)?;
                        if !work.try_charge(1) {
                            return Ok(None);
                        }
                        let byte = bytes[*at];
                        if byte == 0 {
                            break;
                        }
                        if byte == b',' && *commas < 8 {
                            *commas += 1;
                            if *commas == 8 {
                                *text_at = Some(*at + 1);
                            }
                        }
                        *at += 1;
                    }
                    return Ok(Some(Outcome::Converted));
                }
            }
        }
    }
}

impl PacketView {
    /// The view of `source` once its conversion ended with `outcome`; the
    /// visible text ends where the scan stopped, at the first NUL or the end.
    fn new(source: Cue, outcome: Outcome, step: Step) -> Self {
        let (converted, end, text_at) = match step {
            Step::Scan {
                converted,
                at,
                text_at,
                ..
            } => (Some(converted), at, text_at),
            Step::Label | Step::Convert(_) => (None, 0, None),
        };
        Self {
            source,
            outcome,
            converted,
            visible: 0..end,
            text: text_at.map(|start| start..end),
        }
    }
}
