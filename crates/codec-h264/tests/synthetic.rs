//! Malformed parameter sets and slice headers return errors in every build, including
//! the debug builds that check arithmetic.

use triergon_codec_h264::{DecodeError, Decoder};

#[test]
fn a_refused_nal_leaves_the_rest_of_the_buffer_unread() {
    let mut data = vec![0, 0, 1, 0x62, 0x80]; // data partition A
    data.extend_from_slice(include_bytes!(
        "../../playback/tests/fixtures/raw-video/avc-80x48.h264"
    ));
    let mut decoder = Decoder::new();
    assert_eq!(
        decoder.send_nals(&data, None),
        Err(DecodeError::Unsupported(
            "data partitioning (Extended profile)"
        ))
    );
    decoder.flush();
    assert!(decoder.receive().is_none());
}

fn noise(mut seed: u64) -> impl FnMut() -> u64 {
    move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    }
}

fn feed(nals: &[&[u8]]) {
    let mut decoder = Decoder::new();
    for nal in nals {
        let _ = decoder.send_nal(nal, None);
        while decoder.receive().is_some() {}
    }
    decoder.flush();
    while decoder.receive().is_some() {}
}

#[test]
fn a_truncated_sps_is_not_a_panic() {
    feed(&[&[0x67, 66, 0, 30, 0xf8]]);
}

/// Baseline profile, one macroblock, poc type 2; then a PPS.
const SPS: [u8; 6] = [0x67, 66, 0, 30, 0xda, 0x79];
const PPS: [u8; 4] = [0x68, 0xce, 0x38, 0x80];

#[test]
fn frame_number_width_must_fit_before_adding_the_syntax_offset() {
    // A baseline SPS with log2_max_frame_num_minus4 outside its 0..=12 range.
    let sps = [
        0x67, 0x42, 0x00, 0x1e, 0x80, 0x00, 0x00, 0x03, 0x00, 0xff, 0xff, 0xff, 0xff, 0x69, 0xe4,
    ];
    assert_eq!(
        Decoder::new().send_nal(&sps, None),
        Err(DecodeError::Invalid("log2_max_frame_num_minus4"))
    );
}

#[test]
fn cropping_offsets_must_leave_samples_inside_the_frame() {
    let mut decoder = Decoder::new();
    // One 4:2:0 macroblock with left/right offsets of 7/0, 7/1, and 2^31/0.
    assert!(
        decoder
            .send_nal(&[0x67, 0x42, 0, 0x1e, 0xda, 0x7c, 0x47, 0x40], None)
            .is_ok()
    );
    for nal in [
        &[0x67, 0x42, 0, 0x1e, 0xda, 0x7c, 0x42, 0xd0][..],
        &[
            0x67, 0x42, 0, 0x1e, 0xda, 0x7c, 0, 0, 3, 0, 4, 0, 0, 3, 0, 0x0f, 0x40,
        ],
    ] {
        assert_eq!(
            decoder.send_nal(nal, None),
            Err(DecodeError::Invalid("frame cropping offsets"))
        );
    }
}

#[test]
fn a_four_four_four_slice_is_refused_before_its_entropy_decoder_starts() {
    // High 4:4:4 profile, chroma_format_idc 3, 8-bit, one macroblock; a CABAC PPS; then
    // an I slice. The CABAC tables hold only the contexts below 4:4:4's.
    let mut decoder = Decoder::new();
    assert!(
        decoder
            .send_nal(&[0x67, 244, 0, 30, 0x91, 0x96, 0x9e, 0x40], None)
            .is_ok()
    );
    assert!(decoder.send_nal(&[0x68, 0xee, 0x38, 0x80], None).is_ok());
    assert_eq!(
        decoder.send_nal(&[0x65, 0x88, 0xc0, 0x80, 0x80], None),
        Err(DecodeError::Unsupported("chroma format 4:2:2 / 4:4:4"))
    );
}

#[test]
fn the_parameter_sets_of_these_tests_are_valid() {
    let mut decoder = Decoder::new();
    assert!(decoder.send_nal(&SPS, None).is_ok());
    assert!(decoder.send_nal(&PPS, None).is_ok());
}

#[test]
fn zero_bits_past_a_short_header_read_as_long_codes() {
    for header in [0x67u8, 0x68, 0x65, 0x41] {
        for length in 1..48 {
            let mut nal = vec![0; length];
            nal[0] = header;
            feed(&[&SPS, &PPS, &nal]);
        }
    }
}

#[test]
fn random_headers_after_valid_parameter_sets() {
    let mut random = noise(0x9e37_79b9_7f4a_7c15);
    for round in 0..40_000 {
        let header = [0x67u8, 0x68, 0x65, 0x41][round % 4];
        let length = 2 + (random() % 40) as usize;
        let mut nal = vec![header];
        if header == 0x67 {
            // A high profile reaches the chroma, depth and scaling list fields.
            nal.extend([[66, 100, 244, 122][(round / 4) % 4], 0, 30]);
        }
        // Long runs of zeros reach the widest Exp-Golomb codes.
        let zeros = random().is_multiple_of(4);
        nal.extend((1..length).map(|_| {
            let byte = random() as u8;
            if zeros && byte < 200 { 0 } else { byte }
        }));
        feed(&[&SPS, &PPS, &nal]);
    }
}

