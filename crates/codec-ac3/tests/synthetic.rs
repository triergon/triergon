//! Self-authored synthetic syncframes: framing, CRC policy, truncation/concealment and
//! typed errors. The frames are built bit by bit from the A/52:2018 syntax tables.

use triergon_bitstream::crc::Crc16A52;
use triergon_codec::{AudioDecoder, Budget, Concealment, Error};
use triergon_codec_ac3::compat::ffmpeg::Policy;
use triergon_codec_ac3::{
    AudioFrame, CrcPolicy, DecodeError, Decoder, DecoderOptions, Feature, Limits, NoiseMode,
    Speaker, StreamType, Syntax, access_unit_len, parse_header,
};
use triergon_harness_test_support::bits;

/// A syncframe's fields, zero-padded to the frame's length.
#[derive(Default)]
struct BitWriter(bits::BitWriter);

impl BitWriter {
    fn put(&mut self, v: u32, n: u32) {
        self.0.put(u64::from(v), n);
    }
    fn bytes(&self, len: usize) -> Vec<u8> {
        let mut out = self.0.bytes().to_vec();
        assert!(out.len() <= len, "fields longer than the frame");
        out.resize(len, 0);
        out
    }
}

/// crc1 that makes the CRC over frame[2..five8] zero (A/52 7.10.1), by GF(2) elimination.
fn solve_crc1(frame: &[u8], five8: usize) -> u16 {
    let n = five8 - 4;
    let mut msg = vec![0u8; 2 + n];
    msg[2..].copy_from_slice(&frame[4..five8]);
    let target = Crc16A52::of(&msg);
    let cols: Vec<u16> = (0..16)
        .map(|i| {
            let mut m = vec![0u8; 2 + n];
            m[0] = ((1u16 << i) >> 8) as u8;
            m[1] = (1u16 << i) as u8;
            Crc16A52::of(&m)
        })
        .collect();
    // Brute force is cheap enough for 16 unknowns via elimination on (lhs, rhs) rows.
    let mut rows: Vec<(u16, u16)> = (0..16)
        .map(|r| {
            (
                cols.iter()
                    .enumerate()
                    .fold(0, |a, (i, c)| a | (((c >> r) & 1) << i)),
                (target >> r) & 1,
            )
        })
        .collect();
    let mut pivots = Vec::new();
    let mut r = 0;
    for col in 0..16 {
        let Some(p) = (r..16).find(|&k| rows[k].0 >> col & 1 != 0) else {
            continue;
        };
        rows.swap(r, p);
        for k in 0..16 {
            if k != r && rows[k].0 >> col & 1 != 0 {
                rows[k].0 ^= rows[r].0;
                rows[k].1 ^= rows[r].1;
            }
        }
        pivots.push((col, r));
        r += 1;
    }
    pivots.iter().fold(
        0,
        |x, &(col, row)| if rows[row].1 != 0 { x | 1 << col } else { x },
    )
}

/// A silent 48 kHz mono AC-3 syncframe (frmsizecod 0 = 64 words) with valid CRCs.
/// `chbwcod` lets a test inject an invalid value (> 60).
fn mono_frame(chbwcod: u32) -> Vec<u8> {
    mono_frame_with_dither(chbwcod, false)
}

fn mono_frame_with_dither(chbwcod: u32, dither: bool) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.put(0x0b77, 16);
    w.put(0, 16); // crc1 placeholder
    w.put(0, 2); // fscod 48 kHz
    w.put(0, 6); // frmsizecod 0
    w.put(8, 5); // bsid
    w.put(0, 3); // bsmod
    w.put(1, 3); // acmod 1/0
    w.put(0, 1); // lfeon
    w.put(27, 5); // dialnorm
    w.put(0, 3); // compre, langcode, audprodie
    w.put(0, 2); // copyrightb, origbs
    w.put(0, 3); // timecod1e, timecod2e, addbsie
    for blk in 0..6 {
        w.put(0, 1); // blksw
        w.put(u32::from(dither), 1); // dithflag
        w.put(0, 1); // dynrnge
        if blk == 0 {
            w.put(1, 1); // cplstre
            w.put(0, 1); // cplinu
            w.put(3, 2); // chexpstr D45
            w.put(chbwcod, 6);
            w.put(10, 4); // absolute exponent
            for _ in 0..6 {
                w.put(62, 7); // three zero differentials
            }
            w.put(0, 2); // gainrng
            w.put(1, 1); // baie
            w.put(2, 2);
            w.put(1, 2);
            w.put(1, 2);
            w.put(2, 2);
            w.put(7, 3);
            w.put(1, 1); // snroffste
            w.put(0, 6); // csnroffst
            w.put(0, 4); // fsnroffst -> all-zero SNR offsets: no mantissas (7.2.2.1.1)
            w.put(4, 3); // fgaincod
        } else {
            w.put(0, 1); // cplstre
            w.put(0, 2); // chexpstr reuse
            w.put(0, 1); // baie
            w.put(0, 1); // snroffste
        }
        w.put(0, 1); // deltbaie
        w.put(0, 1); // skiple
    }
    let mut f = w.bytes(128);
    let five8 = ((64 >> 1) + (64 >> 3)) * 2;
    let c1 = solve_crc1(&f, five8);
    f[2..4].copy_from_slice(&c1.to_be_bytes());
    let c2 = Crc16A52::of(&f[2..126]);
    f[126..].copy_from_slice(&c2.to_be_bytes());
    f
}

