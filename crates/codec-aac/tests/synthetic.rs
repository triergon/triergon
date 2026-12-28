//! Self-contained ADTS tests with synthetic (self-authored) bitstreams.
use triergon_codec::{AudioDecoder, Budget, Concealment};
use triergon_codec_aac::compat::ffmpeg::Policy;
use triergon_codec_aac::{
    AudioFrame, DecodeError, Decoder, Feature, Limits, RawLcConfig, RawLcDecoder, Speaker,
};

const MONO: RawLcConfig = RawLcConfig {
    frequency_index: 4,
    channel_configuration: 1,
};

struct Bw {
    bits: Vec<u8>,
}

impl Bw {
    fn new() -> Bw {
        Bw { bits: Vec::new() }
    }
    fn put(&mut self, v: u32, n: u32) {
        for i in (0..n).rev() {
            self.bits.push(((v >> i) & 1) as u8);
        }
    }
    fn align(&mut self) {
        while !self.bits.len().is_multiple_of(8) {
            self.bits.push(0);
        }
    }
    fn bytes(mut self) -> Vec<u8> {
        self.align();
        self.bits
            .chunks(8)
            .map(|c| c.iter().fold(0u8, |a, &b| (a << 1) | b))
            .collect()
    }
}

/// Silent single channel element (max_sfb 0) followed by END.
fn silent_block(w: &mut Bw, cpe: bool) {
    if cpe {
        w.put(1, 3);
        w.put(0, 4);
        w.put(0, 1); // common_window 0
        for _ in 0..2 {
            silent_ics(w);
        }
    } else {
        w.put(0, 3);
        w.put(0, 4);
        silent_ics(w);
    }
    w.put(7, 3);
    w.align();
}

fn silent_ics(w: &mut Bw) {
    w.put(100, 8); // global_gain
    w.put(0, 1); // reserved
    w.put(0, 2); // ONLY_LONG
    w.put(0, 1); // sine
    w.put(0, 6); // max_sfb
    w.put(0, 1); // predictor_data_present
    w.put(0, 3); // pulse, tns, gain control
}

fn adts(profile: u32, sfi: u32, chcfg: u32, blocks: &[Vec<u8>], crc: bool) -> Vec<u8> {
    let nblk = blocks.len();
    let mut extra = 0;
    if crc {
        extra = 2 * (nblk - 1) + 2 + if nblk > 1 { 2 * nblk } else { 0 };
    }
    let payload_len: usize = blocks.iter().map(Vec::len).sum();
    let len = 7 + extra + payload_len;
    let mut h = Bw::new();
    h.put(0xfff, 12);
    h.put(0, 1);
    h.put(0, 2);
    h.put(!crc as u32, 1);
    h.put(profile, 2);
    h.put(sfi, 4);
    h.put(0, 1);
    h.put(chcfg, 3);
    h.put(0, 4);
    h.put(len as u32, 13);
    h.put(0x7ff, 11);
    h.put(nblk as u32 - 1, 2);
    let mut out = h.bytes();
    if crc {
        for _ in 1..nblk {
            out.extend_from_slice(&[0, 0]); // raw_data_block_position
        }
        out.extend_from_slice(&[0, 0]); // crc_check
    }
    for b in blocks {
        out.extend_from_slice(b);
        if crc && nblk > 1 {
            out.extend_from_slice(&[0, 0]);
        }
    }
    out
}

fn block(cpe: bool) -> Vec<u8> {
    let mut w = Bw::new();
    silent_block(&mut w, cpe);
    w.bytes()
}

#[test]
fn an_explicit_container_edit_supersedes_the_adts_delay_signature() {
    use triergon_codec_aac::compat::ffmpeg::{Policy, priming};

    let mut bits = Bw::new();
    bits.put(6, 3); // ID_FIL
    bits.put(15, 4);
    bits.put(1, 8); // escape count, 15 + 1 - 1
    bits.put(0, 4); // EXT_FILL
    bits.put(0, 13);
    for byte in b"libfaac 1.23" {
        bits.put(u32::from(*byte), 8);
    }
    bits.put(0, 7); // remainder of the fill element
    silent_block(&mut bits, false);
    let packet = adts(1, 3, 1, &[bits.bytes()], false);

    let mut pcm = AudioFrame::default();
    Decoder::new()
        .with_policy(Policy::Reference)
        .decode(&packet, &mut pcm)
        .unwrap();
    assert_eq!(pcm.samples_per_channel, 0);

    Decoder::new().decode(&packet, &mut pcm).unwrap();
    assert_eq!(pcm.samples_per_channel, 1024);

    let mut decoder = Decoder::new()
        .with_policy(Policy::Reference)
        .with_priming_policy(priming::Policy::Container);
    decoder.decode(&packet, &mut pcm).unwrap();
    assert_eq!((pcm.sample_rate, pcm.samples_per_channel), (48_000, 1024));
    decoder.reset();
    decoder.decode(&packet, &mut pcm).unwrap();
    assert_eq!(pcm.samples_per_channel, 1024);
}

