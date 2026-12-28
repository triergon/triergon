//! Spec-derived signalling regressions. These tests do not claim codec/AU conformance.
use crate::support::crc;
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, Bytes, Error, SourceId, WorkBudget};
use triergon_mpegts::psi::{
    Descriptor, Descriptors, PatCollector, PatReader, PatSection, PmtReader, Section,
    SectionAssembler, TableStep,
};
use triergon_mpegts::{AssemblyStep, ParseLimits};

const HEVC: [u8; 13] = [
    0xa2, 0x80, 0, 0, 1, 0xda, 0xbc, 0x12, 0x34, 0x56, 0x78, 120, 0x7e,
];

fn descriptor(tag: u8, data: &[u8]) -> Descriptor<'_> {
    // Typed views operate on the declared body; production Descriptors supplies
    // the exact enclosing raw TLV. This helper does not generate parser output.
    Descriptor {
        tag,
        data,
        source: data,
    }
}

#[test]
fn registration_keeps_four_identifier_bytes_and_opaque_additional_identity() {
    let raw = [5, 7, b'H', b'D', b'M', b'V', 0, 0x47, 0xff];
    let original = Descriptors::new(&raw).next().unwrap().unwrap();
    let value = original.registration().unwrap();
    assert_eq!(value.format_identifier, *b"HDMV");
    assert_eq!(value.additional_identification_info, &[0, 0x47, 0xff]);
    assert_eq!(
        value.additional_identification_info.as_ptr(),
        raw[6..].as_ptr()
    );
    assert_eq!(original.source, &raw);
    assert!(descriptor(5, b"abc").registration().is_err());
    assert!(descriptor(0xee, b"HDMV").registration().is_err());
}

#[test]
fn language_entries_keep_order_non_ascii_bytes_and_complete_audio_types() {
    let raw = [
        b'e', b'n', b'g', 0x80, b'f', b'r', b'a', 2, 0xff, 0, 0x47, 0x85,
    ];
    let mut entries = descriptor(10, &raw).languages().unwrap();
    let first = entries.next().unwrap();
    assert_eq!(first.language_code, *b"eng");
    assert_eq!(first.audio_type, 0x80);
    let second = entries.next().unwrap();
    assert_eq!(second.language_code, *b"fra");
    assert_eq!(second.audio_type, 2);
    let last = entries.next().unwrap();
    assert_eq!(last.language_code, [0xff, 0, 0x47]);
    assert_eq!(last.audio_type, 0x85);
    assert_eq!(entries.next(), None);
    assert!(descriptor(10, &raw[..11]).languages().is_err());
    assert_eq!(descriptor(10, &[]).languages().unwrap().next(), None);
}

#[test]
fn avc_fixed_body_retains_compatible_bits_ignores_reserved_bits_and_rejects_length_damage() {
    let raw = [100, 0xa5, 42, 0xbf];
    let view = descriptor(0x28, &raw).avc_video().unwrap();
    assert_eq!(
        descriptor(0x28, &[100, 0xa5, 42, 0xa0])
            .avc_video()
            .unwrap(),
        view
    );
    assert_eq!(view.profile_idc, 100);
    assert_eq!(
        view.constraint_set_flags,
        [true, false, true, false, false, true]
    );
    assert_eq!(view.compatible_flags, 1);
    assert_eq!(view.level_idc, 42);
    assert!(view.still_present);
    assert!(!view.picture_24h);
    assert!(view.frame_packing_sei_not_present);
    assert!(descriptor(0x28, &raw[..3]).avc_video().is_err());
    assert!(
        descriptor(0x28, &[100, 0xa5, 42, 0xbf, 0])
            .avc_video()
            .is_err()
    );
}

#[test]
fn hevc_copied_profile_bits_are_not_misclassified_as_reserved_zero() {
    let view = descriptor(0x38, &HEVC).hevc_video().unwrap();
    assert_eq!(view.profile_space, 2);
    assert!(view.high_tier);
    assert_eq!(view.profile_idc, 2);
    assert_eq!(view.profile_compatibility_indication, 0x8000_0001);
    assert!(view.progressive_source);
    assert!(view.interlaced_source);
    assert!(!view.non_packed_constraint);
    assert!(view.frame_only_constraint);
    assert_eq!(view.copied_44bits, 0x0abc_1234_5678);
    assert_eq!(view.level_idc, 120);
    assert!(view.still_present && view.picture_24h && view.sub_pic_hrd_params_not_present);
    assert_eq!(view.hdr_wcg_idc, 2);
    assert_eq!(view.temporal_ids, None);
}