#[test]
fn synthetic_frame_header_and_crc() {
    let f = mono_frame(0);
    let h = parse_header(&f).unwrap();
    assert_eq!(
        (
            h.syntax,
            h.bsid,
            h.frame_bytes,
            h.sample_rate,
            h.acmod,
            h.lfeon
        ),
        (Syntax::Ac3, 8, 128, 48000, 1, false)
    );
    assert_eq!(h.stream_type, StreamType::Independent);
    assert_eq!(Crc16A52::of(&f[2..80]), 0);
    assert_eq!(Crc16A52::of(&f[2..]), 0);
    let two: Vec<u8> = [f.clone(), f.clone()].concat();
    assert_eq!(access_unit_len(&two).unwrap(), 128);
}

#[test]
fn decodes_silent_mono_frame() {
    let mut dec = Decoder::new();
    let mut out = AudioFrame::default();
    let info = dec.decode(&mono_frame(0), &mut out).unwrap();
    assert_eq!(info.samples, 1536);
    assert!(info.crc_ok);
    assert!(info.concealed.is_none());
    assert_eq!(info.dialnorm, 27);
    assert_eq!(out.layout.speakers(), &[Speaker::FrontCenter]);
    assert_eq!(out.layout.name(), "mono");
    assert_eq!(out.samples_per_channel, 1536);
    assert!(out.planes[0].iter().all(|&v| v == 0.0));
    assert!(info.downmix.is_none());
    let decoded = AudioDecoder::decode(&mut dec, &mono_frame(0), &mut out).unwrap();
    assert!(decoded.concealment.is_clean());
    assert_eq!(out.samples_per_channel, 1536);
    assert_eq!(out.planes[0].len(), 1536);
}

#[test]
fn compatible_reset_replays_the_first_dithered_frame() {
    let frame = mono_frame_with_dither(0, true);
    let mut decoder = Decoder::new().with_policy(Policy::Reference);
    let mut output = AudioFrame::default();
    let info = decoder.decode(&frame, &mut output).unwrap();
    assert!(info.features.dither);
    assert!(info.concealed.is_none());
    let first = output.planes[0].clone();
    assert!(first.iter().any(|&sample| sample != 0.0));

    output.clear();
    decoder.decode(&frame, &mut output).unwrap();
    assert_ne!(output.planes[0], first);

    decoder.reset();
    output.clear();
    decoder.decode(&frame, &mut output).unwrap();
    assert_eq!(output.planes[0], first);
}

#[test]
fn noise_off_keeps_bap_zero_silent_with_either_compatibility_setting() {
    let frame = mono_frame_with_dither(0, true);
    for compat in [Policy::Specification, Policy::Reference] {
        let mut decoder = Decoder::new().with_options(DecoderOptions {
            compat,
            noise: NoiseMode::Off,
            ..Default::default()
        });
        let mut output = AudioFrame::default();
        let info = decoder.decode(&frame, &mut output).unwrap();
        assert!(info.features.dither);
        assert!(info.concealed.is_none());
        assert!(output.planes[0].iter().all(|&sample| sample == 0.0));
    }
}

