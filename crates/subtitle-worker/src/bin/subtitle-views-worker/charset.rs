use std::ffi::OsString;
use std::sync::atomic::AtomicBool;

use triergon_core::{Budget, Bytes, WorkBudget};
use triergon_subtitles::compat::charset::{AssPacketJob, PacketStatus, Profile};
use triergon_subtitles::text::charset::multibyte::{
    DecodeStep, MultibyteCharset, MultibyteDecoder,
};
use triergon_subtitles::text::charset::{Charset, CharsetJob, CharsetStatus};
use triergon_subtitles::text::{Format, Limits};

use super::text::{Records, packet_input};
use triergon_harness_runner::Operation;

pub(super) fn operation<'a>(
    prefix: &str,
    input: &'a [u8],
    arguments: &[OsString],
) -> Result<Operation<'a>, String> {
    let [profile, label, mode] = arguments else {
        return Err(format!("usage: {prefix} PROFILE ICONV_LABEL MODE"));
    };
    let label = label
        .to_str()
        .ok_or("charset label is not UTF-8")?
        .as_bytes()
        .to_vec();
    let cancel = AtomicBool::new(false);
    let pool = Budget::new(32 * 1024 * 1024).map_err(|error| error.to_string())?;
    if prefix == "charset-packets-" {
        if mode != "packet" {
            return Err("charset-packets expects packet mode".into());
        }
        return Ok(Operation {
            name: "charset-packets",
            run: Box::new(move |work, trace| {
                let mut records = Records { work, trace };
                match packet_conversion(input, &label, &pool, &cancel) {
                    Ok(Some(text)) if input.is_empty() && text.is_empty() => {
                        records.row(9, &[], &[])
                    }
                    Ok(Some(text)) => records.row(3, &[text.len() as u64], &text),
                    Ok(None) | Err(_) => records.refused(),
                }
            }),
        });
    }
    let profile = match profile.to_str() {
        Some("big5-receiver" | "cp950-receiver") => Charset::Multibyte(Profile::Big5.multibyte()),
        Some("kr-c1" | "kr-receiver") => Charset::Multibyte(Profile::EucKr.multibyte()),
        Some("cp932-receiver") => Charset::Multibyte(MultibyteCharset::WINDOWS_932),
        Some("gbk-receiver") => Charset::Multibyte(Profile::Gbk.multibyte()),
        Some("shift_jis-receiver") => Charset::Multibyte(Profile::ShiftJis.multibyte()),
        Some(profile) => Charset::from_label(profile.as_bytes())
            .or_else(|_| MultibyteCharset::from_label(profile.as_bytes()).map(Charset::Multibyte))
            .map_err(|error| error.to_string())?,
        None => return Err("invalid charset profile name".into()),
    };
    let mode = match mode.to_str().ok_or("invalid charset mode")? {
        "bytes" => Mode::Bytes,
        "pairs" => Mode::Pairs,
        "stream" => Mode::Stream,
        _ => return Err("expected bytes, pairs or stream mode".into()),
    };
    Ok(Operation {
        name: "charset-streams",
        run: Box::new(move |work, trace| {
            let mut records = Records { work, trace };
            match mode {
                Mode::Stream => stream_conversion(&mut records, input, 0, profile, &pool, &cancel)?,
                Mode::Bytes => {
                    for byte in 0..=u8::MAX {
                        stream_conversion(
                            &mut records,
                            &[byte],
                            byte.into(),
                            profile,
                            &pool,
                            &cancel,
                        )?;
                    }
                }
                Mode::Pairs => {
                    for index in 0..=u16::MAX {
                        stream_conversion(
                            &mut records,
                            &index.to_be_bytes(),
                            index.into(),
                            profile,
                            &pool,
                            &cancel,
                        )?;
                    }
                }
            }
            Ok(())
        }),
    })
}

enum Mode {
    Bytes,
    Pairs,
    Stream,
}

