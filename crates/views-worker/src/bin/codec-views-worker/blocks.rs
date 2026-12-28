//! Views of the checksums and the time base conversions.

use triergon::{Error, Rounding, TimeBase};
use triergon_bitstream::crc::{Crc8, Crc16A52, Crc32Ieee, Crc32Mpeg};
use triergon_core::TickScale;
use triergon_harness_runner::Operation;
use views_worker::{Result, number, require, view, words};

/// A checksum of an input that arrives in two parts.
type Checksum = fn(&[u8], &[u8]) -> u64;

fn crc32_mpeg(mut crc: Crc32Mpeg, head: &[u8], tail: &[u8]) -> u64 {
    crc.update(head);
    if let Some((&first, rest)) = tail.split_first() {
        crc.update_byte(first);
        crc.update(rest);
    }
    crc.remainder().into()
}

fn crc16_a52(initial: u16, head: &[u8], tail: &[u8]) -> u64 {
    let mut crc = Crc16A52::from_register(initial);
    crc.update(head);
    crc.update(tail);
    crc.remainder().into()
}

pub(super) fn crc<'a>(data: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let [function, schedule] = arguments else {
        return Err("usage: crc FILE FUNCTION whole|SPLIT".into());
    };
    let whole = *schedule == "whole";
    let checksum: Checksum = match *function {
        "mpeg" if whole => |data, _| Crc32Mpeg::of(data).into(),
        "mpeg" => |head, tail| crc32_mpeg(Crc32Mpeg::default(), head, tail),
        "ogg" => |head, tail| crc32_mpeg(Crc32Mpeg::from_register(0), head, tail),
        "ieee" if whole => |data, _| Crc32Ieee::of(data).into(),
        "ieee" => |head, tail| {
            let mut crc = Crc32Ieee::default();
            crc.update(head);
            crc.update(tail);
            crc.finish().into()
        },
        "flac-header" => |head, tail| {
            let mut crc = Crc8::default();
            crc.update(head);
            crc.update(tail);
            crc.remainder().into()
        },
        "flac-ac3" => |head, tail| crc16_a52(0, head, tail),
        "mpeg-audio" => |head, tail| crc16_a52(u16::MAX, head, tail),
        _ => return Err("unknown CRC function".into()),
    };
    let split = if whole { data.len() } else { number(schedule)? };
    let (head, tail) = data.split_at_checked(split).ok_or("invalid CRC split")?;
    view("crc-values", move |rows| {
        rows.row(3, &words![data.len(), checksum(head, tail)])
    })
}

const ROUNDINGS: [Rounding; 5] = [
    Rounding::TowardZero,
    Rounding::AwayFromZero,
    Rounding::Floor,
    Rounding::Ceil,
    Rounding::NearestAway,
];

fn base(text: &str) -> Result<TimeBase> {
    let (num, den) = text
        .split_once('/')
        .ok_or("expected numerator/denominator")?;
    let component = |term: &str| {
        term.parse::<u64>()
            .ok()
            .filter(|value| (1..=i32::MAX as u64).contains(value))
            .ok_or("time base component outside the reference range")
    };
    Ok(TimeBase::new(component(num)?, component(den)?)?)
}

pub(super) fn rescale<'a>(data: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let [from, to, path @ ("direct" | "prepared")] = arguments else {
        return Err("usage: rescale FILE FROM TO direct|prepared".into());
    };
    let (from, to) = (base(from)?, base(to)?);
    let prepared = *path == "prepared";
    let (encoded, trailing) = data.as_chunks::<8>();
    require(trailing.is_empty(), "partial time value")?;
    view("time-rescale", move |rows| {
        let scale = prepared.then(|| TickScale::new(from, to));
        for tick in encoded.iter().copied().map(i64::from_le_bytes) {
            for (mode, rounding) in ROUNDINGS.into_iter().enumerate() {
                let result = if let Some(scale) = &scale {
                    scale.rescale(tick, rounding)
                } else {
                    from.rescale(tick, to, rounding)
                };
                match result {
                    Ok(value) => rows.row_as(3, &words![tick, mode, value], &[], || {
                        format!("3 {tick} {mode} {value}")
                    })?,
                    Err(Error::Overflow) => {
                        rows.row_as(8, &words![tick, mode], &[], || format!("8 {tick} {mode}"))?;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(())
    })
}
