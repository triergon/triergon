//! Composed-operation regressions.
use std::sync::atomic::AtomicBool;
use triergon_core::container::TrackInfo;
use triergon_core::{
    Budget, Bytes, Error, InputCursor, InputWindow, SourceCapabilities, SourceId, Step, WorkBudget,
};
use triergon_mpegts::stream::{FaultKind, TraceEvent, TransportStream};
use triergon_mpegts::{PacketFormat, ParseLimits};

fn collect(resources: &[&[u8]], format: PacketFormat) -> Vec<TraceEvent> {
    let budget = Budget::new(16 * 1024 * 1024).unwrap();
    let mut input = InputCursor::new(
        &budget,
        SourceId(1),
        SourceCapabilities {
            length: Some(resources[0].len() as u64),
            random_access: false,
        },
        4096,
    )
    .unwrap();
    let mut demux =
        TransportStream::new(budget.clone(), format, ParseLimits::default(), 1).unwrap();
    let cancel = AtomicBool::new(false);
    let mut entity = 0;
    let mut result = Vec::new();
    for _ in 0..200_000 {
        match demux
            .poll(&mut input, &mut WorkBudget::new(7), &cancel)
            .unwrap()
        {
            Step::Ready(TraceEvent::Finished) => return result,
            Step::Ready(event) => result.push(event),
            Step::Yield => {}
            Step::NeedInput(request) => {
                let source = resources[entity];
                let offset = request.offset as usize;
                if offset == source.len() {
                    input.finish(request.source, request.token).unwrap();
                } else {
                    let end = source.len().min(offset + request.maximum.min(7));
                    let data = Bytes::copy_from_slice(&budget, &source[offset..end]).unwrap();
                    input
                        .provide(
                            &InputWindow::new(request.source, request.token, request.offset, data)
                                .unwrap(),
                        )
                        .unwrap();
                }
            }
            Step::End(_) => {
                entity += 1;
                if entity == resources.len() {
                    demux.end_of_source().unwrap();
                } else {
                    input
                        .continue_source(
                            SourceId(entity as u64 + 1),
                            SourceCapabilities {
                                length: Some(resources[entity].len() as u64),
                                random_access: false,
                            },
                        )
                        .unwrap();
                }
            }
        }
    }
    panic!("composed operation made no bounded progress");
}

#[test]
fn composed_pat_pmt_and_pes_keep_original_payload_header_and_source_ranges() {
    let events = collect(
        &[include_bytes!("../data/ts188-basic.ts")],
        PacketFormat::Ts188,
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, TraceEvent::Pat(_)))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, TraceEvent::ProgramMap { active: true, .. }))
            .count(),
        1
    );
    let packets: Vec<_> = events
        .iter()
        .filter_map(|event| {
            if let TraceEvent::Pes(pes) = event {
                Some(pes)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(packets.len(), 1);
    assert_eq!(
        packets[0].payload().flatten().copied().collect::<Vec<_>>(),
        b"lane-ts-original-payload\x00\x47\xff"
    );
    assert_eq!(packets[0].header.pts_raw33, Some(90000));
    assert_eq!(packets[0].header.dts_raw33, None);
    assert_eq!(
        packets[0]
            .source_ranges()
            .map(|range| range.bytes)
            .sum::<usize>(),
        27
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, TraceEvent::Diagnostic(_)))
    );
}

#[test]
fn m2ts_and_ts_produce_the_same_pes_without_treating_prefix_as_time() {
    let events = collect(
        &[include_bytes!("../data/m2ts192-opaque-prefix.m2ts")],
        PacketFormat::M2ts192,
    );
    let pes = events
        .iter()
        .find_map(|event| {
            if let TraceEvent::Pes(value) = event {
                Some(value)
            } else {
                None
            }
        })
        .unwrap();
    assert_eq!(pes.header.pts_raw33, Some(90000));
    assert_eq!(pes.header.dts_raw33, None);
    assert_eq!(pes.source_ranges().next().unwrap().offset, 549);
}

