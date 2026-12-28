//! Graded caller-owned MPEG-1 encoder pool and retry behaviour.

use std::str;

use triergon::{Budget, Error};
use triergon_codec_mpeg1::{EncodeError, Encoder, EncoderConfig, FrameRate, Limits};
use triergon_harness_runner::Operation;
use triergon_pixel::{CodedPicture, MacroblockGeometry};
use views_worker::{Result, Rows, no_arguments, number, require, view, words};

pub(super) fn prepare<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    no_arguments(arguments)?;
    let dimensions: Vec<_> = str::from_utf8(input)?.split_whitespace().collect();
    let [width, height] = dimensions.as_slice() else {
        return Err("expected only the coded width and height".into());
    };
    let cfg = EncoderConfig {
        frame_rate: FrameRate::Fps30,
        geometry: MacroblockGeometry::new(number(width)?, number(height)?)?,
        bit_rate: 240_000,
        max_rate: 320_001,
        vbv_bits: 32_001,
        gop: 2,
    };
    view("mpeg1-encoder-budget", move |rows| run(cfg, rows))
}

fn run(cfg: EncoderConfig, rows: &mut Rows<'_>) -> Result {
    let is_limit = |encoder: std::result::Result<Encoder, EncodeError>| {
        matches!(encoder, Err(EncodeError::Budget(Error::Limit { .. })))
    };
    let tight = Budget::new(1024)?;
    let idle = tight.used();
    let limits = Limits {
        live_storage_bytes: 1024,
    };
    require(
        is_limit(Encoder::new_in(cfg, &tight))
            && tight.used() == idle
            && is_limit(Encoder::with_limits(cfg, limits)),
        "insufficient constructor storage changed the error or leaked",
    )?;
    rows.row(1, &[])?;

    let pool = Budget::new(1 << 20)?;
    let idle = pool.used();
    let mut encoder = Encoder::new_in(cfg, &pool)?;
    let mut ordinary = Encoder::new(cfg)?;
    let mut input = CodedPicture::new(cfg.geometry);
    input.pad_edges();
    let mut output = vec![0xa5, 0x5a];
    let mut expected = Vec::new();
    let held = pool.reserve(pool.available())?;
    require(
        matches!(
            encoder.encode(&input, &mut output),
            Err(EncodeError::Budget(Error::Backpressure(_)))
        ) && output == [0xa5, 0x5a]
            && encoder.config() == &cfg,
        "failed encode changed the output or configuration",
    )?;
    drop(held);
    rows.row(2, &[])?;

    for index in 0..3 {
        let picture = encoder.encode(&input, &mut output)?;
        let original = ordinary.encode(&input, &mut expected)?;
        require(
            picture == original
                && output == expected
                && picture.index == index
                && picture.bits == output.len() * 8
                && picture.key == (index != 1),
            "retry changed the picture bytes, index or GOP",
        )?;
        if picture.key {
            sequence(cfg, &output)?;
        }
        rows.row(3, &words![index, picture.key])?;
    }
    drop(encoder);
    require(
        pool.used() == idle,
        "encoder ownership leaked caller storage",
    )?;
    let (width, height) = (cfg.geometry.width(), cfg.geometry.height());
    let (rate, vbv) = (cfg.max_rate.div_ceil(400), cfg.vbv_bits.div_ceil(16_384));
    rows.row(4, &words![width, height, rate, vbv])
}

fn sequence(cfg: EncoderConfig, bytes: &[u8]) -> Result {
    let header = bytes
        .strip_prefix(&[0, 0, 1, 0xb3])
        .and_then(<[u8]>::first_chunk::<8>)
        .ok_or("key picture has no sequence header")?;
    let word = u64::from_be_bytes(*header);
    require(
        word >> 52 == cfg.geometry.width() as u64
            && (word >> 40) & 0xfff == cfg.geometry.height() as u64
            && (word >> 32) & 255 == 0x15
            && (word >> 14) & 0x3ffff == u64::from(cfg.max_rate.div_ceil(400))
            && (word >> 13) & 1 == 1
            && (word >> 3) & 0x3ff == u64::from(cfg.vbv_bits.div_ceil(16_384)),
        "sequence header differs from the coded geometry, rate or VBV settings",
    )?;
    Ok(())
}
