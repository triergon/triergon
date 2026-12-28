//! Malformed input is a typed error and leaves the decoder usable.

use triergon_codec_hevc::{DecodeError, Decoder};

mod support;
use support::{PpsOptions, SpsOptions, access_unit, bare_nal, idr_slice, pps, slice_segment, sps};

/// A picture whose first slice references nothing, then a P slice of it that does: the
/// P slice is refused, and a later slice of the same picture, fed NAL unit by NAL unit,
/// must not reach slice state the refused one never made.
#[test]
fn a_refused_slice_leaves_later_slices_of_its_picture_decodable() {
    let mut decoder = Decoder::new();
    let _ = decoder.send(&access_unit(), None);
    let _ = decoder.send_nal(&bare_nal(1, &slice_segment(1, 0, 0)), None);
    let refused = decoder.send_nal(&bare_nal(1, &slice_segment(1, 4, 1)), None);
    assert!(
        matches!(refused, Err(DecodeError::Invalid(_))),
        "{refused:?}"
    );
    let _ = decoder.send_nal(&bare_nal(1, &slice_segment(1, 8, 0)), None);
    decoder.flush();
    while decoder.receive().is_some() {}
}

#[test]
fn a_refused_first_irap_allows_trailing_pictures_but_suppresses_rasl() {
    let trail = bare_nal(1, &[0xc0]); // first slice, PPS 0
    let rasl = bare_nal(8, &[0xc0]);
    let cra = bare_nal(21, &[0xa0]); // first slice, no_output_of_prior_pics = 0, PPS 0
    let eos = bare_nal(36, &[0x80]);
    let mut decoder = Decoder::new();

    assert_eq!(decoder.send_nal(&trail, None), Ok(()));
    let missing_pps = Err(DecodeError::Invalid("PPS"));
    assert_eq!(decoder.send_nal(&cra, None), missing_pps);
    assert_eq!(decoder.send_nal(&rasl, None), Ok(()));
    assert_eq!(decoder.send_nal(&trail, None), missing_pps);
    assert_eq!(decoder.send_nal(&eos, None), Ok(()));
    assert_eq!(decoder.send_nal(&rasl, None), Ok(()));
    assert_eq!(decoder.send_nal(&trail, None), missing_pps);
    decoder.flush();
    assert!(decoder.receive().is_none());

    decoder.reset();
    assert_eq!(decoder.send_nal(&trail, None), Ok(()));
    assert_eq!(decoder.send_nal(&cra, None), missing_pps);
    assert_eq!(decoder.send_nal(&rasl, None), Ok(()));
    assert_eq!(decoder.send_nal(&trail, None), missing_pps);
}

/// Conformance window offsets whose sum does not fit 32 bits describe no window of a
/// 64x64 picture.
#[test]
fn a_conformance_window_is_checked_before_it_is_scaled() {
    let options = SpsOptions {
        conformance_window: Some([0x8000_0000, 0x8000_0000, 0, 0]),
        ..SpsOptions::default()
    };
    let sps = support::sps_with(64, 64, 8, 2, &options);
    let mut decoder = Decoder::new();
    assert_eq!(
        decoder.send_nal(&bare_nal(33, &sps), None),
        Err(DecodeError::Invalid("conformance window"))
    );
}

