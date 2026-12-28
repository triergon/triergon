use crate::support::collect;
use std::sync::atomic::AtomicBool;
use triergon_core::{
    Budget, Bytes, Error, InputCursor, SourceCapabilities, SourceId, Time, WorkBudget,
};
use triergon_mpegts::psi::DescriptorNamespace;
use triergon_mpegts::stream::TraceEvent;
use triergon_mpegts::{
    ParseLimits,
    clock::SourceTimePolicy,
    compat::pes::{DemuxBoundary, DemuxPacket, PrivateAudioCarriage, RegisteredCarriage},
};
use triergon_playback::ProgramOptions;
use triergon_playback::compat;
use triergon_playback::compat::DemuxEvent;
use triergon_playback::{
    ByteSource, ClockChoice, Delivery, Engine, Event, PlayerPolicy, Progress, QueuedPlayer,
    Selection, SourceOwner, TrackKey, TsEvent,
};
use triergon_playback::{compat::pes::Carriage, compat::pes::PidSelection};

const ENTITY: SourceId = SourceId(77);
const NAMESPACE: DescriptorNamespace = DescriptorNamespace::Dvb;
const MIXED: &[u8] = include_bytes!("../fixtures/ts/program-private-avc-dvb.ts");
const RETYPE: &[u8] = include_bytes!("../fixtures/ts/program-pmt-retype.ts");
const EOF: &[u8] = include_bytes!("../fixtures/ts/program-eof-avc-aac.ts");
const AVC: PidSelection = PidSelection {
    pid: 256,
    carriage: Carriage::Registered(RegisteredCarriage::Avc),
};
const AAC: PidSelection = PidSelection {
    pid: 257,
    carriage: Carriage::Registered(RegisteredCarriage::AacAdts),
};
const AC3: PidSelection = PidSelection {
    pid: 257,
    carriage: Carriage::PrivateAudio(PrivateAudioCarriage::DvbAc3Tag),
};
const FOLLOW_AUDIO: PidSelection = PidSelection {
    pid: 257,
    carriage: Carriage::AudioFromPmt,
};
const DVB: PidSelection = PidSelection {
    pid: 258,
    carriage: Carriage::DvbSubtitles,
};

fn budget() -> Budget {
    Budget::new(4 * 1024 * 1024).unwrap()
}

fn engine(
    budget: &Budget,
    selections: &[PidSelection],
    namespace: DescriptorNamespace,
) -> triergon_playback::Result<Engine> {
    let input = InputCursor::new(
        budget,
        ENTITY,
        SourceCapabilities {
            length: None,
            random_access: true,
        },
        188,
    )
    .unwrap();
    compat::pes::open(
        input,
        ProgramOptions {
            program: 1,
            limits: ParseLimits::default(),
            clock: SourceTimePolicy::Unanchored,
            namespace,
        },
        selections,
    )
}

fn player(
    raw: &[u8],
    selections: &[PidSelection],
    selection: Selection,
    quantum: usize,
) -> (QueuedPlayer<ByteSource>, Budget) {
    player_with_namespace(raw, selections, selection, quantum, NAMESPACE)
}

fn player_with_namespace(
    raw: &[u8],
    selections: &[PidSelection],
    selection: Selection,
    quantum: usize,
    namespace: DescriptorNamespace,
) -> (QueuedPlayer<ByteSource>, Budget) {
    let budget = budget();
    let source = ByteSource::new(
        ENTITY,
        Bytes::copy_from_slice(&budget, raw).unwrap(),
        quantum,
    )
    .unwrap();
    let mut player = QueuedPlayer::new_queued(
        engine(&budget, selections, namespace).unwrap(),
        SourceOwner::new(source),
        selection,
        PlayerPolicy::default(),
    )
    .unwrap();
    player.set_clock_view(ClockChoice::Demux).unwrap();
    (player, budget)
}

// Captured by the no-parser demux reference (FFmpeg git revision d32b387f on the
// 9.0 branch) for these fixtures.
const AV_PAYLOAD: u64 = 0xd3fd_4412_38d4_6078;
const DVB_PAYLOAD: u64 = 0xa551_170f_0aa9_5055;

fn digest(packet: &DemuxPacket) -> u64 {
    packet
        .payload()
        .flatten()
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3)
        })
}

fn key(pid: u16) -> TrackKey {
    TrackKey::Ts { program: 1, pid }
}

