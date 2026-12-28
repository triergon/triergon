//! The bit readers, stepped by a script.

use std::str;

use triergon_bitstream::{
    BitCursor, BitReader, BitSource, CachedBitReader, LsbReader, Reader, RiceReader, Window,
};
use triergon_harness_runner::Operation;
use views_worker::{Result, number, view, words};

#[derive(Clone, Copy)]
enum BitStep {
    Read(u32),
    Peek(u32),
    Skip(u32),
    Rice(u32),
    Align,
    Position,
}

fn bit_step(line: &str) -> Result<BitStep> {
    let fields: Vec<_> = line.split_ascii_whitespace().collect();
    Ok(match fields.as_slice() {
        ["align"] => BitStep::Align,
        ["position"] => BitStep::Position,
        ["read", n] => BitStep::Read(number(n)?),
        ["peek", n] => BitStep::Peek(number(n)?),
        ["skip", n] => BitStep::Skip(number(n)?),
        ["rice", n] => BitStep::Rice(number(n)?),
        _ => return Err(format!("invalid bit step: {line}").into()),
    })
}

enum Bits<'a> {
    Direct(BitReader<'a>),
    Cached(CachedBitReader<'a>),
    Checked(BitCursor<'a>),
    Lsb(LsbReader<'a>),
    Rice(RiceReader<'a>, usize, &'a [u8]),
}

impl Bits<'_> {
    fn status(&self) -> (usize, bool) {
        match self {
            Self::Direct(reader) => (reader.position(), reader.overrun()),
            Self::Cached(reader) => (reader.position(), reader.overrun()),
            Self::Checked(reader) => (reader.position(), false),
            Self::Lsb(reader) => (reader.position(), reader.overrun()),
            Self::Rice(reader, end, _) => (reader.position(), reader.past_end(*end)),
        }
    }

    fn step(&mut self, step: BitStep) -> Option<u64> {
        if matches!(step, BitStep::Position) {
            return Some(self.status().0 as u64);
        }
        match self {
            Self::Direct(reader) => msb_step(reader, step),
            Self::Cached(reader) => msb_step(reader, step),
            Self::Checked(reader) => match step {
                BitStep::Read(n) if n <= 32 => reader.read(n).ok().map(u64::from),
                BitStep::Peek(n) if n <= 32 => {
                    let mut peek = *reader;
                    peek.read(n).ok().map(u64::from)
                }
                BitStep::Skip(n) => reader.skip(n as usize).ok().map(|()| 0),
                BitStep::Align => {
                    reader.align();
                    Some(0)
                }
                _ => None,
            },
            Self::Lsb(reader) => match step {
                BitStep::Read(n) if n <= 64 => Some(reader.read_u64(n)),
                BitStep::Peek(n) if n <= 32 => Some(u64::from(reader.peek(n))),
                BitStep::Skip(n) if n <= 32 => {
                    reader.skip(n);
                    Some(0)
                }
                BitStep::Align => {
                    reader.skip((reader.position().next_multiple_of(8) - reader.position()) as u32);
                    Some(0)
                }
                _ => None,
            },
            Self::Rice(reader, end, data) => match step {
                BitStep::Read(n) if n <= 32 => {
                    reader.refill();
                    Some(u64::from(reader.take(n)))
                }
                BitStep::Peek(n) if n <= 32 => {
                    let mut peek = *reader;
                    peek.refill();
                    Some(u64::from(peek.take(n)))
                }
                BitStep::Skip(n) if n <= 32769 => {
                    *reader = RiceReader::at(data, reader.position() + n as usize);
                    Some(0)
                }
                BitStep::Align => {
                    *reader = RiceReader::at(data, reader.position().next_multiple_of(8));
                    Some(0)
                }
                BitStep::Rice(k) => reader.rice(k, *end).map(u64::from),
                _ => None,
            },
        }
    }
}

fn msb_step<W: Window>(reader: &mut Reader<'_, W>, step: BitStep) -> Option<u64> {
    match step {
        BitStep::Read(n) if n <= 32 => Some(u64::from(reader.read(n))),
        BitStep::Peek(n) if (1..=32).contains(&n) => Some(u64::from(reader.peek(n))),
        BitStep::Skip(n) => {
            reader.skip(n as usize);
            Some(0)
        }
        BitStep::Align => {
            reader.align(8);
            Some(0)
        }
        _ => None,
    }
}

pub(crate) fn prepare<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let open: for<'d> fn(&'d [u8], &'d [u8]) -> Bits<'d> = match arguments {
        ["direct"] => |data, padded| Bits::Direct(BitReader::with_end(padded, data.len() * 8)),
        ["cached"] => |data, _| Bits::Cached(CachedBitReader::new(data)),
        ["checked"] => |data, _| Bits::Checked(BitCursor::new(data)),
        ["lsb"] => |data, _| Bits::Lsb(LsbReader::new(data)),
        ["rice"] => |data, _| Bits::Rice(RiceReader::at(data, 0), data.len() * 8, data),
        _ => return Err("unknown bit reader".into()),
    };
    let newline = input
        .iter()
        .position(|&byte| byte == b'\n')
        .ok_or("missing bit script header")?;
    let len: usize = number(str::from_utf8(&input[..newline])?)?;
    let (data, script) = input[newline + 1..]
        .split_at_checked(len)
        .ok_or("short bit buffer")?;
    let steps = str::from_utf8(script)?
        .lines()
        .map(bit_step)
        .collect::<Result<Vec<_>>>()?;
    let mut padded = data.to_vec();
    padded.extend([0; 8]);
    view("bits", move |rows| {
        let mut reader = open(data, &padded);
        for &step in &steps {
            let value = reader.step(step);
            let (position, overrun) = reader.status();
            let kind = if value.is_some() { 3 } else { 8 };
            rows.row(kind, &words![value.unwrap_or(0), position, overrun])?;
        }
        Ok(())
    })
}