/// Baseline, one macroblock, 16-bit frame numbers with gaps allowed, one reference frame.
const GAP_SPS: [u8; 7] = [0x67, 66, 0, 30, 0x8d, 0x6b, 0xe4];
/// A skipped P picture with frame_num 60000, and one with frame_num 60001.
const FAR: [u8; 5] = [0x41, 0x9b, 0xd4, 0xc0, 0x2a];
const NEXT: [u8; 5] = [0x41, 0x9b, 0xd4, 0xc2, 0x2a];

/// An IDR picture of one I_PCM macroblock for `GAP_SPS`.
fn pcm_idr() -> Vec<u8> {
    let mut idr = vec![0x65, 0x88, 0x80, 0x00, 0x48, 0x68];
    idr.extend([0x80; 385]);
    idr
}

/// The result of each unit and, after a flush, the samples of every picture.
fn decode(decoder: &mut Decoder, nals: &[&[u8]]) -> (Vec<Result<(), DecodeError>>, Vec<Vec<u8>>) {
    let mut pictures = Vec::new();
    let mut drain = |decoder: &mut Decoder| {
        while let Some(picture) = decoder.receive() {
            let mut raw = Vec::new();
            for plane in &picture.planes {
                plane.write_raw(&mut raw);
            }
            pictures.push(raw);
        }
    };
    let mut results = Vec::new();
    for nal in nals {
        results.push(decoder.send_nal(nal, None));
        drain(decoder);
    }
    decoder.flush();
    drain(decoder);
    (results, pictures)
}

#[test]
fn a_frame_number_gap_wider_than_the_buffer_decodes_on() {
    let idr = pcm_idr();
    let (results, pictures) = decode(&mut Decoder::new(), &[&GAP_SPS, &PPS, &idr, &FAR, &NEXT]);
    assert_eq!(results, [Ok(()); 5]);
    // The second picture copies the frame inferred before it, and the third the second.
    assert_eq!(pictures.len(), 3);
    assert_eq!(pictures[0], [0x80; 384]);
    assert_eq!(pictures[1], pictures[2]);
}

#[test]
fn a_flushed_decoder_starts_the_next_sequence_as_a_new_one() {
    let idr = pcm_idr();
    let mut flushed = Decoder::new();
    decode(&mut flushed, &[&GAP_SPS, &PPS, &idr, &FAR, &NEXT]);
    let mut new = Decoder::new();
    decode(&mut new, &[&GAP_SPS, &PPS]);
    // Neither holds a picture or a frame number for the unit to continue from.
    for sequence in [&[&FAR[..]][..], &[&idr[..], &FAR[..]][..]] {
        assert_eq!(decode(&mut flushed, sequence), decode(&mut new, sequence));
    }
}

/// `value` as an Exp-Golomb code.
fn ue(value: u32) -> String {
    let code = value + 1;
    format!("{}{code:b}", "0".repeat(code.ilog2() as usize))
}

#[test]
fn more_references_than_the_buffer_holds_is_invalid_input() {
    let mut decoder = Decoder::new();
    for nal in [&GAP_SPS[..], &PPS, &pcm_idr()] {
        assert_eq!(decoder.send_nal(nal, None), Ok(()));
    }
    // Skipped P pictures that each stay as a long-term reference: memory management
    // operations 4 (twenty long-term indices) and 6 (the next index), against the
    // sequence's one reference frame.
    for number in 1..=40u32 {
        let bits = format!(
            "1001101{number:016b}001{}{}{}{}{}1{}1",
            ue(4),
            ue(20),
            ue(6),
            ue(number - 1),
            ue(0),
            ue(1),
        );
        let mut nal = vec![0x41];
        nal.resize(1 + bits.len().div_ceil(8), 0);
        for (i, bit) in bits.bytes().enumerate() {
            nal[1 + i / 8] |= (bit - b'0') << (7 - i % 8);
        }
        match decoder.send_nal(&nal, None) {
            Ok(()) => while decoder.receive().is_some() {},
            Err(error) => {
                assert_eq!(
                    error,
                    DecodeError::Invalid("decoded picture buffer overflow")
                );
                return;
            }
        }
    }
    panic!("forty long-term references were stored");
}

#[test]
fn refusals_name_the_field_that_is_out_of_range() {
    let mut decoder = Decoder::new();
    assert_eq!(
        decoder.send_nal(&[], None),
        Err(DecodeError::Invalid("empty NAL unit"))
    );
    assert_eq!(
        decoder.send_nal(&[0xe5], None),
        Err(DecodeError::Invalid("forbidden_zero_bit"))
    );
    // first_mb_in_slice 0, then slice_type 10; and slice_type 7 with parameter set 256.
    assert_eq!(
        decoder.send_nal(&[0x65, 0x85, 0xc0], None),
        Err(DecodeError::Invalid("slice_type"))
    );
    assert_eq!(
        decoder.send_nal(&[0x65, 0x88, 0x00, 0x80, 0x80], None),
        Err(DecodeError::Invalid("pic_parameter_set_id"))
    );
}