fn segment_player(raw: &[u8], quantum: usize) -> (QueuedPlayer<ByteSource>, Budget) {
    let budget = budget();
    let cursor = InputCursor::new(
        &budget,
        ENTITY,
        SourceCapabilities {
            length: Some(raw.len() as u64),
            random_access: false,
        },
        188,
    )
    .unwrap();
    let engine = compat::pes::open_segment(
        cursor,
        ParseLimits::default(),
        SourceTimePolicy::Unanchored,
        NAMESPACE,
    )
    .unwrap();
    #[cfg(feature = "reference-trace")]
    assert!(engine.delivers_demux_pes());
    let source = ByteSource::new(
        ENTITY,
        Bytes::copy_from_slice(&budget, raw).unwrap(),
        quantum,
    )
    .unwrap();
    let mut player = QueuedPlayer::new_queued(
        engine,
        SourceOwner::new(source),
        Selection::All,
        PlayerPolicy::default(),
    )
    .unwrap();
    player.set_clock_view(ClockChoice::Demux).unwrap();
    (player, budget)
}

#[test]
fn independent_ts_segment_refuses_multiple_programs_or_missing_pmt() {
    let multi = include_bytes!("../../../mpegts/tests/data/pat-atomic-two-sections.ts");
    for (raw, expected) in [
        (
            multi.as_slice(),
            Error::Unsupported("segment PAT has multiple media programs"),
        ),
        (
            &EOF[..188],
            Error::Invalid("TS segment ended without an active PMT"),
        ),
    ] {
        let (mut player, _) = segment_player(raw, 23);
        let mut error = None;
        for _ in 0..2000 {
            let progress = player.advance(&mut WorkBudget::new(1), &AtomicBool::new(false));
            while let Some(item) = player.pop() {
                assert!(!matches!(
                    item.event(),
                    Event::Demux(DemuxEvent::Pes { .. })
                ));
            }
            match progress {
                Ok(Progress::Ended) => panic!("invalid segment was treated as clean EOF"),
                Err(actual) => {
                    error = Some(actual);
                    break;
                }
                other => assert!(other.is_ok(), "{other:?}"),
            }
        }
        assert_eq!(error, Some(expected));
    }
}

#[test]
fn independent_ts_segments_discover_tracks_and_emit_configuration_before_packets() {
    for (quantum, work) in [(1, 1), (128, 64)] {
        for (raw, expected_audio) in [
            (EOF, [Some(AAC.carriage), None]),
            (
                RETYPE,
                [
                    Some(AC3.carriage),
                    Some(Carriage::Registered(RegisteredCarriage::AacLatm)),
                ],
            ),
        ] {
            let (mut automatic, b) = segment_player(raw, quantum);
            let output = collect(&mut automatic, work).unwrap();
            let mut announced = [None; 2];
            let mut audio = Vec::new();
            let mut actual = Vec::new();
            let mut map_epoch = None;
            for item in &output {
                match item.event() {
                    Event::Ts(TsEvent {
                        source:
                            TraceEvent::ProgramMap {
                                active: true,
                                configuration_epoch,
                                ..
                            },
                        ..
                    }) => {
                        announced = [None; 2];
                        map_epoch = Some(*configuration_epoch);
                    }
                    Event::Demux(DemuxEvent::Carriage(config)) => {
                        assert_eq!(Some(config.configuration_epoch), map_epoch);
                        let slot = if (config.track.program, config.track.pid) == (1, 256) {
                            assert_eq!(config.carriage, AVC.carriage);
                            0
                        } else {
                            assert_eq!((config.track.program, config.track.pid), (1, 257));
                            audio.push(config.carriage);
                            1
                        };
                        assert!(
                            announced[slot]
                                .replace(config.configuration_epoch)
                                .is_none()
                        );
                    }
                    Event::Demux(DemuxEvent::Pes { packet, clock }) => {
                        let slot = usize::from(packet.pid != 256);
                        assert_eq!(packet.pid, 256 + slot as u16);
                        assert_eq!(announced[slot], Some(packet.source_epochs.configuration));
                        actual.push((packet.pid, clock.pts90, clock.dts90, digest(packet)));
                    }
                    Event::Demux(DemuxEvent::Refusal { error, .. }) => {
                        panic!("unexpected refusal {error:?}")
                    }
                    _ => {}
                }
            }
            assert_eq!(
                audio,
                expected_audio.into_iter().flatten().collect::<Vec<_>>()
            );
            let (mut explicit, _) = player(raw, &[AVC, FOLLOW_AUDIO], Selection::All, quantum);
            let expected: Vec<_> = collect(&mut explicit, work)
                .unwrap()
                .iter()
                .filter_map(|item| match item.event() {
                    Event::Demux(DemuxEvent::Pes { packet, clock }) => {
                        Some((packet.pid, clock.pts90, clock.dts90, digest(packet)))
                    }
                    _ => None,
                })
                .collect();
            assert!(!actual.is_empty());
            assert_eq!(actual, expected);
            drop(output);
            drop(automatic);
            assert_eq!(b.used(), Budget::control_storage_bytes());
        }
    }
}