#[test]
fn hevc_temporal_ids_use_the_high_three_bits_and_do_not_swallow_trailing_bytes() {
    let mut raw = HEVC.to_vec();
    raw[12] |= 0x80;
    raw.extend_from_slice(&[0x3f, 0xbf]);
    assert_eq!(
        descriptor(0x38, &raw).hevc_video().unwrap().temporal_ids,
        Some((1, 5))
    );
    assert!(descriptor(0x38, &raw[..13]).hevc_video().is_err());
    assert!(descriptor(0x38, &raw[..14]).hevc_video().is_err());
    let mut extra = raw.clone();
    extra.push(0);
    assert!(descriptor(0x38, &extra).hevc_video().is_err());
    // Reserved bits are ignored: cleared in the flags byte and below both temporal IDs.
    let mut cleared = raw.clone();
    cleared[12] &= !0x0c;
    cleared[13] &= !0x1f;
    cleared[14] &= !0x1f;
    assert_eq!(
        descriptor(0x38, &cleared).hevc_video().unwrap(),
        descriptor(0x38, &raw).hevc_video().unwrap()
    );
    let mut inverted = raw.clone();
    inverted[13] = 0xdf;
    inverted[14] = 0x3f;
    assert!(descriptor(0x38, &inverted).hevc_video().is_err());
}

#[test]
fn dvb_ac3_optional_fields_and_additional_bytes_need_an_explicit_namespace_call() {
    let raw = [0xf0, 0x81, 8, 3, 0x40, 0xaa, 0];
    let value = descriptor(0x6a, &raw).dvb_ac3().unwrap();
    assert_eq!(value.component_type, Some(0x81));
    assert_eq!(value.bsid, Some(8));
    assert_eq!(value.mainid, Some(3));
    assert_eq!(value.asvc, Some(0x40));
    assert_eq!(value.reserved_flags, 0);
    assert_eq!(value.additional_info, &[0xaa, 0]);
    assert_eq!(value.additional_info.as_ptr(), raw[5..].as_ptr());
    assert!(descriptor(0x6a, &[0xf0, 0x81, 8, 3]).dvb_ac3().is_err());
    assert!(descriptor(0x6a, &[]).dvb_ac3().is_err());
    // An unscoped private tag is retained rather than universally treated as DVB.
    assert!(descriptor(0x6a, &[]).validate_selected_syntax().is_ok());
}

#[test]
fn dvb_eac3_mix_flag_consumes_no_byte_and_three_substreams_keep_their_order() {
    let raw = [0xff, 0x44, 16, 2, 0x80, 0x11, 0x22, 0x33, 0x47];
    let value = descriptor(0x7a, &raw).dvb_eac3().unwrap();
    assert!(value.mix_info_exists);
    assert_eq!(value.component_type, Some(0x44));
    assert_eq!(value.bsid, Some(16));
    assert_eq!(value.mainid, Some(2));
    assert_eq!(value.asvc, Some(0x80));
    assert_eq!(value.substreams, [Some(0x11), Some(0x22), Some(0x33)]);
    assert_eq!(value.additional_info, &[0x47]);
    let mix_only = descriptor(0x7a, &[8]).dvb_eac3().unwrap();
    assert!(mix_only.mix_info_exists);
    assert_eq!(mix_only.substreams, [None; 3]);
    assert!(mix_only.additional_info.is_empty());
    assert!(
        descriptor(0x7a, &[0xff, 0x44, 16, 2, 0x80, 0x11, 0x22])
            .dvb_eac3()
            .is_err()
    );
}

fn map_section(program: &[u8], stream_type: u8, elementary: &[u8], budget: &Budget) -> Section {
    let length = 18 + program.len() + elementary.len();
    let mut source = vec![
        2,
        0xb0 | (length >> 8) as u8,
        length as u8,
        0,
        1,
        0xc1,
        0,
        0,
        0xe1,
        0,
        0xf0,
        program.len() as u8,
    ];
    source.extend_from_slice(program);
    source.extend_from_slice(&[stream_type, 0xe1, 0, 0xf0, elementary.len() as u8]);
    source.extend_from_slice(elementary);
    checked_section(4096, source, budget)
}