/// The first slice of picture 1 references one picture; a later slice names four and
/// selects the fourth with ref_pic_lists_modification(), past the picture's list.
#[test]
fn a_slice_reference_count_must_match_its_picture() {
    let mut first = Vec::new();
    support::nal(&mut first, 33, &sps(64, 64, 8, 5));
    let pps = PpsOptions {
        lists_modification: true,
        ..PpsOptions::default()
    };
    support::nal(&mut first, 34, &support::pps_with(&pps));
    support::nal(&mut first, 19, &idr_slice());
    let mut b = support::Bits::default();
    b.flag(false); // first_slice_segment_in_pic_flag
    b.ue(0); // slice_pic_parameter_set_id
    b.put(4, 4); // slice_segment_address
    b.ue(1); // slice_type: P
    b.put(1, 8); // slice_pic_order_cnt_lsb
    b.flag(false); // short_term_ref_pic_set_sps_flag
    b.ue(4); // num_negative_pics
    b.ue(0); // num_positive_pics
    for _ in 0..4 {
        b.ue(0); // delta_poc_s0_minus1
        b.flag(true); // used_by_curr_pic_s0_flag
    }
    b.flag(false); // num_ref_idx_active_override_flag
    b.flag(true); // ref_pic_list_modification_flag_l0
    b.put(3, 2); // list_entry_l0[0]
    b.ue(0); // five_minus_max_num_merge_cand
    b.ue(0); // slice_qp_delta
    let later = support::with_filler(b);

    let mut decoder = Decoder::new();
    let _ = decoder.send(&first, None);
    let _ = decoder.send_nal(&bare_nal(1, &slice_segment(1, 0, 1)), None);
    assert_eq!(
        decoder.send_nal(&bare_nal(1, &later), None),
        Err(DecodeError::Invalid(
            "NumPicTotalCurr changed within a picture"
        ))
    );
}

/// Picture 1 names a long-term picture by its MSB cycle. With 256 LSB values a cycle of
/// 2^23 gives order count -2^31, the least PicOrderCntVal; a cycle of 2^24 (still within
/// the field's range) gives -2^32, which names no picture.
#[test]
fn a_long_term_order_count_is_formed_without_wrapping() {
    let options = SpsOptions {
        long_term_refs: true,
        ..SpsOptions::default()
    };
    let mut idr = Vec::new();
    support::nal(&mut idr, 33, &support::sps_with(64, 64, 8, 3, &options));
    support::nal(&mut idr, 34, &pps());
    support::nal(&mut idr, 19, &idr_slice());
    let picture = |cycle: u32| {
        let mut b = support::Bits::default();
        b.flag(true); // first_slice_segment_in_pic_flag
        b.ue(0); // slice_pic_parameter_set_id
        b.ue(1); // slice_type: P
        b.put(1, 8); // slice_pic_order_cnt_lsb
        b.flag(false); // short_term_ref_pic_set_sps_flag
        b.ue(1); // num_negative_pics
        b.ue(0); // num_positive_pics
        b.ue(0); // delta_poc_s0_minus1
        b.flag(true); // used_by_curr_pic_s0_flag
        b.ue(1); // num_long_term_pics
        b.put(0, 8); // poc_lsb_lt
        b.flag(false); // used_by_curr_pic_lt_flag
        b.flag(true); // delta_poc_msb_present_flag
        b.ue(cycle); // delta_poc_msb_cycle_lt
        b.flag(false); // num_ref_idx_active_override_flag
        b.ue(0); // five_minus_max_num_merge_cand
        b.ue(0); // slice_qp_delta
        bare_nal(1, &support::with_filler(b))
    };
    let refused = Err(DecodeError::Invalid("reference order count"));

    let mut decoder = Decoder::new();
    let _ = decoder.send(&idr, None);
    assert_ne!(decoder.send_nal(&picture(1 << 23), None), refused);
    decoder.flush();
    assert_eq!(core::iter::from_fn(|| decoder.receive()).count(), 2);

    let mut decoder = Decoder::new();
    let _ = decoder.send(&idr, None);
    assert_eq!(decoder.send_nal(&picture(1 << 24), None), refused);
}

#[test]
fn a_nal_timestamp_applies_only_to_the_picture_it_starts() {
    for pts in [None, Some(22)] {
        let mut decoder = Decoder::new();
        decoder
            .send_nal(&bare_nal(33, &sps(64, 64, 8, 2)), None)
            .unwrap();
        decoder.send_nal(&bare_nal(34, &pps()), Some(11)).unwrap();
        // Filler can refuse the slice data after admitting the picture.
        let _result = decoder.send_nal(&bare_nal(19, &idr_slice()), pts);
        decoder.flush();
        assert_eq!(decoder.receive().unwrap().pts, pts);
    }
}