#[test]
fn crc_mismatch_is_reported_or_rejected() {
    let mut f = mono_frame(0);
    f[127] ^= 0x01; // corrupt crc2
    let mut out = AudioFrame::default();
    let info = Decoder::new().decode(&f, &mut out).unwrap();
    assert!(
        !info.crc_ok,
        "default policy decodes and reports (FFmpeg-compatible)"
    );
    let decoded = AudioDecoder::decode(&mut Decoder::new(), &f, &mut out).unwrap();
    assert_eq!(decoded.concealment, Concealment::CHECKSUM_FAILED);
    let mut ignore = Decoder::new().with_options(DecoderOptions {
        crc: CrcPolicy::Ignore,
        ..Default::default()
    });
    let decoded = AudioDecoder::decode(&mut ignore, &f, &mut out).unwrap();
    assert_eq!(decoded.concealment, Concealment::CHECKSUM_UNVERIFIED);
    let mut strict = Decoder::new().with_options(DecoderOptions {
        crc: CrcPolicy::Reject,
        ..Default::default()
    });
    out.clear();
    assert_eq!(
        strict.decode(&f, &mut out).err(),
        Some(DecodeError::CrcMismatch {
            crc1_ok: true,
            crc2_ok: false
        })
    );
    let mut g = mono_frame(0);
    g[10] ^= 0x40; // inside the first 5/8: both CRCs fail
    assert_eq!(
        strict.decode(&g, &mut out).err(),
        Some(DecodeError::CrcMismatch {
            crc1_ok: false,
            crc2_ok: false
        })
    );
}

#[test]
fn truncated_ac3_frame_repeats_last_block() {
    let mut dec = Decoder::new();
    let mut out = AudioFrame::default();
    dec.decode(&mono_frame(0), &mut out).unwrap();
    out.clear();
    let f = mono_frame(0);
    let info = dec.decode(&f[..100], &mut out).unwrap();
    assert!(matches!(
        info.concealed,
        Some(DecodeError::Truncated {
            needed: 128,
            available: 100
        })
    ));
    assert_eq!(out.samples_per_channel, 1536);
    assert_eq!(info.dialnorm, 27);
    let decoded = AudioDecoder::decode(&mut dec, &f[..100], &mut out).unwrap();
    assert_eq!(decoded.concealment, info.concealment);
    for flag in [
        Concealment::FRAME_REPEATED,
        Concealment::INPUT_TRUNCATED,
        Concealment::CHECKSUM_UNVERIFIED,
    ] {
        assert!(decoded.concealment.contains(flag));
    }
    assert!(!decoded.concealment.contains(Concealment::CHECKSUM_FAILED));
}

#[test]
fn a_rejecting_decoder_refuses_a_truncated_frame_it_cannot_check() {
    let mut dec = Decoder::new().with_options(DecoderOptions {
        crc: CrcPolicy::Reject,
        ..Default::default()
    });
    let mut out = AudioFrame::default();
    dec.decode(&mono_frame(0), &mut out).unwrap();
    out.clear();
    assert_eq!(
        dec.decode(&mono_frame(0)[..100], &mut out).err(),
        Some(DecodeError::Truncated {
            needed: 128,
            available: 100
        })
    );
    assert_eq!(out.samples_per_channel, 0);
}

#[test]
fn invalid_block_data_is_concealed() {
    let mut out = AudioFrame::default();
    let info = Decoder::new().decode(&mono_frame(61), &mut out).unwrap();
    assert_eq!(info.concealed, Some(DecodeError::Invalid("chbwcod > 60")));
    assert_eq!(out.samples_per_channel, 1536);
}

#[test]
fn typed_header_errors() {
    let mut dec = Decoder::new();
    let mut out = AudioFrame::default();
    assert_eq!(dec.decode(&[], &mut out).err(), Some(DecodeError::Empty));
    assert_eq!(
        dec.decode(&[0; 16], &mut out).err(),
        Some(DecodeError::NoSync)
    );
    let mut f = mono_frame(0);
    f[4] = 38; // frmsizecod 38 does not exist
    assert!(matches!(
        dec.decode(&f, &mut out).err(),
        Some(DecodeError::Invalid(_))
    ));
    // A/52 Annex E 2.3.1.6 does not permit decoding bsid 9.
    let mut f = mono_frame(0);
    f[5] = (9 << 3) | (f[5] & 7);
    assert_eq!(
        dec.decode(&f, &mut out).err(),
        Some(DecodeError::Unsupported(Feature::BitstreamId(9)))
    );
    out.clear();
    let mut f = mono_frame(0);
    f[5] = (20 << 3) | (f[5] & 7);
    assert_eq!(
        dec.decode(&f, &mut out).err(),
        Some(DecodeError::Unsupported(Feature::BitstreamId(20)))
    );
}