#[test]
fn raw_fixed_layouts_follow_the_speaker_configuration() {
    use Speaker::{
        BackCenter, BackLeft, BackRight, FrontCenter, FrontLeft, FrontLeftOfCenter, FrontRight,
        FrontRightOfCenter, LowFrequency, SideLeft, SideRight, TopFrontLeft, TopFrontRight,
    };
    let cases: &[(u8, &[u32], &[Speaker])] = &[
        (
            6,
            &[0, 1, 1, 3],
            &[
                FrontLeft,
                FrontRight,
                FrontCenter,
                LowFrequency,
                SideLeft,
                SideRight,
            ],
        ),
        (
            7,
            &[0, 1, 1, 1, 3],
            &[
                FrontLeft,
                FrontRight,
                FrontCenter,
                LowFrequency,
                FrontLeftOfCenter,
                FrontRightOfCenter,
                SideLeft,
                SideRight,
            ],
        ),
        (
            11,
            &[0, 1, 1, 0, 3],
            &[
                FrontLeft,
                FrontRight,
                FrontCenter,
                LowFrequency,
                BackCenter,
                SideLeft,
                SideRight,
            ],
        ),
        (
            12,
            &[0, 1, 1, 1, 3],
            &[
                FrontLeft,
                FrontRight,
                FrontCenter,
                LowFrequency,
                BackLeft,
                BackRight,
                SideLeft,
                SideRight,
            ],
        ),
        (
            14,
            &[0, 1, 1, 3, 1],
            &[
                FrontLeft,
                FrontRight,
                FrontCenter,
                LowFrequency,
                SideLeft,
                SideRight,
                TopFrontLeft,
                TopFrontRight,
            ],
        ),
    ];
    let budget = Budget::new(4 << 20).unwrap();
    for &(config, elements, speakers) in cases {
        let mut bits = Bw::new();
        for (tag, &kind) in elements.iter().enumerate() {
            bits.put(kind, 3);
            bits.put(tag as u32, 4);
            if kind == 1 {
                bits.put(0, 1); // common_window
                silent_ics(&mut bits);
            }
            silent_ics(&mut bits);
        }
        bits.put(7, 3); // END
        let mut decoder = RawLcDecoder::new_in(
            RawLcConfig {
                frequency_index: 4,
                channel_configuration: config,
            },
            &budget,
        )
        .unwrap();
        let mut frame = AudioFrame::default();
        decoder.decode(&bits.bytes(), &mut frame).unwrap();
        assert_eq!(frame.layout.speakers(), speakers);
        assert_eq!(
            (frame.sample_rate, frame.samples_per_channel),
            (44_100, 1024)
        );
    }
}

#[test]
fn raw_lc_refuses_sbr_and_bytes_after_its_single_block() {
    let mut decoder = RawLcDecoder::new(MONO).unwrap();
    let mut frame = AudioFrame::default();
    assert_eq!(
        decoder.decode(
            &vec![0; RawLcDecoder::MAX_ACCESS_UNIT_BYTES + 1],
            &mut frame
        ),
        Err(DecodeError::Policy("raw AAC access unit"))
    );
    let mut packet = block(false);
    packet.push(0);
    assert_eq!(
        decoder.decode(&packet, &mut frame),
        Err(DecodeError::Invalid("AAC access unit extent"))
    );
    let mut bits = Bw::new();
    bits.put(6, 3); // FIL
    bits.put(1, 4); // one byte
    bits.put(13, 4); // EXT_SBR_DATA
    bits.put(0, 4);
    bits.put(7, 3); // END
    assert_eq!(
        decoder.decode(&bits.bytes(), &mut frame),
        Err(DecodeError::Unsupported(Feature::RawSbr))
    );
    assert_eq!(frame.samples_per_channel, 0);
    decoder.decode(&block(false), &mut frame).unwrap();
    assert_eq!(frame.samples_per_channel, 1024);
}