#[test]
fn mixed_avc_ac3_dvb_keep_carrier_order_and_a_common_clock() {
    for (quantum, work) in [(1, 1), (128, 64)] {
        let (mut player, budget) = player(
            MIXED,
            &[DVB, AVC, AC3],
            Selection::Tracks {
                video: Some(key(256)),
                audio: Some(key(257)),
                subtitle: Some(key(258)),
            },
            quantum,
        );
        let output = collect(&mut player, work).unwrap();
        let foreign_pool = Budget::new(4 * 1024 * 1024).unwrap();
        let mut packets = Vec::new();
        let mut sources = Vec::new();
        for item in &output {
            assert!(item.belongs_to(&budget));
            assert!(!item.belongs_to(&foreign_pool));
            match item.event() {
                Event::Demux(DemuxEvent::Pes { packet, clock }) => {
                    assert_eq!(item.delivery(), Delivery::Present);
                    assert_eq!(
                        clock.origin.unwrap().first_reference_raw90,
                        (1 << 33) - 90_000
                    );
                    packets.push((
                        packet.pid,
                        packet.stream_id,
                        packet.position,
                        clock.pts90,
                        clock.dts90,
                        packet.payload_len,
                        digest(packet),
                    ));
                    assert_eq!(packet.source_header.dts_raw33, None);
                    assert_eq!(packet.boundary, DemuxBoundary::FiniteLength);
                }
                Event::Ts(TsEvent {
                    source: TraceEvent::Pes(p),
                    ..
                }) => {
                    assert_eq!(item.delivery(), Delivery::Source);
                    sources.push((p.pid, p.header.pts_raw33, p.header.dts_raw33));
                }
                Event::Demux(DemuxEvent::Refusal { error, .. }) => {
                    panic!("unexpected refusal {error:?}")
                }
                _ => {}
            }
        }
        assert_eq!(
            packets,
            [
                (257, 0xbd, 376, Some(-90_000), Some(-90_000), 27, AV_PAYLOAD),
                (256, 0xe0, 564, Some(90_000), Some(90_000), 27, AV_PAYLOAD),
                (258, 0xbd, 752, Some(90_000), Some(90_000), 126, DVB_PAYLOAD)
            ]
        );
        assert_eq!(
            sources,
            [
                (257, Some((1 << 33) - 90_000), None),
                (256, Some(90_000), None),
                (258, Some(90_000), None)
            ]
        );
        drop(player);
        assert!(budget.used() > Budget::control_storage_bytes());
        assert!(output.iter().all(|item| item.belongs_to(&budget)));
        drop(output);
        assert_eq!(budget.used(), Budget::control_storage_bytes());
    }
}

#[test]
fn packet_delivery_uses_projected_timestamp_availability_without_a_seek() {
    let mut without_timestamps = MIXED.to_vec();
    let pes_offsets: Vec<_> = MIXED
        .windows(9)
        .enumerate()
        .filter(|(_, header)| header[..3] == [0, 0, 1] && matches!(header[3], 0xbd | 0xe0))
        .map(|(offset, _)| offset)
        .collect();
    assert_eq!(pes_offsets.len(), 3);
    for offset in pes_offsets {
        let header_length = usize::from(without_timestamps[offset + 8]);
        assert_eq!(header_length, 5);
        without_timestamps[offset + 7] &= 0x3f;
        let optional_start = offset + 9;
        without_timestamps[optional_start..optional_start + header_length].fill(0xff);
    }
    for (raw, has_timestamps) in [(MIXED, true), (without_timestamps.as_slice(), false)] {
        let (mut player, _) = player(raw, &[DVB, AVC, AC3], Selection::All, 1);
        let expected = if has_timestamps {
            Delivery::Present
        } else {
            Delivery::UnknownTime
        };
        let mut packets = 0;
        for item in collect(&mut player, 1).unwrap() {
            if let Event::Demux(DemuxEvent::Pes { clock, .. }) = item.event() {
                packets += 1;
                assert_eq!(clock.pts90.is_some(), has_timestamps);
                assert_eq!(item.event().demux_pts().unwrap().is_some(), has_timestamps);
                assert_eq!(item.delivery(), expected);
            }
        }
        assert_eq!(packets, 3);
    }
}