fn checked_section(pid: u16, mut source: Vec<u8>, budget: &Budget) -> Section {
    source.extend_from_slice(&crc(&source).to_be_bytes());
    let mut payload = vec![0];
    payload.extend_from_slice(&source);
    let mut assembler = SectionAssembler::new(pid, budget.clone(), ParseLimits::default()).unwrap();
    assembler
        .push(
            Bytes::copy_from_slice(budget, &payload).unwrap(),
            true,
            SourceId(1),
            0,
        )
        .unwrap();
    loop {
        match assembler
            .poll(&mut WorkBudget::new(1), &AtomicBool::new(false))
            .unwrap()
        {
            AssemblyStep::Output(value) => return value,
            AssemblyStep::Yield => {}
            other => panic!("section did not complete: {other:?}"),
        }
    }
}

fn table_fault(program: &[u8], stream_type: u8, elementary: &[u8]) -> Error {
    let budget = Budget::new(1 << 20).unwrap();
    let source = map_section(program, stream_type, elementary, &budget);
    let mut reader = PmtReader::new(&source, &budget, ParseLimits::default()).unwrap();
    loop {
        match reader.poll(&mut WorkBudget::new(1), &AtomicBool::new(false)) {
            Err(error) => return error,
            Ok(TableStep::Yield) => {}
            other => panic!("invalid signalling became a table: {other:?}"),
        }
    }
}

#[test]
fn pmt_validates_selected_video_descriptors_before_output_and_checks_hevc_context() {
    assert_eq!(
        table_fault(&[], 0x1b, &[0x28, 3, 100, 0, 42]),
        Error::Invalid("AVC descriptor length")
    );
    let mut raw = vec![0x38, 13];
    raw.extend_from_slice(&HEVC);
    assert_eq!(
        table_fault(&[], 0x1b, &raw),
        Error::Invalid("HEVC descriptor stream type")
    );
    assert_eq!(
        table_fault(&raw, 0x24, &[]),
        Error::Invalid("HEVC descriptor stream type")
    );
}

#[test]
fn pmt_video_descriptor_parsing_yields_cancels_and_keeps_owned_raw_source() {
    let budget = Budget::new(1 << 20).unwrap();
    let mut raw = vec![0x38, 13];
    raw.extend_from_slice(&HEVC);
    let source = map_section(&[], 0x24, &raw, &budget);
    let mut reader = PmtReader::new(&source, &budget, ParseLimits::default()).unwrap();
    let cancel = AtomicBool::new(false);
    assert!(matches!(
        reader.poll(&mut WorkBudget::new(0), &cancel).unwrap(),
        TableStep::Yield
    ));
    cancel.store(true, Ordering::Relaxed);
    assert!(matches!(
        reader.poll(&mut WorkBudget::new(1), &cancel),
        Err(Error::Cancelled)
    ));
    cancel.store(false, Ordering::Relaxed);
    let map = loop {
        match reader.poll(&mut WorkBudget::new(1), &cancel).unwrap() {
            TableStep::Output(value) => break value,
            TableStep::Yield => {}
            TableStep::Done => panic!("cancelled map disappeared"),
        }
    };
    drop(source);
    drop(reader);
    let stream = &map.streams.as_slice()[0];
    assert_eq!(stream.stream_type, 0x24);
    assert_eq!(stream.descriptor_bytes.as_ref(), raw);
    let descriptor = stream.descriptors().next().unwrap().unwrap();
    assert_eq!(
        descriptor.hevc_video().unwrap().copied_44bits,
        0x0abc_1234_5678
    );
    assert_eq!(map.source_ranges.as_slice()[0].entity, SourceId(1));
}

#[test]
fn unimplemented_video_and_enhancement_tags_stay_opaque_tracks() {
    use triergon_core::container::{CodecId, MediaKind, TrackInfo};

    // These tags are outside the reader's supported codec map. Keep the tag
    // and every descriptor byte even when a caller recognizes the codec.
    for stream_type in [0x33, 0x36] {
        let budget = Budget::new(1 << 20).unwrap();
        let descriptors = [0xee, 4, 0, 0x47, 0xff, 1];
        let section = map_section(&[], stream_type, &descriptors, &budget);
        let mut reader = PmtReader::new(&section, &budget, ParseLimits::default()).unwrap();
        let map = loop {
            match reader
                .poll(&mut WorkBudget::new(1), &AtomicBool::new(false))
                .unwrap()
            {
                TableStep::Output(map) => break map,
                TableStep::Yield => {}
                TableStep::Done => panic!("PMT disappeared"),
            }
        };
        let stream = &map.streams.as_slice()[0];
        assert_eq!(stream.codec_tag(), &[stream_type]);
        assert_eq!(TrackInfo::codec(stream), CodecId::Other);
        assert_eq!(stream.kind(), MediaKind::Unknown);
        assert_eq!(stream.descriptor_bytes.as_ref(), descriptors);
        assert!(stream.configuration().is_empty());
    }
}

