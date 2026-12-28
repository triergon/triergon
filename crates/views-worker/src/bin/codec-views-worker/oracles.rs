//! Views of the arithmetic, bit-level and transform building blocks.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::str;

use triergon::Budget;
use triergon_bitstream::{BitError, BitSource, Rbsp, runs};
use triergon_codec::mdct::Imdct;
use triergon_codec::{AudioFrame, Divisor, divide, divide_u32};
use triergon_harness_runner::{Operation, read_input};
use views_worker::{Result, no_arguments, number, require, view, words};

pub(super) mod bits;
pub(super) mod cabac;
pub(super) mod palette;
pub(super) mod rotations;
pub(super) mod storage;

fn sized_packets(mut data: &[u8], header_bytes: usize) -> Result<Vec<&[u8]>> {
    let mut packets = Vec::new();
    while !data.is_empty() {
        let (header, rest) = data
            .split_at_checked(header_bytes)
            .ok_or("short packet header")?;
        let length = u32::from_be_bytes(header[..4].try_into().map_err(|_| "short packet length")?);
        let (packet, suffix) = rest
            .split_at_checked(length as usize)
            .ok_or("short packet")?;
        packets.push(packet);
        data = suffix;
    }
    Ok(packets)
}

fn read_rbsp(mut reader: Rbsp<'_>) -> (Vec<u8>, u64) {
    let mut bytes = Vec::new();
    let terminal = loop {
        match reader.read(8) {
            Ok(value) => bytes.push(value as u8),
            Err(BitError::End) => break 0,
            Err(BitError::MissingPrevention) => break 1,
            Err(BitError::InvalidPrevention) => break 2,
            Err(BitError::LongPrefix) => break 3,
        }
    };
    (bytes, terminal)
}

pub(super) fn rbsp<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    no_arguments(arguments)?;
    let units = sized_packets(input, 4)?;
    view("rbsp", move |rows| {
        for (i, payload) in units.iter().enumerate() {
            let readers = [Rbsp::new(payload), Rbsp::lenient(payload)];
            for (mode, reader) in readers.into_iter().enumerate() {
                let (bytes, terminal) = read_rbsp(reader);
                let kind = if terminal == 0 { 3 } else { 8 };
                rows.row_with(kind, &words![i, mode, terminal, bytes.len()], &bytes)?;
            }
            for (part, bytes) in runs(payload).enumerate() {
                rows.row_with(3, &words![i, 2, part, bytes.len()], bytes)?;
            }
        }
        Ok(())
    })
}

pub(super) fn opus<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    no_arguments(arguments)?;
    let packets = sized_packets(input, 8)?;
    view("opus-range", move |rows| {
        let head = b"OpusHead\x01\x02\0\0\x80\xbb\0\0\0\0\0";
        let mut decoder = triergon_codec_opus::Decoder::new(head)?;
        let mut frame = AudioFrame::default();
        for (i, packet) in packets.iter().enumerate() {
            match decoder.decode(packet, &mut frame) {
                Ok(()) => rows.row(3, &words![i, decoder.final_range()])?,
                Err(error) => rows.refusal(&words![i], error)?,
            }
        }
        Ok(())
    })
}

/// The dividends and divisor of a signed and an unsigned division.
type Division = (i32, u32, u32);

fn divisions(line: &str) -> Result<Vec<Division>> {
    let fields: Vec<_> = line.split_ascii_whitespace().collect();
    match fields.as_slice() {
        ["range", start, end] => {
            let (start, end): (u32, u32) = (number(start)?, number(end)?);
            if start == 0 || start > end || end > 65535 {
                return Err(format!("invalid divisor range: {line}").into());
            }
            Ok((start..=end).flat_map(boundary_divisions).collect())
        }
        [a, n, d] => {
            let d = number(d)?;
            if d == 0 || d > i32::MAX as u32 {
                return Err(format!("invalid divisor: {line}").into());
            }
            Ok(vec![(number(a)?, number(n)?, d)])
        }
        _ => Err(format!("invalid division: {line}").into()),
    }
}