/// A second SPS under the same id between two slice segments of a picture is for a
/// later picture: the segment is read and decoded with the picture's own 64x64 sequence,
/// not with one whose 64 CTBs the picture has no storage for.
#[test]
fn a_later_slice_segment_uses_its_pictures_parameter_sets() {
    let mut decoder = Decoder::new();
    let _ = decoder.send_nal(&bare_nal(33, &sps(64, 64, 8, 2)), None);
    let _ = decoder.send_nal(&bare_nal(34, &pps()), None);
    let _ = decoder.send_nal(&bare_nal(19, &idr_slice()), None);
    assert_eq!(
        decoder.send_nal(&bare_nal(33, &sps(128, 128, 8, 2)), None),
        Ok(())
    );
    let mut b = support::Bits::default();
    b.flag(false); // first_slice_segment_in_pic_flag
    b.flag(false); // no_output_of_prior_pics_flag
    b.ue(0); // slice_pic_parameter_set_id
    b.put(40, 6); // slice_segment_address in a picture of 64 CTBs
    b.ue(2); // slice_type: I
    b.ue(0); // slice_qp_delta (se(v) 0)
    let _ = decoder.send_nal(&bare_nal(19, &support::with_filler(b)), None);
    decoder.flush();
    let picture = decoder.receive().expect("the 64x64 picture");
    assert_eq!((picture.width, picture.height), (64, 64));
}

#[test]
fn a_slice_segment_naming_another_pps_than_its_picture_is_refused() {
    let mut decoder = Decoder::new();
    let _ = decoder.send(&access_unit(), None);
    let _ = decoder.send_nal(&bare_nal(1, &slice_segment(1, 0, 0)), None);
    let mut b = support::Bits::default();
    b.flag(false); // first_slice_segment_in_pic_flag
    b.ue(1); // slice_pic_parameter_set_id
    assert_eq!(
        decoder.send_nal(&bare_nal(1, &support::with_filler(b)), None),
        Err(DecodeError::Invalid("PPS changed within a picture"))
    );
}

/// Only an IRAP picture that starts a coded video sequence activates another SPS: a
/// trailing picture may not refer to stored pictures of another size.
#[test]
fn an_sps_change_within_a_coded_video_sequence_is_refused() {
    let changed = Err(DecodeError::Invalid(
        "SPS changed within a coded video sequence",
    ));
    let mut decoder = Decoder::new();
    let _ = decoder.send(&access_unit(), None);
    assert_eq!(
        decoder.send_nal(&bare_nal(33, &sps(128, 128, 8, 2)), None),
        Ok(())
    );
    let trailing = bare_nal(1, &slice_segment(1, 0, 1));
    assert_eq!(decoder.send_nal(&trailing, None), changed);

    // The same SPS sent again is no change.
    let _ = decoder.send_nal(&bare_nal(33, &sps(64, 64, 8, 2)), None);
    assert_ne!(decoder.send_nal(&trailing, None), changed);

    // A CRA picture with the new SPS starts a sequence, as an IDR picture would.
    let _ = decoder.send_nal(&bare_nal(33, &sps(128, 128, 8, 2)), None);
    let cra = bare_nal(21, &support::cra_slice(2));
    assert_ne!(decoder.send_nal(&cra, None), changed);
    let trailing = bare_nal(1, &slice_segment(3, 0, 1));
    assert_ne!(decoder.send_nal(&trailing, None), changed);
    decoder.flush();
    let sizes: Vec<_> = std::iter::from_fn(|| decoder.receive())
        .map(|picture| picture.width)
        .collect();
    assert_eq!(sizes, [64, 64, 128, 128]);
}

/// A sequence that declares a buffer of two pictures may reference more than one: a set
/// is held to the 16 pictures of the largest buffer.
#[test]
fn a_reference_picture_set_may_outgrow_the_buffer_its_sequence_declares() {
    let refused = Err(DecodeError::Invalid("num_negative_pics"));
    for (refs, is_refused) in [(2, false), (16, false), (17, true)] {
        let mut decoder = Decoder::new();
        let _ = decoder.send(&access_unit(), None);
        let sent = decoder.send_nal(&bare_nal(1, &support::p_slice(20, refs)), None);
        assert_eq!(sent == refused, is_refused, "{refs} references: {sent:?}");
    }
}