/// E-AC-3 header: strmtyp, substreamid, frmsiz (words-1), fscod, numblkscod, acmod, lfeon, bsid 16.
fn eac3_header(strmtyp: u32, sid: u32, frmsiz: u32) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.put(0x0b77, 16);
    w.put(strmtyp, 2);
    w.put(sid, 3);
    w.put(frmsiz, 11);
    w.put(0, 2);
    w.put(3, 2);
    w.put(2, 3);
    w.put(0, 1);
    w.put(16, 5);
    w.bytes(16)
}

#[test]
fn unsupported_enhanced_coupling_is_reported_when_audio_is_repeated() {
    let mut w = BitWriter::default();
    w.put(0x0b77, 16);
    w.put(0, 2 + 3); // independent substream 0
    w.put(31, 11); // 64-byte syncframe
    w.put(0, 2); // 48 kHz
    w.put(0, 2); // one block
    w.put(2, 3); // stereo
    w.put(0, 1); // no LFE
    w.put(16, 5); // E-AC-3
    w.put(27, 5); // dialnorm
    w.put(0, 5); // no compression, mix metadata, info metadata, convsync or additional BSI
    w.put(0, 2 + 8); // frame SNR strategy and optional fields disabled
    w.put(1, 1); // coupling in the first block
    w.put(0, 2 * 3); // exponent strategies
    w.put(0, 1); // no converter exponent strategy
    w.put(0, 10); // frame SNR
    w.put(0, 2); // no dynamic range or spectral extension
    w.put(1, 1); // enhanced coupling
    let mut unit = w.bytes(64);
    let crc = Crc16A52::of(&unit[2..62]);
    unit[62..].copy_from_slice(&crc.to_be_bytes());

    let mut frame = AudioFrame::default();
    let mut decoder = Decoder::new().with_options(DecoderOptions {
        compat: Policy::Reference,
        ..Default::default()
    });
    let mut expected = Concealment::FRAME_REPEATED;
    expected.insert(Concealment::UNSUPPORTED_TOOL);
    let decoded = AudioDecoder::decode(&mut decoder, &unit, &mut frame).unwrap();
    assert_eq!(decoded.concealment, expected);
    assert_eq!(frame.samples_per_channel, 256);
    assert!(AudioDecoder::decode(&mut Decoder::new(), &unit, &mut frame).is_err());
}

fn eac3_silence(coupled_stereo: bool) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.put(0x0b77, 16);
    w.put(0, 5); // independent substream 0
    w.put(63, 11); // 128 bytes
    w.put(0, 4); // 48 kHz, one block
    w.put(if coupled_stereo { 2 } else { 1 }, 3);
    w.put(0, 1); // no LFE
    w.put(16, 5); // E-AC-3
    w.put(27, 5); // dialnorm
    w.put(0, 5); // no optional BSI
    w.put(0, 10); // frame SNR and no optional audio-frame fields
    if coupled_stereo {
        w.put(1, 1); // coupling in use
        for _ in 0..3 {
            w.put(1, 2); // D15, coupling and both channels
        }
    } else {
        w.put(1, 2); // D15, mono
    }
    w.put(0, 1 + 10 + 2); // no converter exponents, SNR offset 0, dynrng and SPX off
    if coupled_stereo {
        w.put(0, 10); // standard coupling, no phase flags, subbands 0 through 2
        w.put(1, 1); // explicit coupling band structure
        w.put(0, 2); // three separate bands
        for _ in 0..2 {
            w.put(0, 2 + 3 * 8); // coordinates of the three bands
        }
        w.put(0, 2); // rematrixing bands
        w.put(8, 4); // absolute coupling exponent
        for _ in 0..12 {
            w.put(62, 7); // three zero exponent deltas
        }
    } else {
        w.put(0, 6); // channel bandwidth, 73 bins
    }
    for _ in 0..if coupled_stereo { 2 } else { 1 } {
        w.put(8, 4); // absolute channel exponent
        for _ in 0..if coupled_stereo { 12 } else { 24 } {
            w.put(62, 7);
        }
        w.put(0, 2); // gain range
    }
    if coupled_stereo {
        w.put(0, 6); // coupling leak parameters
    }
    let mut frame = w.bytes(128);
    let crc = Crc16A52::of(&frame[2..126]);
    frame[126..].copy_from_slice(&crc.to_be_bytes());
    frame
}