fn packet_conversion(
    input: &[u8],
    label: &[u8],
    pool: &Budget,
    cancel: &AtomicBool,
) -> triergon_core::Result<Option<Vec<u8>>> {
    let mut input = packet_input(Bytes::copy_from_slice(pool, input)?, Format::OpaqueAss);
    input.charset_label = Some(Bytes::copy_from_slice(pool, label)?);
    let mut job = AssPacketJob::new(pool, input, Limits::default(), 0)?;
    loop {
        match job.poll(&mut WorkBudget::new(1024), cancel)? {
            PacketStatus::Yield => {}
            PacketStatus::Ready => break,
            PacketStatus::Backpressure(pressure) => return Err(pressure.into()),
        }
    }
    Ok(job.take_output(cancel)?.visible().map(<[u8]>::to_vec))
}

fn stream_conversion(
    records: &mut Records<'_, '_>,
    input: &[u8],
    index: u64,
    charset: Charset,
    pool: &Budget,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let convert = || -> triergon_core::Result<Bytes> {
        let source = Bytes::copy_from_slice(pool, input)?;
        let mut job = CharsetJob::new(pool, &source, None, charset, Limits::default())?;
        while job.poll(&mut WorkBudget::new(1024), cancel)? == CharsetStatus::Yield {}
        Ok(job.take_output(cancel)?.utf8)
    };
    match convert() {
        Ok(bytes) => records.row(3, &[index, bytes.len() as u64], &bytes),
        Err(_) => records.row(
            8,
            &[index, refused_offset(input, charset, pool, cancel)? as u64],
            &[],
        ),
    }
}

fn refused_offset(
    input: &[u8],
    charset: Charset,
    pool: &Budget,
    cancel: &AtomicBool,
) -> Result<usize, String> {
    if let Charset::Multibyte(profile) = charset {
        let mut decoder = MultibyteDecoder::new(profile);
        let mut start = 0;
        for &byte in input {
            match decoder.push(byte, &mut WorkBudget::new(1), cancel) {
                Ok(DecodeStep::Scalar(scalar)) => start = scalar.range.end,
                Ok(_) => {}
                Err(_) => return Ok(start),
            }
        }
        decoder.finish(cancel).map_or(Ok(start), |()| {
            Err("multibyte job and decoder disagree".into())
        })
    } else if charset == Charset::Utf8 {
        std::str::from_utf8(input).map_or_else(
            |error| Ok(error.valid_up_to()),
            |_| Err("UTF-8 validation disagrees with the charset job".into()),
        )
    } else if matches!(
        charset,
        Charset::Utf16Bom | Charset::Utf16Be | Charset::Utf16Le
    ) {
        Ok(utf16_offset(input, charset))
    } else {
        for (offset, &byte) in input.iter().enumerate() {
            let one = Bytes::copy_from_slice(pool, &[byte]).map_err(|error| error.to_string())?;
            let mut job = CharsetJob::new(pool, &one, None, charset, Limits::default())
                .map_err(|error| error.to_string())?;
            if job.poll(&mut WorkBudget::new(16), cancel).is_err() {
                return Ok(offset);
            }
        }
        Err("single-byte charset refused without a bad byte".into())
    }
}

fn utf16_offset(input: &[u8], charset: Charset) -> usize {
    let (mut at, little) = match charset {
        Charset::Utf16Bom => match input {
            [0xff, 0xfe, ..] => (2, true),
            [0xfe, 0xff, ..] => (2, false),
            _ => return 0,
        },
        _ => (0, charset == Charset::Utf16Le),
    };
    let units = input[at..].chunks_exact(2).map(|bytes| {
        if little {
            u16::from_le_bytes([bytes[0], bytes[1]])
        } else {
            u16::from_be_bytes([bytes[0], bytes[1]])
        }
    });
    for decoded in char::decode_utf16(units) {
        match decoded {
            Ok(value) => at += 2 * value.len_utf16(),
            Err(_) => return at,
        }
    }
    at
}
