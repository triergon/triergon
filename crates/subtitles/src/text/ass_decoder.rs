//! The ASS receiver decodes the packet up to its first NUL.
//! Empty packets, refused charset conversions and text outside the
//! receiver's UTF-8 repertoire produce no subtitle.

use super::charset::{Charset, CharsetJob, CharsetStatus};
use super::decoded::{Clock, Subtitle};
use super::receiver_charset::receiver_charset;
use super::{Limits, check_bytes};
use crate::cancelled;
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Bytes, Error, Result, TimeBase, WorkBudget};

/// The decoder options that change its output.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// The packet time base; without one a subtitle has no PTS or duration.
    pub packet_timebase: Option<TimeBase>,
}

/// What [`Decoder::poll`] produced.
#[derive(Debug)]
pub enum Status {
    /// The work budget ran out; poll again.
    Yield,
    /// The packet is decoded, to a subtitle or to none.
    // A separate Nothing variant adds 1.6725% on the empty EUC-KR packet workload.
    Ready(Option<Subtitle>),
    /// No packet is being decoded.
    NeedInput,
}

/// FFmpeg's `ass` decoder.
#[derive(Debug)]
pub struct Decoder {
    pool: Budget,
    limits: Limits,
    options: Options,
    header: Option<Bytes>,
    charset: Option<(Bytes, Charset)>,
    /// The clock of the packet being decoded.
    // Moving the time base into the packet clock adds 0.155% instructions on an invalid UTF-8 packet.
    clock: Clock,
    // One enum of these (repr(u8), stored per arm, one loop): +7 per packet (+0.92%).
    /// Converting the packet from the label's charset.
    converter: Option<CharsetJob>,
    /// Checking the text, with how many of its bytes are paid for.
    check: Option<(Bytes, usize)>,
    /// The packet is decoded to no subtitle.
    nothing: bool,
}

impl Decoder {
    /// Opens the decoder with the codec configuration `header` and the
    /// charset `label`; `Error::Unsupported` for a label the receiver lacks.
    /// Both must belong to `pool` and fit the configured byte limits.
    pub fn new(
        pool: &Budget,
        header: Option<&Bytes>,
        label: Option<&Bytes>,
        options: Options,
        limits: Limits,
    ) -> Result<Self> {
        if let Some(header) = header {
            check_bytes(pool, header, limits.max_config_bytes)?;
        }
        let charset = label
            .map(|label| {
                check_bytes(pool, label, limits.max_label_bytes)?;
                Ok::<_, Error>((label.clone(), receiver_charset(label.as_ref())?))
            })
            .transpose()?;
        Ok(Self {
            pool: pool.clone(),
            limits,
            options,
            header: header.cloned(),
            charset,
            clock: Clock::default(),
            converter: None,
            check: None,
            nothing: false,
        })
    }

    /// The subtitle header: the codec configuration, or nothing.
    pub fn header(&self) -> &[u8] {
        self.header.as_ref().map_or(&[], Bytes::as_ref)
    }

    /// Starts decoding `packet`; [`poll`](Self::poll) until it is decoded.
    /// The packet must belong to the same pool and fit the input byte limit.
    pub fn provide(&mut self, packet: &Bytes, clock: Clock) -> Result<()> {
        if self.converter.is_some() || self.check.is_some() || self.nothing {
            return Err(Error::Invalid("a packet is already being decoded"));
        }
        match &self.charset {
            Some((label, charset)) if !packet.is_empty() => {
                self.converter = Some(CharsetJob::new(
                    &self.pool,
                    packet,
                    Some(label),
                    *charset,
                    self.limits,
                )?);
            }
            _ => {
                check_bytes(&self.pool, packet, self.limits.max_input_bytes)?;
                if packet.is_empty() {
                    self.nothing = true;
                } else {
                    self.check = Some((packet.clone(), 0));
                }
            }
        }
        self.clock = clock;
        Ok(())
    }

    /// Advances the packet being decoded; each byte converted or checked
    /// costs one unit.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Status> {
        cancelled(cancel)?;
        if std::mem::take(&mut self.nothing) {
            return Ok(Status::Ready(None));
        }
        if let Some(converter) = self.converter.as_mut() {
            match converter.poll(work, cancel) {
                Ok(CharsetStatus::Yield) => return Ok(Status::Yield),
                Ok(CharsetStatus::Ready) => {
                    self.check = Some((converter.take_output(cancel)?.utf8, 0));
                    self.converter = None;
                }
                Err(error @ (Error::Cancelled | Error::Backpressure { .. })) => return Err(error),
                Err(error) => {
                    self.converter = None;
                    return match error {
                        // The charset refuses the packet.
                        Error::Invalid(_) | Error::Truncated => Ok(Status::Ready(None)),
                        error => Err(error),
                    };
                }
            }
        }
        let Some((text, paid)) = self.check.as_mut() else {
            return Ok(Status::NeedInput);
        };
        *paid +=
            usize::try_from(work.take((text.len() - *paid) as u64)).map_err(|_| Error::Overflow)?;
        if *paid < text.len() {
            return Ok(Status::Yield);
        }
        let Some((text, _)) = self.check.take() else {
            return Ok(Status::NeedInput);
        };
        let end = text
            .as_ref()
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(text.len());
        let valid = super::is_ass_utf8!(&text.as_ref()[..end]);
        Ok(Status::Ready(if valid {
            crate::bound_bytes(end, self.limits.max_decoded_bytes)?;
            Some(Subtitle::at(
                text.slice(0..end)?,
                self.clock,
                self.options.packet_timebase,
            )?)
        } else {
            None
        }))
    }
}