#[test]
fn raw_program_matches_tags_and_keeps_the_container_layout() {
    let mut program = Bw::new();
    program_config(&mut program, [&[(false, 2), (false, 9)], &[], &[]], &[]);
    let program = program.bytes();
    let budget = Budget::new(4 << 20).unwrap();
    assert!(RawLcDecoder::with_program_config_in(3, &program, &budget).is_err());
    let mut decoder = RawLcDecoder::with_program_config_in(4, &program, &budget).unwrap();
    let packet = |tags: &[u32]| {
        let mut bits = Bw::new();
        bits.put(5, 3); // An in-band PCE cannot replace the container program.
        program_config(&mut bits, [&[(false, 0)], &[], &[]], &[]);
        for &tag in tags {
            bits.put(0, 3); // SCE
            bits.put(tag, 4);
            if tag == 9 {
                noise_ics(&mut bits);
            } else {
                silent_ics(&mut bits);
            }
        }
        bits.put(7, 3);
        bits.bytes()
    };
    let mut frame = AudioFrame::default();
    for tags in [&[2][..], &[2, 2], &[2, 3]] {
        assert!(decoder.decode(&packet(tags), &mut frame).is_err());
        assert_eq!(frame.samples_per_channel, 0);
    }
    decoder.decode(&packet(&[9, 2]), &mut frame).unwrap();
    assert_eq!(frame.samples_per_channel, 1024);
    assert_eq!(
        frame.layout.speakers(),
        &[Speaker::FrontLeft, Speaker::FrontRight]
    );
    assert!(frame.planes[0].iter().all(|&sample| sample == 0.0));
    assert!(frame.planes[1].iter().any(|&sample| sample != 0.0));
}

#[test]
fn raw_program_places_a_rear_pair_of_single_elements() {
    use Speaker::{BackLeft, BackRight, FrontLeft, FrontRight, SideLeft, SideRight};
    let mut program = Bw::new();
    program_config(
        &mut program,
        [&[(true, 0)], &[], &[(true, 1), (false, 2), (false, 3)]],
        &[],
    );
    let mut packet = Bw::new();
    for (kind, tag, noise) in [(1, 0, false), (1, 1, true), (0, 2, true), (0, 3, false)] {
        packet.put(kind, 3);
        packet.put(tag, 4);
        if kind == 1 {
            packet.put(0, 1);
            silent_ics(&mut packet);
        }
        if noise {
            noise_ics(&mut packet);
        } else {
            silent_ics(&mut packet);
        }
    }
    packet.put(7, 3);
    let budget = Budget::new(4 << 20).unwrap();
    let mut decoder = RawLcDecoder::with_program_config_in(4, &program.bytes(), &budget).unwrap();
    let mut frame = AudioFrame::default();
    decoder.decode(&packet.bytes(), &mut frame).unwrap();
    assert_eq!(
        frame.layout.speakers(),
        &[
            FrontLeft, FrontRight, BackLeft, BackRight, SideLeft, SideRight
        ]
    );
    let audible: Vec<_> = frame
        .planes
        .iter()
        .map(|plane| plane.iter().any(|&sample| sample != 0.0))
        .collect();
    assert_eq!(audible, [false, false, true, false, false, true]);
}

#[test]
fn raw_program_uses_only_crc_valid_height_information() {
    let budget = Budget::new(4 << 20).unwrap();
    let packet = block(false);
    for (comment, expected) in [
        (&[0xac, 0x40, 0xf4][..], Speaker::TopFrontCenter),
        (&[0xac, 0x40, 0xf5][..], Speaker::FrontCenter),
        (&[0xac, 0x40][..], Speaker::FrontCenter),
    ] {
        let mut program = Bw::new();
        program_config(&mut program, [&[(false, 0)], &[], &[]], comment);
        let mut decoder =
            RawLcDecoder::with_program_config_in(4, &program.bytes(), &budget).unwrap();
        let mut frame = AudioFrame::default();
        decoder.decode(&packet, &mut frame).unwrap();
        assert_eq!(frame.layout.speakers(), &[expected]);
    }
}

#[test]
fn raw_program_refuses_ambiguous_speaker_positions() {
    let mut program = Bw::new();
    program_config(
        &mut program,
        [
            &[(false, 0)],
            &[(true, 0)],
            &[(true, 1), (false, 1), (false, 2)],
        ],
        &[],
    );
    let budget = Budget::new(4 << 20).unwrap();
    assert!(matches!(
        RawLcDecoder::with_program_config_in(4, &program.bytes(), &budget),
        Err(DecodeError::Unsupported(Feature::RawProgramLayout))
    ));
}