fn pat_section(
    version: u8,
    section_number: u8,
    last: u8,
    program: u16,
    budget: &Budget,
) -> PatSection {
    let [high, low] = program.to_be_bytes();
    let raw = vec![
        0,
        0xb0,
        13,
        0,
        1,
        0xc1 | (version << 1),
        section_number,
        last,
        high,
        low,
        0xf0,
        0,
    ];
    let source = checked_section(0, raw, budget);
    let mut reader = PatReader::new(&source, budget, ParseLimits::default()).unwrap();
    let TableStep::Output(section) = reader
        .poll(&mut WorkBudget::new(1024), &AtomicBool::new(false))
        .unwrap()
    else {
        panic!("PAT section did not decode");
    };
    section
}

#[test]
fn a_new_pat_version_replaces_an_unfinished_one() {
    let budget = Budget::new(1 << 20).unwrap();
    let cancel = AtomicBool::new(false);
    let mut collector = PatCollector::new(budget.clone(), ParseLimits::default()).unwrap();
    let mut submit = |section: PatSection| {
        collector.submit(section).unwrap();
        collector.poll(&mut WorkBudget::new(1024), &cancel).unwrap()
    };

    // Version 0 completes and stays active; versions 1 and 2 each stop after one of two sections.
    assert!(matches!(
        submit(pat_section(0, 0, 0, 1, &budget)),
        TableStep::Output(_)
    ));
    for version in 1..3 {
        assert!(matches!(
            submit(pat_section(version, 0, 1, 1, &budget)),
            TableStep::Done
        ));
    }
    // The active table still answers its repeat, and version 3 completes.
    assert!(matches!(
        submit(pat_section(0, 0, 0, 1, &budget)),
        TableStep::Done
    ));
    let TableStep::Output(table) = submit(pat_section(3, 0, 0, 7, &budget)) else {
        panic!("the newest PAT version did not complete");
    };
    assert_eq!(table.header.version, 3);
    assert_eq!(table.programs.as_slice()[0].program_number, 7);
}

#[test]
fn a_newer_unfinished_pat_version_replaces_the_unfinished_one_before_any_table() {
    let budget = Budget::new(1 << 20).unwrap();
    let cancel = AtomicBool::new(false);
    let mut collector = PatCollector::new(budget.clone(), ParseLimits::default()).unwrap();
    let mut submit = |section: PatSection| {
        collector.submit(section).unwrap();
        collector.poll(&mut WorkBudget::new(1024), &cancel).unwrap()
    };
    assert!(matches!(
        submit(pat_section(0, 0, 1, 1, &budget)),
        TableStep::Done
    ));
    assert!(matches!(
        submit(pat_section(1, 0, 1, 1, &budget)),
        TableStep::Done
    ));
    // Version 0 starts again: its first section went with the replaced version.
    assert!(matches!(
        submit(pat_section(0, 1, 1, 2, &budget)),
        TableStep::Done
    ));
    let TableStep::Output(table) = submit(pat_section(0, 0, 1, 1, &budget)) else {
        panic!("the restarted PAT version did not complete");
    };
    assert_eq!(table.header.version, 0);
    assert_eq!(table.programs.len(), 2);
}

#[test]
fn pat_collection_survives_pool_refusals_cancellation_and_single_unit_work() {
    let budget = Budget::new(1 << 16).unwrap();
    let mut collector = PatCollector::new(budget.clone(), ParseLimits::default()).unwrap();
    let mut refusals = 0;
    let mut table = None;
    for (number, program) in [(0, 1), (1, 2)] {
        collector
            .submit(pat_section(3, number, 1, program, &budget))
            .unwrap();
        loop {
            // Every step is first cancelled, then starved of pool, then allowed.
            assert_eq!(
                collector
                    .poll(&mut WorkBudget::new(1), &AtomicBool::new(true))
                    .unwrap_err(),
                Error::Cancelled
            );
            let held = budget
                .reserve(budget.available().saturating_sub(1))
                .unwrap();
            let starved = collector.poll(&mut WorkBudget::new(1), &AtomicBool::new(false));
            drop(held);
            let step = match starved {
                Err(Error::Backpressure { .. }) => {
                    refusals += 1;
                    collector
                        .poll(&mut WorkBudget::new(1), &AtomicBool::new(false))
                        .unwrap()
                }
                other => other.unwrap(),
            };
            match step {
                TableStep::Yield => {}
                TableStep::Done => break,
                TableStep::Output(complete) => {
                    assert!(table.replace(complete).is_none());
                    break;
                }
            }
        }
    }
    assert!(refusals > 0);
    let table = table.expect("the second section completes the table");
    let programs: Vec<_> = table
        .programs
        .as_slice()
        .iter()
        .map(|entry| entry.program_number)
        .collect();
    assert_eq!(programs, [1, 2]);
    assert_eq!(table.source_sections.len(), 2);
}

