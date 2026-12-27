#![forbid(unsafe_code)]
//! The FFmpeg-compatible text receivers: `compat::document` and `compat::ass`.
//! Their parity with the reference is the `subtitle-text` feature's; these
//! tests cover the rules they document and their resource behaviour.

use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Bytes, Error, TimeBase, WorkBudget};
use triergon_subtitles::compat::{ass, document};

type Folded = (i64, i64, Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>);

fn read(source: &[u8], syntax: document::Syntax, quantum: u64) -> Vec<Folded> {
    read_with_width(source, syntax, quantum, None)
}

fn read_with_width(
    source: &[u8],
    syntax: document::Syntax,
    quantum: u64,
    width: Option<document::TimestampFieldWidth>,
) -> Vec<Folded> {
    let pool = Budget::new(1 << 20).unwrap();
    let baseline = pool.used();
    let bytes = Bytes::copy_from_slice(&pool, source).unwrap();
    let limits = document::Limits::default();
    let mut reader = match width {
        Some(width) => {
            document::Reader::with_timestamp_field_width(&pool, bytes, syntax, limits, width)
        }
        None => document::Reader::new(&pool, bytes, syntax, limits),
    }
    .unwrap();
    let cancel = AtomicBool::new(false);
    let mut cues = Vec::new();
    for _ in 0..1_000_000 {
        match reader.poll(&mut WorkBudget::new(quantum), &cancel).unwrap() {
            document::Status::Yield => {}
            document::Status::Ready(cue) => {
                let owned = |field: &Option<Bytes>| field.as_ref().map(|b| b.as_ref().to_vec());
                cues.push((
                    cue.start_ms,
                    cue.duration_ms,
                    cue.text.as_ref().to_vec(),
                    owned(&cue.identifier),
                    owned(&cue.settings),
                ));
            }
            document::Status::End => {
                drop(reader);
                assert_eq!(pool.used(), baseline);
                return cues;
            }
        }
    }
    panic!("the reader did not finish")
}

fn cue(start: i64, duration: i64, text: &str) -> Folded {
    (start, duration, text.as_bytes().to_vec(), None, None)
}

#[test]
fn subrip_cues_follow_the_demuxer() {
    let source = concat!(
        "garbage\n",
        "2\n00:00:05,000 --> 00:00:04,000\nlate\n\n\nstill late\n",
        "1\n0:0:1,5 --> 0:0:2,25 X1:1\n-3\n3a\n",
        "00:00:09,000 --> 00:00:10,000\n42\n",
        "00:00:09,000 --> 00:00:09,500\n7\n",
    );
    let expected = vec![
        // `3a` before the next timing line is that cue's number.
        cue(1005, 1020, "-3"),
        // Ends before it starts, so it lasts until the next cue.
        cue(5000, 4000, "late\nstill late"),
        // The cue at 9 s whose only line is the number `42` has no text; the
        // last cue's `7` is followed by no timing line.
        cue(9000, 500, "7"),
    ];
    for quantum in [1, 2, 7, 4096] {
        assert_eq!(
            read(source.as_bytes(), document::Syntax::SubRip, quantum),
            expected
        );
    }
}

#[test]
fn subrip_durations_are_32_bit_and_nul_ends_the_document() {
    let source =
        b"1\n00:00:00,000 --> 999:00:00,000\nA\n\n2\n00:00:03,000 --> 00:00:04,000\nB\0C\n";
    assert_eq!(
        read(source, document::Syntax::SubRip, 7),
        [cue(0, -698_567_296, "A")]
    );
}