/// Slice segments of a picture come in increasing address order: one at an address
/// already passed would decode its coding tree blocks a second time.
#[test]
fn a_slice_segment_address_must_increase_within_a_picture() {
    let mut decoder = Decoder::new();
    let _ = decoder.send(&access_unit(), None);
    let _ = decoder.send_nal(&bare_nal(1, &slice_segment(1, 0, 0)), None);
    let refused = Err(DecodeError::Invalid("slice_segment_address"));
    assert_ne!(
        decoder.send_nal(&bare_nal(1, &slice_segment(1, 4, 0)), None),
        refused
    );
    for address in [4, 2] {
        let segment = bare_nal(1, &slice_segment(1, address, 0));
        assert_eq!(decoder.send_nal(&segment, None), refused);
    }
}

/// The planes of the picture an SPS, a PPS and an IDR slice give.
fn decoded(sps: &SpsOptions, pps: &PpsOptions, slice_qp_delta: i32) -> Vec<u8> {
    let mut decoder = Decoder::new();
    let sps = bare_nal(33, &support::sps_with(64, 64, 8, 2, sps));
    assert_eq!(decoder.send_nal(&sps, None), Ok(()));
    let pps = bare_nal(34, &support::pps_with(pps));
    assert_eq!(decoder.send_nal(&pps, None), Ok(()));
    // The filler that is the slice data decodes until it ends.
    let _ = decoder.send_nal(
        &bare_nal(19, &support::idr_slice_with(slice_qp_delta)),
        None,
    );
    decoder.flush();
    let mut samples = Vec::new();
    for plane in &decoder.receive().expect("a picture").planes {
        plane.write_raw(&mut samples);
    }
    samples
}

/// A field outside the range its SPS gives it (7.4.3.2.1, 7.4.3.3.1) decodes as the value
/// in range that means the same.
#[test]
fn a_field_outside_the_range_of_its_sps_decodes() {
    let (sps, pps) = (SpsOptions::default(), PpsOptions::default());
    // A slice QP of 0 from an initial QP below it.
    let below = PpsOptions {
        init_qp_minus26: -27,
        ..PpsOptions::default()
    };
    let lowest = PpsOptions {
        init_qp_minus26: -26,
        ..PpsOptions::default()
    };
    assert_eq!(decoded(&sps, &below, 1), decoded(&sps, &lowest, 0));
    // Quantisation groups of 4x4 and of the 8x8 smallest coding block.
    let group = |depth| PpsOptions {
        qp_delta_depth: Some(depth),
        ..PpsOptions::default()
    };
    assert_eq!(decoded(&sps, &group(2), 0), decoded(&sps, &group(1), 0));
    // A merge region of 64x64 with 16x16 coding tree blocks.
    let region = PpsOptions {
        log2_parallel_merge_level_minus2: 4,
        ..PpsOptions::default()
    };
    assert_eq!(decoded(&sps, &region, 0), decoded(&sps, &pps, 0));
    // 8x8 PCM blocks, which no 16x16 smallest coding block is.
    let blocks = |pcm| SpsOptions {
        log2_min_cb_minus3: 1,
        pcm,
        ..SpsOptions::default()
    };
    assert_eq!(
        decoded(&blocks(true), &pps, 0),
        decoded(&blocks(false), &pps, 0)
    );
}

/// A reorder depth is held to the largest buffer, not to the one its sequence declares.
#[test]
fn a_reorder_depth_may_outgrow_the_buffer_its_sequence_declares() {
    let refused = Err(DecodeError::Invalid("sps_max_num_reorder_pics"));
    for (reorder, expected) in [(2, Ok(())), (15, Ok(())), (16, refused)] {
        let options = SpsOptions {
            reorder,
            ..SpsOptions::default()
        };
        let sps = support::sps_with(64, 64, 8, 2, &options);
        let sent = Decoder::new().send_nal(&bare_nal(33, &sps), None);
        assert_eq!(sent, expected, "{reorder} pictures");
    }
}