#[test]
fn mono_eac3_clears_the_previous_coupling_strategy() {
    let stereo = eac3_silence(true);
    let mono = eac3_silence(false);
    for compat in [Policy::Specification, Policy::Reference] {
        let opts = DecoderOptions {
            compat,
            noise: NoiseMode::Off,
            ..Default::default()
        };
        let mut decoder = Decoder::new().with_options(opts);
        let mut out = AudioFrame::default();
        let first = decoder.decode(&stereo, &mut out).unwrap();
        assert!(first.features.coupling);
        assert!(first.concealment.is_clean(), "{first:?}");
        let second = decoder.decode(&mono, &mut out).unwrap();
        let mut fresh = AudioFrame::default();
        let expected = Decoder::new()
            .with_options(opts)
            .decode(&mono, &mut fresh)
            .unwrap();
        assert!(expected.concealment.is_clean(), "{expected:?}");
        assert_eq!(second, expected);
        assert_eq!(out.planes, fresh.planes);
    }
}

#[test]
fn eac3_truncation_and_substream_errors() {
    let mut dec = Decoder::new();
    let mut out = AudioFrame::default();
    let h = eac3_header(0, 0, 255);
    let ph = parse_header(&h).unwrap();
    assert_eq!(
        (ph.syntax, ph.frame_bytes, ph.num_blocks, ph.acmod),
        (Syntax::Eac3, 512, 6, 2)
    );
    // A truncated E-AC-3 frame yields no output (FFmpeg 9.0.2 behaviour).
    assert_eq!(
        dec.decode(&h, &mut out).err(),
        Some(DecodeError::Truncated {
            needed: 512,
            available: 16
        })
    );
    assert_eq!(out.samples_per_channel, 0);
    assert_eq!(
        dec.decode(&eac3_header(1, 0, 255), &mut out).err(),
        Some(DecodeError::MissingIndependentSubstream)
    );
    assert_eq!(
        dec.decode(&eac3_header(0, 2, 255), &mut out).err(),
        Some(DecodeError::MissingIndependentSubstream)
    );
    assert_eq!(
        dec.decode(&eac3_header(3, 0, 255), &mut out).err(),
        Some(DecodeError::Unsupported(Feature::ReservedStreamType))
    );
}

#[test]
fn decoding_replaces_output_and_a_refusal_empties_it() {
    let mut dec = Decoder::new();
    let mut out = AudioFrame::default();
    let frame = mono_frame(0);
    let mono = dec.decode(&frame, &mut out).unwrap();
    out.layout =
        triergon_codec_ac3::ChannelLayout::new([Speaker::FrontLeft, Speaker::FrontRight]).unwrap();
    out.sample_format = triergon_codec::SampleFormat::S32;
    let again = dec.decode(&frame, &mut out).unwrap();
    assert_eq!(out.sample_format, triergon_codec::SampleFormat::Float);
    assert_eq!(
        (out.layout, out.samples_per_channel),
        (mono.layout, again.samples)
    );
    assert_eq!(out.planes[0].len(), mono.samples);
    assert_eq!(dec.decode(&[], &mut out).err(), Some(DecodeError::Empty));
    assert_eq!(out.samples_per_channel, 0);
    assert!(out.planes.iter().all(Vec::is_empty));
}

#[test]
fn a_refused_output_charge_is_a_typed_error_and_decoding_resumes() {
    let budget = Budget::new(1 << 20).unwrap();
    let mut decoder = Decoder::new_in(&budget);
    let mut out = AudioFrame::default();
    let held = budget.reserve(budget.available() - 1024).unwrap();
    assert!(matches!(
        decoder.decode(&mono_frame(0), &mut out),
        Err(DecodeError::Budget(Error::Backpressure { .. }))
    ));
    drop(held);
    out.clear();
    let info = decoder.decode(&mono_frame(0), &mut out).unwrap();
    assert_eq!(info.samples, 1536);
}

#[test]
fn a_limit_below_the_frame_refuses_and_a_shared_pool_returns_to_idle() {
    let mut out = AudioFrame::default();
    let error = Decoder::with_limits(Limits {
        live_storage_bytes: 4096,
    })
    .unwrap()
    .decode(&mono_frame(0), &mut out)
    .unwrap_err();
    assert!(matches!(error, DecodeError::Budget(Error::Limit { .. })));
    let budget = Budget::new(1 << 20).unwrap();
    let idle = budget.used();
    let mut decoder = Decoder::new_in(&budget);
    out.clear();
    decoder.decode(&mono_frame(0), &mut out).unwrap();
    assert!(budget.used() >= idle + 1536 * size_of::<f32>());
    drop(decoder);
    assert_eq!(budget.used(), idle);
}