#[test]
fn raw_output_capacity_is_charged_before_overlap_advances() {
    let budget = Budget::new(4 << 20).unwrap();
    let mut tested = RawLcDecoder::new_in(MONO, &budget).unwrap();
    let mut reference = RawLcDecoder::new_in(MONO, &budget).unwrap();
    let packet = noise_block(false, false, false);
    let mut expected = AudioFrame::default();
    let mut actual = AudioFrame::default();
    tested.decode(&packet, &mut actual).unwrap();
    reference.decode(&packet, &mut expected).unwrap();
    let pressure = budget.reserve(budget.available()).unwrap();
    let mut larger = AudioFrame {
        planes: vec![Vec::with_capacity(2048)],
        ..AudioFrame::default()
    };
    assert!(matches!(
        tested.decode(&packet, &mut larger),
        Err(DecodeError::Budget(_))
    ));
    assert_eq!(larger.samples_per_channel, 0);
    drop(pressure);
    tested.decode(&packet, &mut actual).unwrap();
    reference.decode(&packet, &mut expected).unwrap();
    assert!(expected.planes[0].iter().any(|&sample| sample != 0.0));
    assert_eq!(actual.planes, expected.planes);
}

#[test]
fn a_truncated_raw_coupling_element_releases_its_charge() {
    let budget = Budget::new(4 << 20).unwrap();
    let mut decoder = RawLcDecoder::new_in(MONO, &budget).unwrap();
    let mut frame = AudioFrame::default();
    let packet = block(false);
    decoder.decode(&packet, &mut frame).unwrap();
    let used = budget.used();
    assert!(decoder.decode(&[0x40], &mut frame).is_err()); // CCE with no body
    assert_eq!(budget.used(), used);
    decoder.decode(&packet, &mut frame).unwrap();
}

#[test]
fn silent_mono_frame() {
    let mut d = Decoder::new();
    assert_eq!(d.sample_rate(), None);
    let mut f = AudioFrame::default();
    d.decode(&adts(1, 4, 1, &[block(false)], false), &mut f)
        .unwrap();
    assert_eq!(f.sample_rate, 44100);
    assert_eq!(d.sample_rate(), Some(f.sample_rate));
    assert_eq!(f.samples_per_channel, 1024);
    assert_eq!(f.layout.speakers(), &[Speaker::FrontCenter]);
    assert!(f.planes[0].iter().all(|&s| s == 0.0));
}

#[test]
fn crc_protected_and_multiple_raw_data_blocks() {
    let mut d = Decoder::new();
    let mut f = AudioFrame::default();
    let report =
        AudioDecoder::decode(&mut d, &adts(1, 3, 2, &[block(true)], true), &mut f).unwrap();
    assert_eq!(f.samples_per_channel, 1024);
    assert!(
        report
            .concealment
            .contains(Concealment::CHECKSUM_UNVERIFIED)
    );
    assert_eq!(
        f.layout.speakers(),
        &[Speaker::FrontLeft, Speaker::FrontRight]
    );
    // three raw_data_blocks in one ADTS frame, with and without CRC
    for crc in [false, true] {
        let decoded = AudioDecoder::decode(
            &mut d,
            &adts(1, 3, 2, &[block(true), block(true), block(true)], crc),
            &mut f,
        )
        .unwrap();
        assert_eq!(f.samples_per_channel, 3 * 1024);
        assert_eq!(f.planes.len(), 2);
        assert_eq!(decoded.concealment.is_clean(), !crc);
        assert_eq!(decoded.concealment, d.decode_info());
    }
    // A complete last block still needs both bytes of its signalled CRC.
    let mut partial = adts(1, 3, 2, &[block(true), block(true)], true);
    partial.pop();
    let len = partial.len();
    partial[3] = (partial[3] & 0xfc) | ((len >> 11) as u8 & 3);
    partial[4] = (len >> 3) as u8;
    partial[5] = (partial[5] & 0x1f) | ((len as u8 & 7) << 5);
    assert_eq!(d.decode(&partial, &mut f), Err(DecodeError::Truncated));
    assert_eq!(f.samples_per_channel, 0);
    assert!(d.decode_info().is_clean());

    assert!(d.decode(&[], &mut f).is_err());
    assert_eq!(d.decode_info(), Concealment::default());
}

#[test]
fn a_fill_count_that_runs_past_the_block_is_a_fill_overrun() {
    let mut w = Bw::new();
    for _ in 0..4 {
        w.put(6, 3); // ID_FIL
        w.put(0, 4); // no bytes
    }
    w.put(6, 3); // ID_FIL
    w.put(1, 1); // the only bit of its count inside the block: count 8
    let mut frame = AudioFrame::default();
    assert_eq!(
        Decoder::new().decode(&adts(1, 4, 1, &[w.bytes()], false), &mut frame),
        Err(DecodeError::Invalid("fill element overrun"))
    );
}