#[test]
fn full_pat_version_is_required_and_next_tables_never_activate() {
    for source in [
        include_bytes!("../data/pat-incomplete-version.ts").as_slice(),
        include_bytes!("../data/psi-pending-not-current.ts").as_slice(),
    ] {
        let events = collect(&[source], PacketFormat::Ts188);
        assert!(!events.iter().any(|event| matches!(
            event,
            TraceEvent::Pat(_) | TraceEvent::ProgramMap { active: true, .. } | TraceEvent::Pes(_)
        )));
    }
    let events = collect(
        &[include_bytes!("../data/pat-atomic-two-sections.ts")],
        PacketFormat::Ts188,
    );
    let table = events
        .iter()
        .find_map(|event| {
            if let TraceEvent::Pat(value) = event {
                Some(value)
            } else {
                None
            }
        })
        .unwrap();
    assert_eq!(table.programs.as_slice().len(), 2);
    assert_eq!(table.source_sections.len(), 2);
}

#[test]
fn duplicate_payload_is_ignored_and_counter_loss_does_not_join_partial_pes() {
    let events = collect(
        &[include_bytes!("../data/cc-one-duplicate.ts")],
        PacketFormat::Ts188,
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, TraceEvent::Pes(_)))
            .count(),
        1
    );
    let events = collect(
        &[include_bytes!("../data/cc-loss-mid-pes.ts")],
        PacketFormat::Ts188,
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, TraceEvent::Pes(_)))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, TraceEvent::Diagnostic(_)))
    );
}

fn assert_pointer_recovery(source: &[u8], pid: u16, offset: u64) {
    let events = collect(&[source], PacketFormat::Ts188);
    let faults: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            TraceEvent::Diagnostic(fault) => Some(fault),
            _ => None,
        })
        .collect();
    assert_eq!(faults.len(), 1);
    assert_eq!(faults[0].kind, FaultKind::Psi);
    assert_eq!(faults[0].pid, Some(pid));
    assert_eq!(faults[0].location.source, SourceId(1));
    assert_eq!(faults[0].location.offset, offset);
    assert_eq!(faults[0].error, Error::Invalid("PSI pointer"));
    let packets: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            TraceEvent::Pes(pes) => Some(pes),
            _ => None,
        })
        .collect();
    assert_eq!(packets.len(), 1);
    assert_eq!(
        packets[0].payload().flatten().copied().collect::<Vec<_>>(),
        b"lane-ts-original-payload\x00\x47\xff"
    );
    assert_eq!(packets[0].header.pts_raw33, Some(90000));
    assert_eq!(packets[0].header.dts_raw33, None);
    assert_eq!(packets[0].source_ranges().next().unwrap().offset, 725);
}

#[test]
fn rejected_pat_pointer_is_a_source_diagnostic_and_a_new_pusi_can_recover() {
    // Original malformed source followed by an unchanged valid section/PES run,
    // except its PAT counter advances from the rejected packet's counter zero.
    let mut source = include_bytes!("../data/psi-pointer-overrun.ts").to_vec();
    let mut following = include_bytes!("../data/ts188-basic.ts").to_vec();
    following[3] = (following[3] & 0xf0) | 1;
    source.extend_from_slice(&following);
    assert_pointer_recovery(&source, 0, 0);
}

#[test]
fn rejected_pmt_pointer_does_not_prevent_a_later_complete_program_map() {
    let original = include_bytes!("../data/ts188-basic.ts");
    let mut rejected = include_bytes!("../data/psi-pointer-overrun.ts").to_vec();
    // Route the malformed pointer to the PMT PID announced by the valid PAT.
    rejected[1] = (rejected[1] & 0xe0) | 0x10;
    rejected[2] = 0;
    let mut following = original[188..376].to_vec();
    following[3] = (following[3] & 0xf0) | 1;
    let mut source = original[..188].to_vec();
    source.extend_from_slice(&rejected);
    source.extend_from_slice(&following);
    source.extend_from_slice(&original[376..]);
    assert_pointer_recovery(&source, 4096, 188);
}

#[test]
fn contiguous_source_entity_end_carries_the_selected_pes() {
    let events = collect(
        &[
            include_bytes!("../data/hls-contiguous-part-a.ts"),
            include_bytes!("../data/hls-contiguous-part-b.ts"),
        ],
        PacketFormat::Ts188,
    );
    let pes = events
        .iter()
        .find_map(|event| {
            if let TraceEvent::Pes(value) = event {
                Some(value)
            } else {
                None
            }
        })
        .unwrap();
    assert_eq!(pes.payload_len, 512);
    assert_eq!(
        pes.payload().flatten().copied().collect::<Vec<_>>(),
        (0_u8..=255).cycle().take(512).collect::<Vec<_>>()
    );
    assert!(pes.source_ranges().any(|range| range.entity == SourceId(2)));
}

