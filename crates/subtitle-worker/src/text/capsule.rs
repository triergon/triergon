//! The session capsule (`TRSTXT01`): a codec, a charset label and the decoder
//! opens, packets and flushes of one session, big-endian.

use super::Receiver;
use triergon_core::{Budget, Bytes, TimeBase};
use triergon_harness_runner::Result;
use triergon_subtitles::compat::{ass, mov_text};

/// A decoder open and what the capsule does with that decoder.
pub(super) struct Open {
    pub(super) timebase: Option<TimeBase>,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) extradata: Option<Bytes>,
    /// The packets and flushes until the next open.
    pub(super) ops: Vec<Op>,
}

pub(super) struct Packet {
    pub(super) clock: mov_text::Clock,
    pub(super) payload: Bytes,
}

pub(super) enum Op {
    Packet(Packet),
    Flush,
}

pub(super) struct Session {
    pub(super) label: Option<Bytes>,
    pub(super) opens: Vec<Open>,
}

// Sharing this cursor with the PGS reader adds 800 instructions on a large DVB region workload.
struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.at.checked_add(n).ok_or("capsule offset overflow")?;
        let value = self.bytes.get(self.at..end).ok_or("truncated capsule")?;
        self.at = end;
        Ok(value)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into()?))
    }
    fn known(&mut self) -> Result<Option<i64>> {
        let known = self.byte()?;
        let value = i64::from_be_bytes(self.take(8)?.try_into()?);
        match known {
            0 => Ok(None),
            1 => Ok(Some(value)),
            _ => Err("capsule clock flag".into()),
        }
    }
}

/// Parses a session capsule, loading every byte string outside the measured
/// operation.
pub(super) fn parse(pool: &Budget, raw: &[u8]) -> Result<(u8, Session)> {
    let mut c = Cursor { bytes: raw, at: 0 };
    if c.take(8)? != b"TRSTXT01" {
        return Err("not a subtitle text capsule".into());
    }
    let codec = c.byte()?;
    if codec != mov_text::Decoder::CODEC && codec != ass::Decoder::CODEC {
        return Err("capsule codec".into());
    }
    let label = match c.u16()? {
        0 => None,
        size => Some(Bytes::copy_from_slice(pool, c.take(size.into())?)?),
    };
    if codec == mov_text::Decoder::CODEC && label.is_some() {
        return Err("mov_text takes no charset label".into());
    }
    let count = c.u32()?;
    if count > 4096 {
        return Err("capsule operation limit".into());
    }
    let mut opens: Vec<Open> = Vec::new();
    // An operation before the first open.
    let mut unopened = false;
    for _ in 0..count {
        let op = match c.byte()? {
            b'O' => {
                let numerator = c.u32()?;
                let denominator = c.u32()?;
                let width = c.u32()?;
                let height = c.u32()?;
                let present = c.byte()?;
                let size = c.u32()? as usize;
                if present > 1 || (present == 0 && size != 0) {
                    return Err("capsule extradata".into());
                }
                let extradata = match present {
                    1 => Some(Bytes::copy_from_slice(pool, c.take(size)?)?),
                    _ => None,
                };
                opens.push(Open {
                    timebase: (numerator != 0)
                        .then(|| TimeBase::new(u64::from(numerator), u64::from(denominator)))
                        .transpose()?,
                    width,
                    height,
                    extradata,
                    ops: Vec::new(),
                });
                continue;
            }
            b'P' => {
                let pts = c.known()?;
                let duration = c.known()?;
                let size = c.u32()? as usize;
                Op::Packet(Packet {
                    clock: mov_text::Clock {
                        pts,
                        dts: None,
                        duration,
                    },
                    payload: Bytes::copy_from_slice(pool, c.take(size)?)?,
                })
            }
            b'F' => Op::Flush,
            _ => return Err("capsule operation".into()),
        };
        match opens.last_mut() {
            Some(open) => open.ops.push(op),
            None => unopened = true,
        }
    }
    if c.at != raw.len() || opens.is_empty() || unopened {
        return Err("capsule must start with an open and end with its last operation".into());
    }
    Ok((codec, Session { label, opens }))
}