#[test]
fn typed_errors() {
    let mut d = Decoder::new();
    let mut f = AudioFrame::default();
    assert_eq!(
        d.decode(&[0xff, 0xf1, 0x50], &mut f),
        Err(DecodeError::Truncated)
    );
    assert!(matches!(
        d.decode(&[0x12; 16], &mut f),
        Err(DecodeError::Invalid(_))
    ));
    // profile 2 = SSR
    assert_eq!(
        d.decode(&adts(2, 4, 1, &[block(false)], false), &mut f),
        Err(DecodeError::Unsupported(Feature::SsrGainControl))
    );
    // header claims more bytes than given
    let mut a = adts(1, 4, 1, &[block(false)], false);
    a.truncate(a.len() - 1);
    assert_eq!(d.decode(&a, &mut f), Err(DecodeError::Truncated));
    // element not in the channel configuration (CPE in a 3-channel configuration slot list is fine,
    // an LFE in configuration 2 is not)
    let mut w = Bw::new();
    w.put(3, 3);
    w.put(0, 4);
    silent_ics(&mut w);
    w.put(7, 3);
    assert!(matches!(
        d.decode(&adts(1, 4, 2, &[w.bytes()], false), &mut f),
        Err(DecodeError::Invalid(_))
    ));
    // the decoder keeps working afterwards
    d.decode(&adts(1, 4, 1, &[block(false)], false), &mut f)
        .unwrap();
    assert_eq!(f.samples_per_channel, 1024);
}

#[test]
fn fixed_channel_configurations_map_like_ffmpeg() {
    use Speaker::*;
    use triergon_codec_aac::compat::ffmpeg::Policy;
    let cases: &[(u32, &[bool], &[Speaker])] = &[
        (3, &[false, true], &[FrontLeft, FrontRight, FrontCenter]),
        (
            4,
            &[false, true, false],
            &[FrontLeft, FrontRight, FrontCenter, BackCenter],
        ),
        (
            5,
            &[false, true, true],
            &[FrontLeft, FrontRight, FrontCenter, SideLeft, SideRight],
        ),
        (
            7,
            &[false, true, true, true],
            &[
                FrontLeft,
                FrontRight,
                FrontCenter,
                LowFrequency,
                BackLeft,
                BackRight,
                SideLeft,
                SideRight,
            ],
        ),
    ];
    for &(cfg, elems, want) in cases {
        let mut w = Bw::new();
        for &cpe in elems {
            if cpe {
                w.put(1, 3);
                w.put(0, 4);
                w.put(0, 1);
                silent_ics(&mut w);
                silent_ics(&mut w);
            } else {
                w.put(0, 3);
                w.put(0, 4);
                silent_ics(&mut w);
            }
        }
        if cfg == 7 {
            w.put(3, 3);
            w.put(0, 4);
            silent_ics(&mut w);
        }
        w.put(7, 3);
        let mut d = Decoder::new().with_policy(Policy::Reference);
        let mut f = AudioFrame::default();
        d.decode(&adts(1, 4, cfg, &[w.bytes()], false), &mut f)
            .unwrap();
        assert_eq!(f.layout.speakers(), want, "chcfg {cfg}");
    }
}

#[test]
fn a_budget_too_small_for_the_channel_state_is_a_typed_error() {
    let mut d = Decoder::with_limits(Limits {
        live_storage_bytes: 16 * 1024,
    })
    .unwrap();
    let mut f = AudioFrame::default();
    let frame = adts(1, 4, 1, &[block(false)], false);
    for _ in 0..2 {
        assert!(matches!(
            d.decode(&frame, &mut f),
            Err(DecodeError::Budget(_))
        ));
        assert_eq!(f.samples_per_channel, 0);
    }
}

#[test]
fn a_shared_budget_returns_to_idle_when_the_decoder_drops() {
    let budget = Budget::new(1 << 20).unwrap();
    let idle = budget.used();
    let mut d = Decoder::new_in(&budget);
    let mut f = AudioFrame::default();
    d.decode(&adts(1, 4, 1, &[block(false)], false), &mut f)
        .unwrap();
    assert!(budget.used() >= idle + 2 * 2048 * size_of::<f32>() + 1024 * size_of::<f32>());
    drop(d);
    assert_eq!(budget.used(), idle);
}

#[test]
fn decoding_resumes_after_a_refusal() {
    let budget = Budget::new(1 << 20).unwrap();
    let mut d = Decoder::new_in(&budget);
    let mut f = AudioFrame::default();
    let one = adts(1, 4, 1, &[block(false)], false);
    let three = adts(1, 4, 1, &[block(false), block(false), block(false)], false);
    // the first frame, then a frame that needs a longer output
    for au in [&one, &three] {
        let pressure = budget.reserve(budget.available()).unwrap();
        assert!(matches!(d.decode(au, &mut f), Err(DecodeError::Budget(_))));
        assert_eq!(f.samples_per_channel, 0);
        drop(pressure);
        d.decode(au, &mut f).unwrap();
        assert!(f.planes[0].iter().all(|&s| s == 0.0));
    }
    assert_eq!(f.samples_per_channel, 3 * 1024);
}