#[test]
fn unbounded_packets_drain_by_pid_only_after_logical_eof() {
    let (mut player, _) = player(EOF, &[AAC, AVC], Selection::All, 7);
    let output = collect(&mut player, 1).unwrap();
    let packets: Vec<_> = output
        .iter()
        .filter_map(|item| match item.event() {
            Event::Demux(DemuxEvent::Pes { packet, .. }) => {
                assert_eq!(packet.boundary, DemuxBoundary::LogicalEof);
                assert_eq!((packet.payload_len, digest(packet)), (27, AV_PAYLOAD));
                Some((packet.pid, packet.position))
            }
            Event::Demux(DemuxEvent::Refusal { error, .. }) => {
                panic!("unexpected refusal {error:?}")
            }
            _ => None,
        })
        .collect();
    assert_eq!(packets, [(256, 564), (257, 376)]);
}

#[test]
fn pmt_retype_only_refuses_the_changed_pid() {
    let (mut player, _) = player(RETYPE, &[AVC, AC3, DVB], Selection::All, 17);
    let output = collect(&mut player, 1).unwrap();
    let mut packets = Vec::new();
    let mut refusals = Vec::new();
    let mut maps = Vec::new();
    for (index, item) in output.iter().enumerate() {
        match item.event() {
            Event::Demux(DemuxEvent::Pes { packet, .. }) => packets.push(packet.pid),
            Event::Demux(DemuxEvent::Refusal { track, .. }) => refusals.push((index, *track)),
            Event::Ts(TsEvent {
                source: TraceEvent::ProgramMap { active: true, .. },
                ..
            }) => maps.push(index),
            _ => {}
        }
    }
    assert_eq!(packets, [257, 256, 258, 256]);
    assert_eq!(maps.len(), 2);
    assert_eq!(refusals, [(maps[1] + 1, key(257))]);
}

#[test]
fn selected_audio_follows_pmt_and_matches_demux_carrier_order() {
    let selection = Selection::Tracks {
        video: Some(key(256)),
        audio: Some(key(257)),
        subtitle: Some(key(258)),
    };
    for (quantum, work) in [(1, 1), (128, 64)] {
        let (mut player, _) = player(RETYPE, &[AVC, FOLLOW_AUDIO, DVB], selection, quantum);
        let output = collect(&mut player, work).unwrap();
        let mut map = None;
        let mut audio = None;
        let mut configurations = Vec::new();
        let mut packets = Vec::new();
        let mut sources = Vec::new();
        for (index, item) in output.iter().enumerate() {
            match item.event() {
                Event::Ts(TsEvent {
                    source:
                        TraceEvent::ProgramMap {
                            active: true,
                            configuration_epoch,
                            ..
                        },
                    ..
                }) => {
                    map = Some((index, *configuration_epoch));
                    audio = None;
                }
                Event::Demux(DemuxEvent::Carriage(config)) => {
                    assert_eq!(item.delivery(), Delivery::Source);
                    assert_eq!((config.track.program, config.track.pid), (1, 257));
                    assert_eq!(map, Some((index - 1, config.configuration_epoch)));
                    audio = Some(config.configuration_epoch);
                    configurations.push(config.carriage);
                }
                Event::Demux(DemuxEvent::Pes { packet, clock }) => {
                    assert_eq!(item.delivery(), Delivery::Present);
                    if packet.pid == 257 {
                        assert_eq!(audio, Some(packet.source_epochs.configuration));
                    }
                    packets.push((
                        packet.pid,
                        packet.stream_id,
                        packet.position,
                        clock.pts90,
                        clock.dts90,
                        packet.payload_len,
                        digest(packet),
                    ));
                }
                Event::Ts(TsEvent {
                    source: TraceEvent::Pes(p),
                    ..
                }) if p.pid == 257 => {
                    assert_eq!(item.delivery(), Delivery::Source);
                    sources.push((p.header.stream_id, p.header.pts_raw33, p.header.dts_raw33));
                }
                Event::Demux(DemuxEvent::Refusal { error, .. }) => {
                    panic!("unexpected refusal {error:?}")
                }
                _ => {}
            }
        }
        assert_eq!(
            configurations,
            [
                AC3.carriage,
                Carriage::Registered(RegisteredCarriage::AacLatm)
            ]
        );
        assert_eq!(
            packets,
            [
                (257, 0xbd, 376, Some(-90_000), Some(-90_000), 27, AV_PAYLOAD),
                (256, 0xe0, 564, Some(90_000), Some(90_000), 27, AV_PAYLOAD),
                (258, 0xbd, 752, Some(90_000), Some(90_000), 126, DVB_PAYLOAD),
                (257, 0xc0, 1128, Some(90_000), Some(90_000), 27, AV_PAYLOAD),
                (256, 0xe0, 1316, Some(90_000), Some(90_000), 27, AV_PAYLOAD),
            ]
        );
        assert_eq!(
            sources,
            [
                (0xbd, Some((1 << 33) - 90_000), None),
                (0xc0, Some(90_000), None)
            ]
        );
    }
}