/// After the end of a stream nothing is left to refer to: a trailing picture is skipped
/// and decoding resumes at the next random access point.
#[test]
fn decoding_resumes_at_a_random_access_point_after_a_flush() {
    let mut decoder = Decoder::new();
    let _ = decoder.send(&access_unit(), None);
    decoder.flush();
    assert!(decoder.receive().is_some());
    assert_eq!(
        decoder.send_nal(&bare_nal(1, &slice_segment(1, 0, 1)), None),
        Ok(())
    );
    decoder.flush();
    assert!(decoder.receive().is_none());
    let _ = decoder.send(&access_unit(), None);
    decoder.flush();
    assert!(decoder.receive().is_some());
}

/// Parameter sets sent again unchanged before every picture, an end of sequence, then
/// a CRA picture with a leading picture and another SPS under the same id: all valid.
#[test]
fn resent_parameter_sets_and_a_new_sequence_after_its_end_are_accepted() {
    let refusals = [
        "SPS changed within a coded video sequence",
        "PPS changed within a picture",
        "slice_segment_address",
        "num_negative_pics",
    ];
    let mut decoder = Decoder::new();
    let send = |decoder: &mut Decoder, nal_unit_type, rbsp: &[u8]| {
        let result = decoder.send_nal(&bare_nal(nal_unit_type, rbsp), None);
        if let Err(DecodeError::Invalid(what)) = result {
            assert!(!refusals.contains(&what), "{what}");
        }
    };
    send(&mut decoder, 33, &sps(64, 64, 8, 2));
    send(&mut decoder, 34, &pps());
    send(&mut decoder, 19, &idr_slice());
    for poc in 1..4 {
        send(&mut decoder, 33, &sps(64, 64, 8, 2));
        send(&mut decoder, 34, &pps());
        send(&mut decoder, 1, &slice_segment(poc, 0, 1));
        send(&mut decoder, 34, &pps());
        send(&mut decoder, 1, &slice_segment(poc, 8, 1));
    }
    send(&mut decoder, 36, &[0x80]); // end of sequence
    send(&mut decoder, 33, &sps(128, 128, 8, 2));
    send(&mut decoder, 34, &pps());
    send(&mut decoder, 21, &support::cra_slice(4));
    send(&mut decoder, 8, &slice_segment(3, 0, 1)); // RASL, skipped
    send(&mut decoder, 1, &slice_segment(5, 0, 1));
    decoder.flush();
    let sizes: Vec<_> = std::iter::from_fn(|| decoder.receive())
        .map(|picture| picture.width)
        .collect();
    assert_eq!(sizes, [64, 64, 64, 64, 128, 128]);
}

/// A flushed decoder stands as a new one: the next sequence decodes to the same
/// pictures in both, whatever the flushed one decoded before.
#[test]
fn a_flushed_decoder_decodes_the_next_sequence_as_a_new_one_does() {
    let drain = |decoder: &mut Decoder| {
        decoder.flush();
        std::iter::from_fn(|| decoder.receive())
            .map(|picture| {
                let mut samples = Vec::new();
                picture.planes[0].write_raw(&mut samples);
                (picture.width, picture.height, samples)
            })
            .collect::<Vec<_>>()
    };
    let sequence = |decoder: &mut Decoder, size| {
        let _ = decoder.send(&support::idr_access_unit(size, size, 8, 2), None);
        for poc in 1..3 {
            let _ = decoder.send_nal(&bare_nal(1, &slice_segment(poc, 0, 1)), None);
        }
    };
    let mut flushed = Decoder::new();
    sequence(&mut flushed, 64);
    assert_eq!(drain(&mut flushed).len(), 3);
    let mut new = Decoder::new();
    sequence(&mut flushed, 128);
    sequence(&mut new, 128);
    let pictures = drain(&mut new);
    assert_eq!(pictures.len(), 3);
    assert_eq!(drain(&mut flushed), pictures);
}