/// A long-window channel stream of four noise (PNS) bands: audible output that depends on
/// the decoder's history (overlap and the PNS seed) without spectral data.
fn noise_ics(w: &mut Bw) {
    w.put(100, 8); // global_gain
    w.put(0, 1); // reserved
    w.put(0, 2); // ONLY_LONG
    w.put(0, 1); // sine
    w.put(4, 6); // max_sfb
    w.put(0, 1); // predictor_data_present
    w.put(13, 4); // NOISE_HCB
    w.put(4, 5); // for all four bands
    w.put(256, 9); // first noise energy: global_gain - 90
    w.put(0, 3); // three scalefactor codes of delta 0
    w.put(0, 3); // pulse, tns, gain control
}

/// A channel pair with a common long window of four bands: noise on the left, and on the
/// right `right_book` (noise or in-phase intensity) for all four.
fn common_window_pair(ms_mask_present: u32, right_book: u32) -> Vec<u8> {
    let mut w = Bw::new();
    w.put(1, 3); // ID_CPE
    w.put(0, 4);
    w.put(1, 1); // common_window
    w.put(0, 1 + 2 + 1); // reserved, ONLY_LONG, sine
    w.put(4, 6); // max_sfb
    w.put(0, 1); // predictor_data_present
    w.put(ms_mask_present, 2);
    for book in [13, right_book] {
        w.put(100, 8); // global_gain
        w.put(book, 4);
        w.put(4, 5); // for all four bands
        if book == 13 {
            w.put(256, 9); // first noise energy: global_gain - 90
            w.put(0, 3); // three scalefactor codes of delta 0
        } else {
            w.put(0, 4); // four intensity positions of delta 0
        }
        w.put(0, 3); // pulse, tns, gain control
    }
    w.put(7, 3);
    w.bytes()
}

fn decode_pair(block: Vec<u8>) -> AudioFrame {
    let mut decoder = Decoder::new();
    let mut frame = AudioFrame::default();
    decoder
        .decode(&adts(1, 4, 2, &[block], false), &mut frame)
        .unwrap();
    assert!(frame.planes[0].iter().any(|&s| s != 0.0));
    frame
}

#[test]
fn noise_in_both_channels_is_correlated_where_mid_side_is_flagged() {
    let independent = decode_pair(common_window_pair(0, 13));
    assert_ne!(independent.planes[0], independent.planes[1]);
    let correlated = decode_pair(common_window_pair(2, 13));
    assert_eq!(correlated.planes[0], correlated.planes[1]);
}

#[test]
fn a_whole_element_mid_side_flag_does_not_invert_intensity() {
    for ms_mask_present in [0, 2] {
        let frame = decode_pair(common_window_pair(ms_mask_present, 15));
        assert_eq!(frame.planes[0], frame.planes[1]);
    }
}

fn program_config(w: &mut Bw, groups: [&[(bool, u32)]; 3], comment: &[u8]) {
    w.put(0, 4); // element_instance_tag
    w.put(1, 2); // object_type: LC
    w.put(4, 4); // sampling_frequency_index
    for group in groups {
        w.put(group.len() as u32, 4);
    }
    w.put(0, 2 + 3 + 4); // LFE, data and coupling elements
    w.put(0, 3); // no mixdowns
    for &(pair, tag) in groups.into_iter().flatten() {
        w.put(u32::from(pair), 1);
        w.put(tag, 4);
    }
    w.align();
    w.put(comment.len() as u32, 8);
    for &byte in comment {
        w.put(u32::from(byte), 8);
    }
}

/// A raw data block: optionally a PCE of one front element, then that element (an SCE or a
/// CPE) of noise, optionally an SBR fill element after it, then END.
fn noise_block(pce: bool, cpe: bool, sbr: bool) -> Vec<u8> {
    let mut w = Bw::new();
    if pce {
        w.put(5, 3); // ID_PCE
        program_config(&mut w, [&[(cpe, 0)], &[], &[]], &[]);
    }
    if cpe {
        w.put(1, 3);
        w.put(0, 4);
        w.put(0, 1); // common_window 0
        noise_ics(&mut w);
        noise_ics(&mut w);
    } else {
        w.put(0, 3);
        w.put(0, 4);
        noise_ics(&mut w);
    }
    if sbr {
        w.put(6, 3); // ID_FIL
        w.put(4, 4); // four bytes
        w.put(13, 4); // EXT_SBR_DATA
        w.put(0, 28);
    }
    w.put(7, 3);
    w.bytes()
}