#[test]
fn missing_dvb_context_preserves_private_source_and_later_latm_recovers() {
    let (mut player, _) = player_with_namespace(
        RETYPE,
        &[AVC, FOLLOW_AUDIO],
        Selection::All,
        11,
        DescriptorNamespace::Unspecified,
    );
    let output = collect(&mut player, 2).unwrap();
    let mut audio = Vec::new();
    for item in &output {
        match item.event() {
            Event::Demux(DemuxEvent::Refusal { track, error, .. }) => {
                assert_eq!(*track, key(257));
                assert!(matches!(
                    error,
                    Error::Unsupported("private PMT audio needs an explicit DVB namespace")
                ));
                audio.push("refusal");
            }
            Event::Ts(TsEvent {
                source: TraceEvent::Pes(p),
                ..
            }) if p.pid == 257 && p.header.stream_id == 0xbd => {
                assert_eq!(item.delivery(), Delivery::Source);
                audio.push("private source");
            }
            Event::Demux(DemuxEvent::Carriage(config)) => {
                assert_eq!(
                    config.carriage,
                    Carriage::Registered(RegisteredCarriage::AacLatm)
                );
                audio.push("latm configuration");
            }
            Event::Demux(DemuxEvent::Pes { packet, .. }) if packet.pid == 257 => {
                assert_eq!(packet.stream_id, 0xc0);
                audio.push("LATM PES");
            }
            _ => {}
        }
    }
    assert_eq!(
        audio,
        [
            "refusal",
            "private source",
            "latm configuration",
            "LATM PES"
        ]
    );
}

#[test]
fn seeking_replays_the_current_audio_configurations_in_a_new_generation() {
    let (mut player, _) = player(RETYPE, &[AVC, FOLLOW_AUDIO], Selection::All, 97);
    let initial = collect(&mut player, 5).unwrap();
    let last_audio = initial
        .iter()
        .rev()
        .find(|item| {
            matches!(
                item.event(), Event::Demux(DemuxEvent::Pes { packet, .. }) if packet.pid == 257
            )
        })
        .unwrap();
    assert!(player.may_deliver(last_audio));
    assert!(
        player
            .seek_and_select(
                key(256),
                Time::new(0, 1).unwrap(),
                Selection::All,
                &mut WorkBudget::new(1),
                &AtomicBool::new(false),
            )
            .unwrap()
    );
    assert!(!player.may_deliver(last_audio));
    let replay = collect(&mut player, 3).unwrap();
    let carriages: Vec<_> = replay
        .iter()
        .filter_map(|item| match item.event() {
            Event::Demux(DemuxEvent::Carriage(config)) => Some(config.carriage),
            _ => None,
        })
        .collect();
    assert_eq!(
        carriages,
        [
            AC3.carriage,
            Carriage::Registered(RegisteredCarriage::AacLatm)
        ]
    );
}

#[test]
fn a_single_selection_refuses_the_pat_and_null_pids_and_admits_the_range_between() {
    let b = budget();
    for pid in [0, 0x1fff] {
        assert!(matches!(
            engine(&b, &[PidSelection { pid, ..AVC }], NAMESPACE),
            Err(Error::Invalid(
                "selected PES PID must be between 1 and 8190"
            ))
        ));
    }
    for pid in [1, 0x1ffe] {
        assert!(engine(&b, &[PidSelection { pid, ..AVC }], NAMESPACE).is_ok());
    }
    assert_eq!(b.used(), Budget::control_storage_bytes());
}

#[test]
fn selections_reject_duplicate_and_out_of_scope_pids_and_strides() {
    let b = budget();
    assert!(matches!(
        engine(&b, &[AVC, AVC], NAMESPACE),
        Err(Error::Invalid("duplicate PID in PES program selection"))
    ));
    let invalid = PidSelection { pid: 0x1fff, ..AVC };
    assert!(matches!(
        engine(&b, &[invalid], NAMESPACE),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(engine(&b, &[], NAMESPACE), Err(Error::Invalid(_))));
    assert!(matches!(
        engine(&b, &[AVC; 65], NAMESPACE),
        Err(Error::Policy("PES program selection count"))
    ));
    assert_eq!(b.used(), Budget::control_storage_bytes());
}