#[test]
fn the_active_pat_answers_repeats_and_drops_a_section_number_it_does_not_have() {
    let budget = Budget::new(1 << 20).unwrap();
    let cancel = AtomicBool::new(false);
    let mut collector = PatCollector::new(budget.clone(), ParseLimits::default()).unwrap();
    let mut submit = |section: PatSection| {
        collector.submit(section).unwrap();
        collector.poll(&mut WorkBudget::new(1024), &cancel)
    };
    assert!(matches!(
        submit(pat_section(0, 0, 0, 1, &budget)),
        Ok(TableStep::Output(_))
    ));
    assert!(matches!(
        submit(pat_section(0, 0, 0, 1, &budget)),
        Ok(TableStep::Done)
    ));
    // The reader refuses a section number above `last_section_number` (H.222.0 2.4.4.5), so
    // only a section whose public header was changed after reading can carry one.
    let mut beyond = pat_section(0, 0, 0, 2, &budget);
    beyond.header.section_number = 1;
    assert!(matches!(submit(beyond), Ok(TableStep::Done)));
    assert_eq!(
        submit(pat_section(0, 0, 0, 9, &budget)).unwrap_err(),
        Error::Invalid("PAT conflicting repeat")
    );
}

#[test]
fn large_pat_checks_unique_programs_with_charged_resumable_work() {
    let count = 65u16;
    let limits = ParseLimits {
        programs: usize::from(count),
        ..ParseLimits::default()
    };
    let cancel = AtomicBool::new(false);
    for duplicate in [false, true] {
        let budget = Budget::new(1 << 20).unwrap();
        let mut collector = PatCollector::new(budget.clone(), limits).unwrap();
        for section_number in 0..2 {
            let end = if section_number == 0 { 65 } else { 66 };
            let start = if section_number == 0 { 1 } else { 65 };
            let length = 9 + 4 * (end - start);
            let mut raw = vec![
                0,
                0xb0 | (length >> 8) as u8,
                length as u8,
                0,
                1,
                0xc1,
                section_number,
                1,
            ];
            for number in start..end {
                let program: u16 = if duplicate && section_number == 1 {
                    1
                } else {
                    number
                };
                raw.extend_from_slice(&program.to_be_bytes());
                raw.extend_from_slice(&[0xf0, 0]);
            }
            let source = checked_section(0, raw, &budget);
            let mut reader = PatReader::new(&source, &budget, limits).unwrap();
            let TableStep::Output(section) =
                reader.poll(&mut WorkBudget::new(256), &cancel).unwrap()
            else {
                panic!("PAT section did not decode")
            };
            collector.submit(section).unwrap();
            if section_number == 0 {
                assert!(matches!(
                    collector.poll(&mut WorkBudget::new(1), &cancel),
                    Ok(TableStep::Done)
                ));
            }
        }
        assert!(matches!(
            collector.poll(&mut WorkBudget::new(128), &cancel),
            Ok(TableStep::Yield)
        ));
        let mut completed = false;
        for _ in 0..1100 {
            match collector.poll(&mut WorkBudget::new(1), &cancel) {
                Ok(TableStep::Yield) => continue,
                Ok(TableStep::Output(table)) if !duplicate => {
                    assert_eq!(
                        table
                            .programs
                            .as_slice()
                            .iter()
                            .map(|entry| entry.program_number)
                            .collect::<Vec<_>>(),
                        (1..=count).collect::<Vec<_>>()
                    );
                }
                Err(Error::Invalid("PAT duplicate program across sections")) if duplicate => {}
                other => panic!("unexpected PAT collection {other:?}"),
            }
            completed = true;
            break;
        }
        assert!(completed);
    }
}