/// Decode `units`; the access unit at `refused` is decoded with the pool exhausted and must
/// be refused. Returns every other access unit's output, in order.
fn decode_refusing(units: &[Vec<u8>], refused: Option<usize>) -> Vec<Vec<Vec<f32>>> {
    decode_refusing_with(units, refused, 0, Policy::Specification)
}

/// [`decode_refusing`], with `spare` bytes of the pool left free for the refused one.
fn decode_refusing_with(
    units: &[Vec<u8>],
    refused: Option<usize>,
    spare: usize,
    policy: Policy,
) -> Vec<Vec<Vec<f32>>> {
    let budget = Budget::new(8 << 20).unwrap();
    let mut d = Decoder::new_in(&budget).with_policy(policy);
    let mut f = AudioFrame::default();
    let mut outputs = Vec::new();
    for (i, au) in units.iter().enumerate() {
        if refused == Some(i) {
            let pressure = budget.reserve(budget.available() - spare).unwrap();
            let r = d.decode(au, &mut f);
            assert!(matches!(r, Err(DecodeError::Budget(_))), "{r:?}");
            assert_eq!(f.samples_per_channel, 0);
            drop(pressure);
        } else {
            d.decode(au, &mut f).unwrap();
            outputs.push(f.planes.clone());
        }
    }
    outputs
}

/// After a refused in-band reconfiguration the decoder continues exactly as if the refused
/// access unit had never arrived.
fn a_refusal_is_as_if_the_access_unit_never_arrived(units: &[Vec<u8>], refused: usize) {
    a_refusal_with_spare_is_as_if_the_access_unit_never_arrived(units, refused, 0);
}

fn a_refusal_with_spare_is_as_if_the_access_unit_never_arrived(
    units: &[Vec<u8>],
    refused: usize,
    spare: usize,
) {
    let mut without = units.to_vec();
    without.remove(refused);
    let expected = decode_refusing(&without, None);
    assert!(expected.iter().flatten().flatten().any(|&s| s != 0.0));
    assert_eq!(
        decode_refusing_with(units, Some(refused), spare, Policy::Specification),
        expected
    );
}

#[test]
fn a_refused_pce_switch_leaves_the_decoder_as_it_was() {
    let mono = adts(1, 4, 0, &[noise_block(true, false, false)], false);
    let stereo = adts(1, 4, 0, &[noise_block(true, true, false)], false);
    let units = [&mono, &mono, &stereo, &mono, &stereo, &stereo, &mono].map(Vec::clone);
    a_refusal_is_as_if_the_access_unit_never_arrived(&units, 2);
}

#[test]
fn a_refused_sbr_start_leaves_the_decoder_as_it_was() {
    let plain = adts(1, 4, 1, &[noise_block(false, false, false)], false);
    let sbr = adts(1, 4, 1, &[noise_block(false, false, true)], false);
    let units = [&plain, &plain, &sbr, &plain, &plain].map(Vec::clone);
    a_refusal_is_as_if_the_access_unit_never_arrived(&units, 2);
}

/// A refusal after an earlier raw data block of the same frame was decoded cannot undo
/// that block, but the decoder stays consistent: the configuration is the old one, and the
/// following access units decode.
#[test]
fn a_refusal_after_a_decoded_block_leaves_a_consistent_decoder() {
    let budget = Budget::new(8 << 20).unwrap();
    let mut d = Decoder::new_in(&budget);
    let mut f = AudioFrame::default();
    let mono = || noise_block(true, false, false);
    d.decode(&adts(1, 4, 0, &[mono(), mono()], false), &mut f)
        .unwrap();
    let switch = adts(1, 4, 0, &[mono(), noise_block(true, true, false)], false);
    let pressure = budget.reserve(budget.available()).unwrap();
    let r = d.decode(&switch, &mut f);
    assert!(matches!(r, Err(DecodeError::Budget(_))), "{r:?}");
    drop(pressure);
    for (block, channels) in [
        (mono(), 1),
        (noise_block(true, true, false), 2),
        (mono(), 1),
    ] {
        d.decode(&adts(1, 4, 0, &[block], false), &mut f).unwrap();
        assert_eq!(f.planes.len(), channels);
        assert_eq!(f.samples_per_channel, 1024);
        assert!(f.planes.iter().flatten().all(|s| s.is_finite()));
    }
}