#[test]
fn subrip_keeps_the_refused_line_without_scanning_it_again() {
    let first = b"00:00:01,000 --> 00:00:02,000\r\nA\r\n2\r\n";
    let second = b"00:00:02,000 --> 00:00:03,000\r\n";
    let tail = b"B\r\n";
    let document = [first.as_slice(), second.as_slice(), tail.as_slice()].concat();
    let pool = Budget::new(1 << 20).unwrap();
    let raw = Bytes::copy_from_slice(&pool, &document).unwrap();
    let mut reader = document::Reader::new(
        &pool,
        raw,
        document::Syntax::SubRip,
        document::Limits::default(),
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    assert!(matches!(
        reader.poll(&mut WorkBudget::new((first.len() - 3) as u64), &cancel),
        Ok(document::Status::Yield)
    ));
    let hold = pool.reserve(pool.available()).unwrap();
    let mut work = WorkBudget::new((second.len() - 1) as u64);
    assert!(matches!(
        reader.poll(&mut work, &cancel),
        Err(Error::Backpressure { .. })
    ));
    assert_eq!(work.remaining(), 0);
    drop(hold);

    // B, CR, four sort/scan units for two cues, and one publication unit each.
    let mut work = WorkBudget::new(8);
    for (start, text) in [(1000, b"A"), (2000, b"B")] {
        let document::Status::Ready(cue) = reader.poll(&mut work, &cancel).unwrap() else {
            panic!("missing cue after retry");
        };
        assert_eq!((cue.start_ms, cue.duration_ms), (start, 1000));
        assert_eq!(cue.text.as_ref(), text);
    }
    assert_eq!(work.remaining(), 0);
    assert!(matches!(
        reader.poll(&mut work, &cancel),
        Ok(document::Status::End)
    ));
}

#[test]
fn document_timestamp_width_selects_the_decimal_bounds() {
    let cases: [(&[u8], document::Syntax, i64); 2] = [
        (
            b"1\n00:00:4294967297,000 --> 00:00:4294967298,000\nA\n",
            document::Syntax::SubRip,
            i64::from(i32::MAX) * 1000,
        ),
        (
            b"WEBVTT\n\n00:4294967297.000 --> 00:4294967298.000\nA\n\n",
            document::Syntax::WebVtt,
            -1000,
        ),
    ];
    for (source, syntax, narrow_start) in cases {
        assert_eq!(read(source, syntax, 1), [cue(narrow_start, 0, "A")]);
        assert_eq!(
            read_with_width(
                source,
                syntax,
                1,
                Some(document::TimestampFieldWidth::Bits64)
            ),
            [cue(1000, 1000, "A")],
        );
    }
}

#[test]
fn a_webvtt_time_has_hours_only_with_a_second_colon() {
    for (time, milliseconds) in [
        ("02:03.004", 123_004),
        ("01:02:03.004", 3_723_004),
        ("123:02:03.004", 442_923_004),
    ] {
        let source = format!("WEBVTT\n\n{time} --> {time}\nA\n\n");
        assert_eq!(
            read(source.as_bytes(), document::Syntax::WebVtt, 1),
            [cue(milliseconds, 0, "A")],
            "{time}"
        );
    }
    for time in [
        "03.004",
        "02:03",
        "01:02:03",
        "01:02:.004",
        "01:02:03:04.005",
    ] {
        for timing in [
            format!("{time} --> 200:00:00.000"),
            format!("00:01.000 --> {time}"),
        ] {
            let source = format!("WEBVTT\n\n{timing}\nA\n\n");
            let cues = read(source.as_bytes(), document::Syntax::WebVtt, 1);
            assert!(cues.is_empty(), "{timing}: {cues:?}");
        }
    }
}

#[test]
fn wide_webvtt_unsigned_overflow_precedes_negation() {
    for (field, start) in [
        ("-18446744073709551615", 1000),
        ("-18446744073709551616", -1000),
    ] {
        let source = format!("WEBVTT\n\n00:{field}.000 --> 00:03.000\nA\n\n");
        assert_eq!(
            read_with_width(
                source.as_bytes(),
                document::Syntax::WebVtt,
                1,
                Some(document::TimestampFieldWidth::Bits64)
            ),
            [cue(start, 3000 - start, "A")],
        );
    }
}

#[test]
fn utf16_subrip_keeps_the_selected_signed_minimum() {
    let source = "1\n00:00:-9223372036854775809,000 --> 00:00:01,000\nA\n";
    let mut utf16 = vec![0xff, 0xfe];
    utf16.extend(source.encode_utf16().flat_map(u16::to_le_bytes));
    assert_eq!(
        read_with_width(
            &utf16,
            document::Syntax::SubRip,
            2,
            Some(document::TimestampFieldWidth::Bits64)
        ),
        [cue(0, 1000, "A")],
    );
}

#[test]
fn utf16_subrip_keeps_one_byte_of_a_looked_at_character() {
    let text = "1\r\n00:00:01,000 --> 00:00:02,000\r\n\u{c5}x\r\n\u{c6}y\n\u{c7}z\n\n";
    let mut source = vec![0xfe, 0xff];
    for unit in text.encode_utf16() {
        source.extend_from_slice(&unit.to_be_bytes());
    }
    let cues = read(&source, document::Syntax::SubRip, 3);
    assert_eq!(cues.len(), 1);
    assert_eq!(cues[0].2, b"\xc3\x85x\n\xc3\x86y\n\xc3z");
}

#[test]
fn webvtt_blocks_follow_the_demuxer() {
    let source = concat!(
        "WEBVTT\n\n",
        "NOTE skipped\n\n",
        "id\n00:05.000 --> 00:04.000 align:start\nA\rB\r\n\n",
        "00:01.000-->00:02.000x  s t\n\n",
        "\r\rlast\n00:09.000 --> 00:10.000\nC\0ignored\n\n",
        "00:11.000 --> 00:12.000\nlost\n\n",
    );
    let expected = vec![
        (1000, 1000, Vec::new(), None, Some(b"s t".to_vec())),
        (
            5000,
            4000,
            b"A\rB".to_vec(),
            Some(b"id".to_vec()),
            Some(b"align:start".to_vec()),
        ),
        (9000, 1000, b"C".to_vec(), Some(b"last".to_vec()), None),
    ];
    for quantum in [1, 2, 7, 4096] {
        assert_eq!(
            read(source.as_bytes(), document::Syntax::WebVtt, quantum),
            expected
        );
    }
}

#[test]
fn a_cue_that_repeats_the_one_before_is_dropped() {
    let long = "x".repeat(300);
    let source = format!(
        "1\n00:00:01,000 --> 00:00:02,000\n{long}\n\n\
         2\n00:00:05,000 --> 00:00:06,000\nB\n\n\
         3\n00:00:01,000 --> 00:00:02,000\n{long}\n\n\
         4\n00:00:07,000 --> 00:00:06,000\nC\n\n\
         5\n00:00:07,000 --> 00:00:06,000\nC\n\n\
         6\n00:00:10,000 --> 00:00:11,000\nA\n\n\
         7\n00:00:10,000 --> 00:00:11,000\nB\n\n\
         8\n00:00:10,000 --> 00:00:11,000\nA\n\n"
    );
    let expected = vec![
        // The third cue, sorted next to the first, repeats it.
        cue(1000, 1000, &long),
        cue(5000, 1000, "B"),
        // Durations are completed first: these two no longer repeat.
        cue(7000, 0, "C"),
        cue(7000, 3000, "C"),
        // Only the cue just before counts.
        cue(10_000, 1000, "A"),
        cue(10_000, 1000, "B"),
        cue(10_000, 1000, "A"),
    ];
    for quantum in [1, 7, 4096] {
        assert_eq!(
            read(source.as_bytes(), document::Syntax::SubRip, quantum),
            expected
        );
    }
    let source = concat!(
        "WEBVTT\n\n",
        "a\n00:01.000 --> 00:02.000 align:start\nA\n\n",
        "b\n00:03.000 --> 00:04.000\nB\n\n",
        "c\n00:01.000 --> 00:02.000\nA\n\n",
    );
    // Identifier and settings do not count.
    let expected = vec![
        (
            1000,
            1000,
            b"A".to_vec(),
            Some(b"a".to_vec()),
            Some(b"align:start".to_vec()),
        ),
        (3000, 1000, b"B".to_vec(), Some(b"b".to_vec()), None),
    ];
    assert_eq!(
        read(source.as_bytes(), document::Syntax::WebVtt, 1),
        expected
    );
}

#[test]
fn a_subrip_document_without_cues_needs_no_output_storage() {
    let pool = Budget::new(1 << 20).unwrap();
    let content = Bytes::copy_from_slice(&pool, b"ignored preamble").unwrap();
    let mut reader = document::Reader::new(
        &pool,
        content,
        document::Syntax::SubRip,
        document::Limits::default(),
    )
    .unwrap();
    let hold = pool.reserve(pool.available()).unwrap();
    assert!(matches!(
        reader.poll(&mut WorkBudget::new(24), &AtomicBool::new(false)),
        Ok(document::Status::End)
    ));
    drop(hold);
}

#[test]
fn a_webvtt_line_break_run_costs_the_same_across_work_slices() {
    let pool = Budget::new(1 << 20).unwrap();
    let bytes =
        Bytes::copy_from_slice(&pool, b"WEBVTT\r\n\r\n00:01.000 --> 00:02.000\r\nA\r\n\r\n")
            .unwrap();
    let decode = |quantum| {
        let mut reader = document::Reader::new(
            &pool,
            bytes.clone(),
            document::Syntax::WebVtt,
            document::Limits::default(),
        )
        .unwrap();
        let cancel = AtomicBool::new(false);
        let mut spent = 0;
        let mut ready = 0;
        for _ in 0..256 {
            let mut work = WorkBudget::new(quantum);
            let status = reader.poll(&mut work, &cancel).unwrap();
            spent += work.spent();
            match status {
                document::Status::Ready(cue) => {
                    assert_eq!(cue.text.as_ref(), b"A");
                    ready += 1;
                }
                document::Status::Yield => {}
                document::Status::End => {
                    assert_eq!(ready, 1);
                    return spent;
                }
            }
        }
        panic!("WebVTT reader did not finish");
    };
    assert_eq!(decode(1), decode(1024));
}

#[test]
fn reader_limits_cancellation_and_zero_work() {
    let pool = Budget::new(1 << 20).unwrap();
    let source =
        Bytes::copy_from_slice(&pool, b"WEBVTT\n\n00:01.000 --> 00:02.000\nA\n\n").unwrap();
    let small = document::Limits {
        max_document_bytes: 4,
        ..document::Limits::default()
    };
    assert!(matches!(
        document::Reader::new(&pool, source.clone(), document::Syntax::WebVtt, small),
        Err(Error::Limit { .. })
    ));
    let none = document::Limits {
        max_cues: 0,
        ..document::Limits::default()
    };
    let mut reader =
        document::Reader::new(&pool, source.clone(), document::Syntax::WebVtt, none).unwrap();
    let cancel = AtomicBool::new(false);
    assert!(matches!(
        reader.poll(&mut WorkBudget::new(1 << 20), &cancel),
        Err(Error::Policy("document cue count"))
    ));
    let mut reader = document::Reader::new(
        &pool,
        source,
        document::Syntax::WebVtt,
        document::Limits::default(),
    )
    .unwrap();
    let mut work = WorkBudget::new(0);
    assert!(matches!(
        reader.poll(&mut work, &cancel).unwrap(),
        document::Status::Yield
    ));
    assert!(matches!(
        reader.poll(&mut WorkBudget::new(1 << 20), &AtomicBool::new(true)),
        Err(Error::Cancelled)
    ));
    assert!(matches!(
        reader.poll(&mut WorkBudget::new(1 << 20), &cancel).unwrap(),
        document::Status::Ready(_)
    ));
}

#[test]
fn utf16_subrip_retries_conversion_work_after_pool_refusal() {
    let text = "11:00:01,000 --> 11:00:02,000\nSub";
    for converted in [0, text.len() - 1] {
        let pool = Budget::new(1 << 20).unwrap();
        let raw: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        let raw = Bytes::copy_from_slice(&pool, &raw).unwrap();
        let mut reader = document::Reader::new(
            &pool,
            raw,
            document::Syntax::SubRip,
            document::Limits::default(),
        )
        .unwrap();
        let cancel = AtomicBool::new(false);
        assert!(matches!(
            reader.poll(&mut WorkBudget::new(converted as u64), &cancel),
            Ok(document::Status::Yield)
        ));
        let hold = pool.reserve(pool.available()).unwrap();
        let mut refused = WorkBudget::new(1);
        assert!(matches!(
            reader.poll(&mut refused, &cancel),
            Err(Error::Backpressure { .. })
        ));
        assert_eq!(refused.spent(), 0, "conversion retry at {converted}");
        drop(hold);
        let mut work = WorkBudget::new(256);
        let document::Status::Ready(cue) = reader.poll(&mut work, &cancel).unwrap() else {
            panic!("missing cue after conversion retry at {converted}");
        };
        assert_eq!(cue.start_ms, 39_601_000, "conversion retry at {converted}");
        assert_eq!(cue.duration_ms, 1000);
        assert_eq!(cue.text.as_ref(), b"Sub");
        assert!(matches!(
            reader.poll(&mut work, &cancel),
            Ok(document::Status::End)
        ));
    }
}

#[test]
fn webvtt_retries_a_cue_when_its_entry_cannot_be_allocated() {
    let pool = Budget::new(1 << 20).unwrap();
    let source = b"WEBVTT\n\n00:01.000 --> 00:02.000\nA\n\n00:02.000 --> 00:03.000\nB";
    let source = Bytes::copy_from_slice(&pool, source).unwrap();
    let mut reader = document::Reader::new(
        &pool,
        source,
        document::Syntax::WebVtt,
        document::Limits::default(),
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    let hold = pool.reserve(pool.available()).unwrap();
    assert!(matches!(
        reader.poll(&mut WorkBudget::new(256), &cancel),
        Err(Error::Backpressure { .. })
    ));
    drop(hold);
    let mut work = WorkBudget::new(256);
    for (start, text) in [(1000, b"A"), (2000, b"B")] {
        let document::Status::Ready(cue) = reader.poll(&mut work, &cancel).unwrap() else {
            panic!("missing cue after retry");
        };
        assert_eq!(cue.start_ms, start);
        assert_eq!(cue.duration_ms, 1000);
        assert_eq!(cue.text.as_ref(), text);
    }
    assert!(matches!(
        reader.poll(&mut work, &cancel),
        Ok(document::Status::End)
    ));
}

#[test]
fn subrip_retries_the_final_text_freeze() {
    let pool = Budget::new(1 << 20).unwrap();
    let raw = b"1\n00:00:01,000 --> 00:00:02,000\nA\n00:00:02,000 --> 00:00:03,000\n\0";
    let bytes = Bytes::copy_from_slice(&pool, raw).unwrap();
    let mut reader = document::Reader::new(
        &pool,
        bytes,
        document::Syntax::SubRip,
        document::Limits::default(),
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    let mut work = WorkBudget::new(raw.len() as u64 - 1);
    assert!(matches!(
        reader.poll(&mut work, &cancel),
        Ok(document::Status::Yield)
    ));
    let hold = pool.reserve(pool.available()).unwrap();
    assert!(matches!(
        reader.poll(&mut WorkBudget::new(1), &cancel),
        Err(Error::Backpressure { .. })
    ));
    drop(hold);
    let mut work = WorkBudget::new(16);
    let document::Status::Ready(cue) = reader.poll(&mut work, &cancel).unwrap() else {
        panic!("missing cue after retry");
    };
    assert_eq!(cue.start_ms, 1000);
    assert_eq!(cue.duration_ms, 1000);
    assert_eq!(cue.text.as_ref(), b"A");
    assert!(matches!(
        reader.poll(&mut work, &cancel),
        Ok(document::Status::End)
    ));
}

fn decode(decoder: &mut ass::Decoder, packet: &[u8], pool: &Budget) -> Option<ass::Subtitle> {
    let packet = Bytes::copy_from_slice(pool, packet).unwrap();
    let clock = ass::Clock {
        pts: Some(1000),
        dts: None,
        duration: Some(2001),
    };
    decoder.provide(&packet, clock).unwrap();
    let cancel = AtomicBool::new(false);
    loop {
        match decoder.poll(&mut WorkBudget::new(3), &cancel).unwrap() {
            ass::Status::Yield => {}
            ass::Status::Ready(subtitle) => return subtitle,
            ass::Status::NeedInput => panic!("no packet"),
        }
    }
}

#[test]
fn ass_packets_decode_as_the_decode_call_returns_them() {
    let pool = Budget::new(1 << 20).unwrap();
    let options = ass::Options {
        packet_timebase: Some(TimeBase::new(1, 10_000).unwrap()),
    };
    let header = Bytes::copy_from_slice(&pool, b"[Script Info]").unwrap();
    let mut decoder =
        ass::Decoder::new(&pool, Some(&header), None, options, ass::Limits::default()).unwrap();
    assert_eq!(decoder.header(), b"[Script Info]");
    assert!(decode(&mut decoder, b"", &pool).is_none());
    let subtitle = decode(&mut decoder, b"0,0,Default,,0,0,0,,A\0\xff", &pool).unwrap();
    assert_eq!(subtitle.ass.as_ref(), b"0,0,Default,,0,0,0,,A");
    assert_eq!(subtitle.pts_microseconds, Some(100_000));
    assert_eq!(
        (subtitle.start_display_ms, subtitle.end_display_ms),
        (0, 200)
    );
    for refused in [
        &b"\xc0\x80"[..],
        b"\xed\xa0\x80",
        b"\xef\xbf\xbe",
        b"\xe6\xb0",
    ] {
        assert!(
            decode(&mut decoder, refused, &pool).is_none(),
            "{refused:?}"
        );
    }
    assert!(decode(&mut decoder, b"\xef\xbf\xbf", &pool).is_some());
}

#[test]
fn ass_charset_labels_open_and_convert_as_the_receiver_does() {
    let pool = Budget::new(1 << 20).unwrap();
    let unknown = Bytes::copy_from_slice(&pool, b"x-unknown").unwrap();
    assert!(matches!(
        ass::Decoder::new(
            &pool,
            None,
            Some(&unknown),
            ass::Options::default(),
            ass::Limits::default()
        ),
        Err(Error::Unsupported(_))
    ));
    let big5 = Bytes::copy_from_slice(&pool, b"big5").unwrap();
    let mut decoder = ass::Decoder::new(
        &pool,
        None,
        Some(&big5),
        ass::Options::default(),
        ass::Limits::default(),
    )
    .unwrap();
    let subtitle = decode(&mut decoder, b"\xa4\xa4", &pool).unwrap();
    assert_eq!(subtitle.ass.as_ref(), "\u{4e2d}".as_bytes());
    assert_eq!(subtitle.pts_microseconds, None);
    // An invalid trail byte refuses the conversion.
    assert!(decode(&mut decoder, b"\xa4\x00", &pool).is_none());
}

#[test]
fn ass_checks_the_header_and_unconverted_packet_limits() {
    let pool = Budget::new(1 << 20).unwrap();
    let other = Budget::new(1 << 20).unwrap();
    let limits = ass::Limits {
        max_config_bytes: 1,
        max_label_bytes: 3,
        max_input_bytes: 3,
        max_decoded_bytes: 2,
        ..ass::Limits::default()
    };
    let options = ass::Options::default();
    let owned = |bytes| Bytes::copy_from_slice(&pool, bytes).unwrap();
    let foreign = Bytes::copy_from_slice(&other, b"a").unwrap();
    assert!(matches!(
        ass::Decoder::new(&pool, Some(&foreign), None, options, limits),
        Err(Error::ForeignPool)
    ));
    assert!(matches!(
        ass::Decoder::new(&pool, Some(&owned(b"ab")), None, options, limits),
        Err(Error::Limit {
            requested: 2,
            maximum: 1
        })
    ));
    assert!(matches!(
        ass::Decoder::new(&pool, None, Some(&owned(b"big5")), options, limits),
        Err(Error::Limit {
            requested: 4,
            maximum: 3
        })
    ));
    let mut decoder = ass::Decoder::new(&pool, None, None, options, limits).unwrap();
    let clock = ass::Clock::default();
    assert_eq!(decoder.provide(&foreign, clock), Err(Error::ForeignPool));
    assert_eq!(
        decoder.provide(&owned(b"abcd"), clock),
        Err(Error::Limit {
            requested: 4,
            maximum: 3
        })
    );
    decoder.provide(&owned(b"abc"), clock).unwrap();
    assert!(matches!(
        decoder.poll(&mut WorkBudget::new(16), &AtomicBool::new(false)),
        Err(Error::Limit {
            requested: 3,
            maximum: 2
        })
    ));
    assert_eq!(
        decode(&mut decoder, b"ab", &pool).unwrap().ass.as_ref(),
        b"ab"
    );
}

#[test]
fn an_ass_conversion_beyond_its_limits_is_an_error_not_a_refusal() {
    let pool = Budget::new(1 << 20).unwrap();
    let label = Bytes::copy_from_slice(&pool, b"windows-1252").unwrap();
    let limits = ass::Limits {
        max_decoded_bytes: 4,
        ..ass::Limits::default()
    };
    let mut decoder =
        ass::Decoder::new(&pool, None, Some(&label), ass::Options::default(), limits).unwrap();
    let cancel = AtomicBool::new(false);
    // Three bytes of two UTF-8 bytes each are six decoded bytes.
    let packet = Bytes::copy_from_slice(&pool, b"\xe9\xe9\xe9").unwrap();
    decoder.provide(&packet, ass::Clock::default()).unwrap();
    let error = loop {
        match decoder.poll(&mut WorkBudget::new(1), &cancel) {
            Ok(ass::Status::Yield) => {}
            Ok(status) => panic!("{status:?}"),
            Err(error) => break error,
        }
    };
    assert!(
        matches!(
            error,
            Error::Limit {
                requested: 6,
                maximum: 4
            }
        ),
        "{error:?}"
    );
    // A byte windows-1252 leaves undefined is still a refusal.
    assert!(decode(&mut decoder, b"\x81", &pool).is_none());
    assert_eq!(
        decode(&mut decoder, b"\xe9", &pool).unwrap().ass.as_ref(),
        "\u{e9}".as_bytes()
    );
}

/// Each cue of a SubRip document converted from `label` as FFmpeg's
/// `sub_charenc` decoder option converts it, `None` where the conversion is
/// refused: `compat::document` reads the cues, `CharsetJob` converts each
/// with the repertoire the reference build accepts.
fn recoded(source: &[u8], label: &[u8]) -> Vec<Option<Vec<u8>>> {
    use triergon_subtitles::compat::charset::receiver_charset;
    use triergon_subtitles::text::Limits;
    use triergon_subtitles::text::charset::{CharsetJob, CharsetStatus};
    let pool = Budget::new(1 << 20).unwrap();
    let charset = receiver_charset(label).unwrap();
    let label = Bytes::copy_from_slice(&pool, label).unwrap();
    let cancel = AtomicBool::new(false);
    let document = Bytes::copy_from_slice(&pool, source).unwrap();
    let mut reader = document::Reader::new(
        &pool,
        document,
        document::Syntax::SubRip,
        document::Limits::default(),
    )
    .unwrap();
    let mut texts = Vec::new();
    loop {
        match reader.poll(&mut WorkBudget::new(7), &cancel).unwrap() {
            document::Status::Yield => {}
            document::Status::Ready(cue) => {
                let mut job =
                    CharsetJob::new(&pool, &cue.text, Some(&label), charset, Limits::default())
                        .unwrap();
                texts.push(loop {
                    match job.poll(&mut WorkBudget::new(3), &cancel) {
                        Ok(CharsetStatus::Yield) => {}
                        Ok(CharsetStatus::Ready) => {
                            break Some(job.take_output(&cancel).unwrap().utf8.as_ref().to_vec());
                        }
                        Err(_) => break None,
                    }
                });
            }
            document::Status::End => return texts,
        }
    }
}

#[test]
fn subrip_cues_convert_as_sub_charenc_converts_them() {
    // FFmpeg's subrip decoder with sub_charenc set to the label publishes these
    // texts for the cue `1\r\n00:00:01,000 --> 00:00:02,500\r\nTEXT\r\n`.
    for (label, text, expected) in [
        (&b"gbk"[..], &b"\xd6\xd0\xce\xc4"[..], "中文"),
        (b"big5", b"\xa4\xa4\xa4\xe5", "中文"),
        (b"shift_jis", b"\x93\xfa\x96\x7b", "日本"),
        (b"euc-kr", b"\xc7\xd1\xb1\xdb", "한글"),
        (b"cp932", b"\x81\x60", "～"),
        (b"cp949", b"\x81\x41", "갂"),
        (b"cp950", b"\xa1\x45", "‧"),
    ] {
        let mut source = b"1\r\n00:00:01,000 --> 00:00:02,500\r\n".to_vec();
        source.extend_from_slice(text);
        source.extend_from_slice(b"\r\n");
        assert_eq!(
            recoded(&source, label),
            [Some(expected.as_bytes().to_vec())]
        );
    }
}

#[test]
fn subrip_cues_convert_from_single_byte_charsets_as_sub_charenc_converts_them() {
    // FFmpeg's subrip decoder with sub_charenc: Latin-1 keeps 0x80 to 0x9F as
    // the C1 controls under both labels; Windows-1252 refuses the bytes its
    // table leaves undefined, Windows-1251 its one undefined byte, 0x98.
    let cue = |text: &[u8]| {
        let mut source = b"1\r\n00:00:01,000 --> 00:00:02,500\r\n".to_vec();
        source.extend_from_slice(text);
        source.extend_from_slice(b"\r\n");
        source
    };
    let one = |text: &str| vec![Some(text.as_bytes().to_vec())];
    assert_eq!(
        recoded(&cue(b"\xcf\xf0\xe8\xe2\xe5\xf2"), b"windows-1251"),
        one("Привет")
    );
    assert_eq!(recoded(&cue(b"\x80 \xe9"), b"windows-1252"), one("€ é"));
    for label in [&b"latin1"[..], b"iso-8859-1"] {
        assert_eq!(recoded(&cue(b"\xa0 \xe9"), label), one("\u{a0} é"));
        assert_eq!(recoded(&cue(b"\x80\x9f"), label), one("\u{80}\u{9f}"));
    }
    for undefined in [0x81, 0x8d, 0x8f, 0x90, 0x9d] {
        assert_eq!(recoded(&cue(&[b'A', undefined]), b"windows-1252"), [None]);
    }
    assert_eq!(recoded(&cue(b"\x98"), b"windows-1251"), [None]);
}

#[test]
fn a_cue_the_charset_refuses_leaves_the_others() {
    // FFmpeg publishes the first cue and refuses only the second packet.
    let source =
        b"1\n00:00:00,000 --> 00:00:01,000\nvalid\n\n2\n00:00:02,000 --> 00:00:03,000\n\xd6\n";
    assert_eq!(recoded(source, b"gbk"), [Some(b"valid".to_vec()), None]);
    let source =
        b"1\n00:00:00,000 --> 00:00:01,000\nvalid\n\n2\n00:00:02,000 --> 00:00:03,000\n\x98\n";
    assert_eq!(
        recoded(source, b"windows-1251"),
        [Some(b"valid".to_vec()), None]
    );
}