fn boundary_divisions(d: u32) -> [Division; 7] {
    let max = i32::MAX as u32 / d;
    [
        (i32::MIN, 0, d),
        (1 - d as i32, d - 1, d),
        (-(d as i32), d, d),
        (d as i32, d + 1, d),
        (i32::MAX, max - 1, d),
        (i32::MIN + 1, max, d),
        (i32::MAX, u32::MAX, d),
    ]
}

pub(super) fn division<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    no_arguments(arguments)?;
    let mut pairs = Vec::new();
    for line in str::from_utf8(input)?.lines() {
        pairs.extend(divisions(line)?);
    }
    view("divide", move |rows| {
        for &(a, n, d) in &pairs {
            let divisor = Divisor::new(d);
            let signed = divide(a, d as i32) as u32;
            let unsigned = divide_u32(n, d);
            if u64::from(n) * u64::from(d) < 1 << 31 {
                let (q, r) = divisor.div_rem(n);
                rows.row(3, &words![signed, unsigned, divisor.get(), q, r])?;
            } else {
                rows.row(3, &words![signed, unsigned])?;
            }
        }
        Ok(())
    })
}

pub(super) fn windows<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    no_arguments(arguments)?;
    let mut specs = Vec::<(usize, u8)>::new();
    for line in str::from_utf8(input)?.lines() {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        let spec = match fields.as_slice() {
            [n, alpha] => (number(n)?, number(alpha)?),
            _ => return Err(format!("invalid window: {line}").into()),
        };
        require(
            (1..=4096).contains(&spec.0) && spec.1 <= 20,
            "window out of range",
        )?;
        specs.push(spec);
    }
    view("windows", move |rows| {
        for &(n, alpha) in &specs {
            let mut window = vec![0.0; n];
            if alpha == 0 {
                triergon_codec::vorbis_window(&mut window);
            } else {
                triergon_codec::kbd_window(f64::from(alpha) * 0.5, &mut window);
            }
            let bits: Vec<_> = window
                .into_iter()
                .flat_map(|value| value.to_bits().to_be_bytes())
                .collect();
            rows.row_with(3, &words![n, alpha], &bits)?;
        }
        Ok(())
    })
}

/// `dsp-raw SPEC OUT`: the samples of the inverse MDCT and the DCT-IV of a case, which
/// holds a length, a scale and the coefficients.
pub(super) fn dsp(command: &str, arguments: &[&str]) -> Result {
    let [spec, out] = arguments else {
        return Err(format!("usage: {command} SPEC OUT").into());
    };
    let spec = read_input(OsStr::new(spec))?;
    let (n, rest) = spec.split_first_chunk().ok_or("short DSP case header")?;
    let (scale, data) = rest.split_first_chunk().ok_or("short DSP case header")?;
    let (n, scale) = (u32::from_le_bytes(*n) as usize, f64::from_le_bytes(*scale));
    require(
        (4..=8192).contains(&n) && Imdct::supports(n) && data.len() == n * 2 && scale.is_finite(),
        "invalid DSP case",
    )?;
    let (coefficients, _) = data.as_chunks::<4>();
    let x: Vec<_> = coefficients
        .iter()
        .copied()
        .map(f32::from_le_bytes)
        .collect();
    let budget = Budget::new(1 << 24)?;
    let mut transform = Imdct::new(n, scale, &budget)?;
    let mut y = vec![0.0; n];
    let mut w = vec![0.0; n / 2];
    transform.imdct(&x, &mut y);
    transform.dct4(&x, &mut w);
    let mut file = BufWriter::new(File::create(out)?);
    for value in y.into_iter().chain(w) {
        file.write_all(&value.to_le_bytes())?;
    }
    Ok(file.flush()?)
}