#[test]
fn a_refused_cpe_in_a_mono_stream_leaves_the_decoder_as_it_was() {
    use triergon_codec_aac::compat::ffmpeg::Policy;

    let mono = adts(1, 4, 1, &[noise_block(false, false, false)], false);
    let cpe = adts(1, 4, 1, &[noise_block(false, true, false)], false);
    let units = [&mono, &mono, &cpe, &mono, &mono].map(Vec::clone);
    let expected = decode_refusing_with(&[&mono; 4].map(Vec::clone), None, 0, Policy::Reference);
    assert!(
        expected
            .iter()
            .flatten()
            .flatten()
            .any(|&sample| sample != 0.0)
    );
    assert_eq!(
        decode_refusing_with(&units, Some(2), 0, Policy::Reference),
        expected
    );
}

#[test]
fn stereo_element_in_mono_adts_requires_compatibility_policy() {
    use triergon_codec_aac::compat::ffmpeg::Policy;

    let cpe = adts(1, 4, 1, &[noise_block(false, true, false)], false);
    let mut out = AudioFrame::default();
    assert_eq!(
        Decoder::new().decode(&cpe, &mut out),
        Err(DecodeError::Invalid("element not in channel configuration"))
    );
    Decoder::new()
        .with_policy(Policy::Reference)
        .decode(&cpe, &mut out)
        .unwrap();
    assert_eq!(out.layout.channels(), 2);
    assert_eq!(out.samples_per_channel, 1024);
}

#[test]
fn a_refused_ps_start_leaves_the_decoder_as_it_was() {
    // SBR on a mono stream's first frame starts PS, which makes the output stereo. Spare
    // the pool what a plain first frame needs, so that the refusal is the start's.
    let plain = adts(1, 4, 1, &[noise_block(false, false, false)], false);
    let sbr = adts(1, 4, 1, &[noise_block(false, false, true)], false);
    let budget = Budget::new(8 << 20).unwrap();
    let idle = budget.used();
    Decoder::new_in(&budget)
        .decode(&plain, &mut AudioFrame::default())
        .unwrap();
    let first = budget.peak() - idle;
    let units = [&sbr, &plain, &plain].map(Vec::clone);
    a_refusal_with_spare_is_as_if_the_access_unit_never_arrived(&units, 0, first);
}

#[test]
fn an_sbr_payload_that_does_not_parse_leaves_the_frame_without_sbr_data() {
    // harness/codecs/aac/ps/open/ps-open-sbr-truncated.adts: one frame's SBR payload is
    // cut to its first 30 bits; the frame still decodes, as one without SBR data
    let stream = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../harness/codecs/aac/ps/open/ps-open-sbr-truncated.adts"
    ))
    .unwrap();
    let mut decoder = Decoder::new();
    let mut frame = AudioFrame::default();
    let (mut at, mut samples) = (0, 0);
    let mut report = Concealment::default();
    while let Some((offset, header)) = triergon_codec_aac::adts::find_frame(&stream, at) {
        let end = offset + header.frame_length;
        let decoded = AudioDecoder::decode(&mut decoder, &stream[offset..end], &mut frame).unwrap();
        report.insert(decoded.concealment);
        samples += frame.samples_per_channel;
        at = end;
    }
    assert_eq!(samples, 4 * 2048);
    assert!(report.contains(Concealment::EXTENSION_SKIPPED));
}

#[test]
fn an_access_unit_reports_a_missing_configured_element_in_any_raw_block() {
    let mut decoder = Decoder::new();
    let mut frame = AudioFrame::default();
    let good = block(true);
    let damaged = adts(1, 3, 2, &[good.clone(), vec![0xe0], good], false);
    let report = AudioDecoder::decode(&mut decoder, &damaged, &mut frame).unwrap();
    assert!(report.concealment.contains(Concealment::DATA_MISSING));
    assert_eq!(frame.samples_per_channel, 3 * 1024);
    assert!(
        frame
            .planes
            .iter()
            .all(|plane| plane[1024..2048].iter().all(|&s| s == 0.0))
    );
}

#[test]
fn reports_missing_sbr_and_invalid_stereo_parameters() {
    for (stream, expected) in [
        (
            &include_bytes!("../../../harness/codecs/aac/ps/open/ps-open-sbr-after-missing.adts")[..],
            Concealment::EXTENSION_MISSING,
        ),
        (
            &include_bytes!("../../../harness/codecs/aac/ps/open/ps-open-noext-after-error.adts")[..],
            Concealment::STEREO_FALLBACK,
        ),
    ] {
        let mut decoder = Decoder::new();
        let mut frame = AudioFrame::default();
        let mut at = 0;
        let mut report = Concealment::default();
        while let Some((offset, header)) = triergon_codec_aac::adts::find_frame(stream, at) {
            at = offset + header.frame_length;
            let decoded =
                AudioDecoder::decode(&mut decoder, &stream[offset..at], &mut frame).unwrap();
            report.insert(decoded.concealment);
        }
        assert!(report.contains(expected), "{report:?}");
    }
}