#[test]
fn raw_header_timestamp_and_optional_dts_remain_independent_of_demux_inference() {
    let events = collect(
        &[include_bytes!("../data/pts-dts-common-epoch.ts")],
        PacketFormat::Ts188,
    );
    let packets: Vec<_> = events
        .iter()
        .filter_map(|event| {
            if let TraceEvent::Pes(value) = event {
                Some(value)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(packets.len(), 2);
    assert_eq!(packets[0].header.dts_raw33, Some((1 << 33) - 6));
    assert_eq!(packets[0].header.pts_raw33, Some(2));
    assert_eq!(packets[1].header.dts_raw33, Some(3));
}

#[test]
fn continuity_loss_changes_byte_run_identity_without_inventing_a_clock_reset() {
    let events = collect(
        &[include_bytes!("../data/cc-loss-clean-pusi.ts")],
        PacketFormat::Ts188,
    );
    let packets: Vec<_> = events
        .iter()
        .filter_map(|event| {
            if let TraceEvent::Pes(value) = event {
                Some(value)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(packets.len(), 2);
    assert_eq!(packets[0].epochs.clock, packets[1].epochs.clock);
    assert!(packets[1].byte_run_epoch > packets[0].byte_run_epoch);
    assert_eq!(packets[1].elementary_offset, 0);
}

#[test]
fn truncated_final_transport_packet_reports_its_actual_start() {
    let events = collect(
        &[include_bytes!("../data/transport-partial-final-packet.ts")],
        PacketFormat::Ts188,
    );
    let fault = events
        .iter()
        .find_map(|event| {
            if let TraceEvent::Diagnostic(value) = event {
                if value.kind == FaultKind::Transport {
                    Some(value)
                } else {
                    None
                }
            } else {
                None
            }
        })
        .unwrap();
    assert_eq!(fault.location.offset, 564);
}

#[test]
fn active_program_borrows_the_accepted_map_until_the_stream_ends() {
    let source = include_bytes!("../data/ts188-basic.ts");
    let budget = Budget::new(16 * 1024 * 1024).unwrap();
    let mut input = InputCursor::new(
        &budget,
        SourceId(1),
        SourceCapabilities {
            length: Some(source.len() as u64),
            random_access: false,
        },
        4096,
    )
    .unwrap();
    let mut demux = TransportStream::new(
        budget.clone(),
        PacketFormat::Ts188,
        ParseLimits::default(),
        1,
    )
    .unwrap();
    assert!(demux.active_program().is_none());
    let cancel = AtomicBool::new(false);
    let mut accepted = None;
    for _ in 0..200_000 {
        match demux
            .poll(&mut input, &mut WorkBudget::new(64), &cancel)
            .unwrap()
        {
            Step::Ready(TraceEvent::ProgramMap {
                map, active: true, ..
            }) => accepted = Some(map),
            Step::Ready(TraceEvent::Finished) => {
                let map = accepted.expect("an accepted PMT");
                let program = demux.active_program().expect("the accepted map");
                assert_eq!(program.program_number(), map.header.extension);
                assert_eq!(program.version(), map.header.version);
                assert_eq!(program.section().as_ref(), map.source.as_ref());
                assert_eq!(
                    program.pcr_pid(),
                    (map.pcr_pid != 0x1fff).then_some(map.pcr_pid)
                );
                assert_eq!(program.streams().len(), map.streams.len());
                for (stream, entry) in program.streams().zip(map.streams.iter()) {
                    assert_eq!(stream.pid(), entry.pid);
                    assert_eq!(stream.stream_type(), entry.stream_type);
                    assert_eq!(
                        stream.descriptor_bytes().as_ref(),
                        entry.descriptor_bytes.as_ref()
                    );
                    assert_eq!(stream.descriptors().count(), entry.descriptors().count());
                    assert_eq!(stream.id(), entry.id());
                    assert_eq!(stream.kind(), entry.kind());
                    assert_eq!(stream.codec_tag(), entry.codec_tag());
                    assert_eq!(TrackInfo::codec(&stream), TrackInfo::codec(entry));
                    assert_eq!(stream.configuration(), entry.configuration());
                }
                return;
            }
            Step::Ready(_) | Step::Yield => {}
            Step::NeedInput(request) => {
                let offset = request.offset as usize;
                if offset == source.len() {
                    input.finish(request.source, request.token).unwrap();
                } else {
                    let end = source.len().min(offset + request.maximum);
                    let data = Bytes::copy_from_slice(&budget, &source[offset..end]).unwrap();
                    input
                        .provide(
                            &InputWindow::new(request.source, request.token, request.offset, data)
                                .unwrap(),
                        )
                        .unwrap();
                }
            }
            Step::End(_) => demux.end_of_source().unwrap(),
        }
    }
    panic!("the stream made no bounded progress");
}

fn psi_carrier(pid: u16, counter: u8, mut section: Vec<u8>) -> [u8; 188] {
    section.extend_from_slice(&crate::support::crc(&section).to_be_bytes());
    let mut packet = [0xff; 188];
    packet[..5].copy_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10 | counter, 0]);
    packet[5..5 + section.len()].copy_from_slice(&section);
    packet
}

fn pcr_only_carrier(pid: u16, counter: u8) -> [u8; 188] {
    let mut packet = [0xff; 188];
    packet[..12].copy_from_slice(&[
        0x47,
        (pid >> 8) as u8,
        pid as u8,
        0x20 | counter,
        183,
        0x10,
        0,
        0,
        0,
        0,
        0x7e,
        0,
    ]);
    packet
}

#[test]
fn a_new_map_version_keeps_the_continuity_of_an_unchanged_pcr_pid() {
    const PCR_PID: u16 = 300;
    let map = |version: u8| {
        vec![
            2,
            0xb0,
            18,
            0,
            1,
            0xc1 | (version << 1),
            0,
            0,
            0xe0 | (PCR_PID >> 8) as u8,
            PCR_PID as u8,
            0xf0,
            0,
            0x1b,
            0xe1,
            1,
            0xf0,
            0,
        ]
    };
    let mut source = Vec::new();
    source.extend(psi_carrier(
        0,
        0,
        vec![0, 0xb0, 13, 0, 1, 0xc1, 0, 0, 0, 1, 0xe1, 0],
    ));
    source.extend(psi_carrier(0x100, 0, map(0)));
    source.extend(pcr_only_carrier(PCR_PID, 5));
    source.extend(psi_carrier(0x100, 1, map(1)));
    source.extend(pcr_only_carrier(PCR_PID, 9));
    let events = collect(&[&source], PacketFormat::Ts188);
    let maps = events
        .iter()
        .filter(|event| matches!(event, TraceEvent::ProgramMap { .. }))
        .count();
    assert_eq!(maps, 2);
    let faults: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            TraceEvent::Diagnostic(fault) => Some((fault.kind, fault.pid, fault.error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        faults,
        [(
            FaultKind::Continuity,
            Some(PCR_PID),
            Error::Invalid("TS continuity loss")
        )]
    );
}

#[test]
fn a_pat_that_moves_the_pmt_pid_drops_the_section_open_on_the_old_pid() {
    let pat = |version: u8, pmt_pid: u16| {
        vec![
            0,
            0xb0,
            13,
            0,
            1,
            0xc1 | (version << 1),
            0,
            0,
            0,
            1,
            0xe0 | (pmt_pid >> 8) as u8,
            pmt_pid as u8,
        ]
    };
    let map = vec![
        2, 0xb0, 18, 0, 1, 0xc1, 0, 0, 0xe1, 1, 0xf0, 0, 0x1b, 0xe1, 1, 0xf0, 0,
    ];
    // A PMT section on the old PID that declares 300 bytes and never finishes.
    let mut open = [0xff; 188];
    open[..8].copy_from_slice(&[0x47, 0x41, 0x00, 0x10, 0, 2, 0xb1, 0x2c]);
    let mut source = Vec::new();
    source.extend(psi_carrier(0, 0, pat(0, 0x100)));
    source.extend(open);
    source.extend(psi_carrier(0, 1, pat(1, 0x102)));
    source.extend(psi_carrier(0x102, 0, map));
    let events = collect(&[&source], PacketFormat::Ts188);
    let maps = events
        .iter()
        .filter(|event| matches!(event, TraceEvent::ProgramMap { .. }))
        .count();
    assert_eq!(maps, 1);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, TraceEvent::Diagnostic(_)))
    );
}
