use super::{ID, OFF, PID, Transport, adts};
use triergon_core::container::{ContainerReader, Event, PacketInfo, TrackId};
use triergon_core::source::Provide;
use triergon_core::{
    Budget, Bytes, Error, InputToken, InputWindow, SourceCapabilities, SourceId, Step, WorkBudget,
};
use triergon_mpegts::compat::annex_b::{ContinuityEvent, ContinuityReader};
use triergon_mpegts::reader::ObservationKind;
use triergon_mpegts::reader::SourceEventView;
use triergon_mpegts::reader::UnframedVideo;
use triergon_mpegts::reader::{AudioEofPolicy, EntityTransition};
use triergon_mpegts::stream::{FaultKind, TraceEvent};
use triergon_mpegts::{Packet, Reader, ReaderEvent, ReaderLimits};

struct Entity<'a> {
    source: SourceId,
    raw: &'a [u8],
    transition: EntityTransition,
}

impl Entity<'_> {
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities {
            length: Some(self.raw.len() as u64),
            random_access: false,
        }
    }
}

fn read(entities: &[Entity<'_>]) -> Vec<Event<Packet, ReaderEvent>> {
    read_with_limits(
        entities,
        ReaderLimits {
            audio_eof_policy: AudioEofPolicy::ReportIncomplete,
            ..ReaderLimits::default()
        },
        None,
    )
}

fn read_with_limits(
    entities: &[Entity<'_>],
    limits: ReaderLimits,
    tracks: Option<&[TrackId]>,
) -> Vec<Event<Packet, ReaderEvent>> {
    let pool = Budget::new(1 << 20).unwrap();
    let first = &entities[0];
    let mut reader = if let Some(tracks) = tracks {
        Reader::new_with_packet_tracks(
            &pool,
            first.source,
            first.capabilities(),
            limits,
            64,
            tracks,
        )
    } else {
        Reader::new(&pool, first.source, first.capabilities(), limits, 64)
    }
    .unwrap();
    let mut events = Vec::new();
    let mut index = 0;
    let mut catalogue = 0;
    let mut previous_token: Option<InputToken> = None;
    for _ in 0..100_000 {
        match reader.step(&mut WorkBudget::new(1), &OFF).unwrap() {
            Step::Ready(event) => {
                if let Event::Other(ReaderEvent::Source(source)) = &event {
                    match source.event() {
                        SourceEventView::ProgramMap {
                            map, active: true, ..
                        } => {
                            catalogue = map.streams.len();
                        }
                        SourceEventView::Other(TraceEvent::Discontinuity { .. }) => catalogue = 0,
                        SourceEventView::Other(TraceEvent::Finished) => {
                            assert_eq!(index, entities.len() - 1);
                        }
                        _ => (),
                    }
                }
                events.push(event);
            }
            Step::NeedInput(request) => {
                let entity = &entities[index];
                assert_eq!(request.source, entity.source);
                assert_eq!(reader.capabilities(), entity.capabilities());
                if let Some(token) = previous_token.take() {
                    assert_eq!(request.offset, 0);
                    assert_eq!(request.token.generation(), token.generation());
                    assert_eq!(request.token.request(), token.request() + 1);
                    assert!(matches!(
                        reader.finish(request.source, token),
                        Err(Error::StaleRequest { .. })
                    ));
                }
                let at = usize::try_from(request.offset).unwrap();
                let end = (at + request.maximum).min(entity.raw.len());
                let data = Bytes::copy_from_slice(&pool, &entity.raw[at..end]).unwrap();
                reader
                    .provide(
                        &InputWindow::new(
                            request.source,
                            request.token.clone(),
                            request.offset,
                            data,
                        )
                        .unwrap(),
                    )
                    .unwrap();
                if end == entity.raw.len() {
                    if let Some(next) = entities.get(index + 1) {
                        reader
                            .finish_entity(
                                request.source,
                                request.token.clone(),
                                next.source,
                                next.capabilities(),
                                next.transition,
                            )
                            .unwrap();
                        previous_token = Some(request.token);
                        index += 1;
                    } else {
                        reader.finish(request.source, request.token).unwrap();
                    }
                }
            }
            Step::Yield => (),
            Step::End(end) => {
                assert_eq!(index, entities.len() - 1);
                assert_eq!(end.source, entities[index].source);
                assert_eq!(end.offset, entities[index].raw.len() as u64);
                let reset = reader.reset().unwrap();
                assert_eq!(reset.source, end.source);
                assert_eq!(reset.offset, 0);
                return events;
            }
            Step::Backpressure(pressure) => panic!("unexpected backpressure: {pressure:?}"),
        }
        assert_eq!(reader.track_count(), catalogue);
    }
    panic!("ordered input made no bounded progress");
}

#[test]
fn initialization_and_partial_pes_continue_across_entities() {
    let mut transport = Transport::new();
    transport.tables(&[(0x0f, PID, &[])], 0);
    let map_end = transport.bytes.len();
    let frame = adts(&[0x56; 250]);
    transport.pes(PID, 0xc0, &frame, Some(90_000), None);
    let split = map_end + 188;
    let events = read(&[
        Entity {
            source: ID,
            raw: &transport.bytes[..map_end],
            transition: EntityTransition::Contiguous,
        },
        Entity {
            source: SourceId(100),
            raw: &transport.bytes[map_end..split],
            transition: EntityTransition::Contiguous,
        },
        Entity {
            source: SourceId(5),
            raw: &transport.bytes[split..],
            transition: EntityTransition::Contiguous,
        },
    ]);
    let mut packets = events.iter().filter_map(|event| match event {
        Event::Packet(packet) => Some(packet),
        Event::Other(ReaderEvent::Interrupted { .. } | ReaderEvent::InterruptedPes { .. }) => {
            panic!("contiguous entities interrupted a PES")
        }
        _ => None,
    });
    let packet = packets.next().unwrap();
    assert!(packets.next().is_none());
    assert_eq!(packet.payload(), frame);
    let SourceEventView::Pes(pes) = packet.sources()[0].pes.event() else {
        panic!("packet has no PES provenance");
    };
    assert_eq!(pes.header.pts_raw33, Some(90_000));
    assert_eq!(pes.header_source_ranges.as_slice()[0].entity, SourceId(100));
    assert_eq!(
        pes.source_ranges()
            .map(|range| range.entity)
            .collect::<Vec<_>>(),
        [SourceId(100), SourceId(5)]
    );
}

#[test]
fn packet_selection_keeps_unselected_pes_and_faults_across_a_discontinuity() {
    const OTHER: u16 = PID + 1;
    let first = adts(b"first selected frame");
    let second = adts(b"second selected frame");
    let unselected = adts(b"unselected frame");
    let mut old = Transport::new();
    old.tables(&[(0x0f, PID, &[]), (0x0f, OTHER, &[])], 0);
    old.pes(PID, 0xc0, &first, Some(90_000), None);
    old.pes(OTHER, 0xc1, &unselected, Some(90_000), None);
    let mut new = Transport::new();
    new.tables(&[(0x0f, OTHER, &[]), (0x0f, PID, &[])], 0);
    new.pes(PID, 0xc0, &second, Some(20), None);
    new.pes(OTHER, 0xc1, &unselected, Some(20), None);
    let fault_at = new.bytes.len();
    new.pes(OTHER, 0xc1, &unselected, Some(2_020), None);
    new.bytes[fault_at + 1] |= 0x80;

    let events = read_with_limits(
        &[
            Entity {
                source: ID,
                raw: &old.bytes,
                transition: EntityTransition::Contiguous,
            },
            Entity {
                source: SourceId(90),
                raw: &new.bytes,
                transition: EntityTransition::Discontinuity,
            },
        ],
        ReaderLimits::default(),
        Some(&[TrackId(PID.into())]),
    );
    let mut packets = Vec::new();
    let mut source_pids = Vec::new();
    let mut fault = 0;
    let mut boundaries = 0;
    for event in &events {
        match event {
            Event::Packet(packet) => {
                assert_eq!(packet.track(), TrackId(PID.into()));
                packets.push(packet.payload());
            }
            Event::Other(ReaderEvent::Source(source)) => match source.event() {
                SourceEventView::Pes(pes) => source_pids.push(pes.pid),
                SourceEventView::Other(TraceEvent::Diagnostic(diagnostic)) => {
                    assert_eq!(diagnostic.kind, FaultKind::Transport);
                    assert_eq!(diagnostic.pid, Some(OTHER));
                    assert_eq!(diagnostic.location.source, SourceId(90));
                    fault += 1;
                }
                SourceEventView::Other(TraceEvent::Discontinuity { .. }) => boundaries += 1,
                _ => (),
            },
            _ => (),
        }
    }
    assert_eq!(packets, [first.as_slice(), second.as_slice()]);
    assert_eq!(source_pids, [PID, OTHER, PID, OTHER]);
    assert_eq!((fault, boundaries), (1, 1));
}

#[test]
fn a_discontinuity_interrupts_partial_audio_and_rebuilds_tracks() {
    let mut old = Transport::new();
    old.tables(&[(0x0f, PID, &[])], 0);
    let partial = adts(b"incomplete source frame");
    old.pes(PID, 0xc0, &partial[..9], Some(90_000), None);
    let mut new = Transport::new();
    new.tables(&[(0x0f, PID + 1, &[])], 0);
    let frame = adts(b"fresh source frame");
    new.pes(PID + 1, 0xc0, &frame, Some(10), None);
    let events = read(&[
        Entity {
            source: ID,
            raw: &old.bytes,
            transition: EntityTransition::Contiguous,
        },
        Entity {
            source: SourceId(90),
            raw: &new.bytes,
            transition: EntityTransition::Discontinuity,
        },
    ]);
    let mut interrupted = 0;
    let mut packets = 0;
    let mut discontinuities = 0;
    for event in events {
        match event {
            Event::Other(ReaderEvent::Interrupted {
                track,
                cause,
                elementary_range,
            }) => {
                assert_eq!(track.stream().pid, PID);
                assert_eq!(elementary_range, 0..9);
                assert!(matches!(
                    cause.event(),
                    SourceEventView::Other(TraceEvent::Discontinuity { .. })
                ));
                interrupted += 1;
            }
            Event::Other(ReaderEvent::Source(source)) => {
                if let SourceEventView::Other(TraceEvent::Discontinuity { epochs }) = source.event()
                {
                    assert_eq!(epochs.clock, 1);
                    discontinuities += 1;
                }
            }
            Event::Other(ReaderEvent::FramedObservation {
                kind: ObservationKind::IncompleteAudio,
                source: _,
            }) => {
                panic!("entity transition drained audio")
            }
            Event::Packet(packet) => {
                assert_eq!(discontinuities, 1);
                assert_eq!(packet.track_info().stream().pid, PID + 1);
                assert_eq!(packet.payload(), frame);
                let SourceEventView::Pes(pes) = packet.sources()[0].pes.event() else {
                    panic!("packet has no PES provenance");
                };
                assert_eq!(pes.header.pts_raw33, Some(10));
                assert_eq!(pes.epochs.clock, 1);
                packets += 1;
            }
            _ => (),
        }
    }
    assert_eq!((interrupted, discontinuities, packets), (1, 1, 1));
}

#[test]
fn adding_an_audio_route_keeps_video_pes_open_across_contiguous_entities() {
    let raw = include_bytes!("../../../../framing/fixtures/raw-annex-b/avc-aud0.h264");
    let mut transport = Transport::new();
    transport.tables(&[(0x1b, PID, &[])], 0);
    transport.pes(PID, 0xe0, &raw[..2045], Some(90_000), None);
    let mut body = Transport::new();
    body.counters = transport.counters;
    body.pes(PID, 0xe0, &raw[2045..], Some(180_000), None);
    transport.bytes.extend_from_slice(&body.bytes[..188]);
    let split = transport.bytes.len();
    transport.tables(&[(0x1b, PID, &[]), (0x0f, PID + 1, &[])], 1);
    transport.bytes.extend_from_slice(&body.bytes[188..]);

    let events = read(&[
        Entity {
            source: ID,
            raw: &transport.bytes[..split],
            transition: EntityTransition::Contiguous,
        },
        Entity {
            source: SourceId(3),
            raw: &transport.bytes[split..],
            transition: EntityTransition::Contiguous,
        },
    ]);
    let mut payload = Vec::new();
    let mut crossing = false;
    for event in events {
        match event {
            Event::Packet(packet) => {
                payload.extend_from_slice(packet.payload());
                crossing |= packet.sources().iter().any(|source| {
                    let SourceEventView::Pes(pes) = source.pes.event() else {
                        return false;
                    };
                    pes.header_source_ranges[0].entity == ID
                        && pes
                            .spans()
                            .last()
                            .is_some_and(|span| span.source_range().entity == SourceId(3))
                });
            }
            Event::Other(ReaderEvent::Interrupted { .. } | ReaderEvent::InterruptedPes { .. }) => {
                panic!("unrelated PMT entry interrupted a contiguous video route")
            }
            _ => (),
        }
    }
    assert_eq!(payload, raw);
    assert!(crossing);
}

#[test]
fn a_later_entity_pmt_interrupts_the_open_pes_from_the_previous_entity() {
    open_pes_at_pmt_boundary(false);
}

#[test]
fn clock_quarantine_preserves_the_interrupted_pes_at_a_pmt_boundary() {
    open_pes_at_pmt_boundary(true);
}

fn open_pes_at_pmt_boundary(signal_drop: bool) {
    let mut transport = Transport::new();
    transport.tables(&[(0x0f, PID, &[])], 0);
    let mut body = Transport::new();
    let crossing = adts(&[0x56; 250]);
    body.pes(PID, 0xc0, &crossing, Some(90_000), None);
    transport.bytes.extend_from_slice(&body.bytes[..188]);
    let split = transport.bytes.len();
    transport.tables(&[(0x0f, PID, &[])], 1);
    if signal_drop {
        let mut signal = [0xff; 188];
        // The adaptation-only carrier raises a discontinuity without a PCR.
        // The ordinary PES continuation then drops the pending clock signal.
        signal[..6].copy_from_slice(&[0x47, (PID >> 8) as u8, PID as u8, 0x20, 183, 0x80]);
        transport.bytes.extend_from_slice(&signal);
    }
    transport.bytes.extend_from_slice(&body.bytes[188..]);
    transport.counters[usize::from(PID)] = body.counters[usize::from(PID)];
    let fresh = adts(b"fresh PES");
    transport.pes(PID, 0xc0, &fresh, Some(180_000), None);
    let events = read(&[
        Entity {
            source: ID,
            raw: &transport.bytes[..split],
            transition: EntityTransition::Contiguous,
        },
        Entity {
            source: SourceId(3),
            raw: &transport.bytes[split..],
            transition: EntityTransition::Contiguous,
        },
    ]);
    let mut interrupted = 0;
    let mut packets = 0;
    let mut quarantines = 0;
    for event in events {
        match event {
            Event::Other(ReaderEvent::InterruptedPes { source, boundary }) => {
                let SourceEventView::Pes(pes) = source.event() else {
                    panic!("missing source PES")
                };
                assert_eq!(pes.header_source_ranges.as_slice()[0].entity, ID);
                assert!(
                    matches!(boundary.event(), SourceEventView::ProgramMap { map, .. } if map.header.version == 1)
                );
                interrupted += 1;
            }
            Event::Packet(packet) => {
                assert_eq!(interrupted, 1);
                assert_eq!(packet.payload(), fresh);
                packets += 1;
            }
            Event::Other(ReaderEvent::Source(source)) => {
                if matches!(source.event(), SourceEventView::Other(TraceEvent::Diagnostic(fault))
                    if fault.error == Error::Invalid("PCR discontinuity signal dropped"))
                {
                    quarantines += 1;
                }
            }
            _ => (),
        }
    }
    assert_eq!((interrupted, packets), (1, 1));
    assert_eq!(quarantines, usize::from(signal_drop));
}

#[test]
fn opaque_video_waits_across_continuation_and_discards_on_discontinuity() {
    let limits = ReaderLimits {
        unframed_video_policy: UnframedVideo::Report,
        ..ReaderLimits::default()
    };
    let mut transport = Transport::new();
    transport.tables(&[(0x1b, PID, &[])], 0);
    transport.pes(PID, 0xe0, b"old", Some(90_000), None);
    let split = transport.bytes.len();
    transport.pes(PID, 0xe0, b"new", Some(10), None);

    let mut restart = Transport::new();
    restart.tables(&[(0x1b, PID, &[])], 0);
    restart.pes(PID, 0xe0, b"new", Some(10), None);
    for (transition, raw, expected, pts) in [
        (
            EntityTransition::Contiguous,
            &transport.bytes[split..],
            b"oldnew".as_slice(),
            90_000,
        ),
        (
            EntityTransition::Discontinuity,
            restart.bytes.as_slice(),
            b"new".as_slice(),
            10,
        ),
    ] {
        let events = read_with_limits(
            &[
                Entity {
                    source: ID,
                    raw: &transport.bytes[..split],
                    transition: EntityTransition::Contiguous,
                },
                Entity {
                    source: SourceId(90),
                    raw,
                    transition,
                },
            ],
            limits,
            None,
        );
        let mut observations = 0;
        let mut pes = 0;
        let mut interrupted = 0;
        for event in events {
            match event {
                Event::Other(ReaderEvent::Source(source))
                    if matches!(source.event(), SourceEventView::Pes(_)) =>
                {
                    pes += 1;
                }
                Event::Other(ReaderEvent::IncompleteVideo(video)) => {
                    observations += 1;
                    assert_eq!(pes, 2);
                    assert_eq!(video.bytes().as_ref(), expected);
                    assert_eq!(video.clock().unwrap().pts.ticks90, Some(pts));
                    assert_eq!(video.clock().unwrap().dts.ticks90, None);
                    let origins = video
                        .sources()
                        .iter()
                        .map(|origin| {
                            let SourceEventView::Pes(pes) = origin.pes.event() else {
                                panic!("missing original PES");
                            };
                            pes.header_source_ranges.as_slice()[0].entity
                        })
                        .collect::<Vec<_>>();
                    if transition == EntityTransition::Contiguous {
                        assert_eq!(origins, [ID, SourceId(90)]);
                    } else {
                        assert_eq!(origins, [SourceId(90)]);
                        assert_eq!(video.epochs().clock, 1);
                    }
                }
                Event::Other(ReaderEvent::Interrupted {
                    cause,
                    elementary_range,
                    ..
                }) => {
                    interrupted += 1;
                    assert!(matches!(
                        cause.event(),
                        SourceEventView::Other(TraceEvent::Discontinuity { .. })
                    ));
                    assert_eq!(elementary_range, 0..3);
                }
                Event::Other(
                    ReaderEvent::Source(_)
                    | ReaderEvent::Transport(_)
                    | ReaderEvent::Continuity { .. },
                ) => (),
                other => panic!("unexpected opaque event: {other:?}"),
            }
        }
        assert_eq!(observations, 1);
        assert_eq!(
            interrupted,
            usize::from(transition == EntityTransition::Discontinuity)
        );
    }
}

#[test]
fn continuity_catalogue_is_atomic_with_unit_work() {
    for kind in [0x1b, 0x0f] {
        let pool = Budget::new(1 << 20).unwrap();
        let mut transport = Transport::new();
        transport.tables(&[(kind, PID, &[])], 0);
        transport.tables(&[], 1);
        let raw = &transport.bytes;
        let mut reader = ContinuityReader::new(
            &pool,
            ID,
            SourceCapabilities {
                length: Some(raw.len() as u64),
                random_access: false,
            },
            ReaderLimits::default(),
            64,
        )
        .unwrap();
        let mut published = Vec::new();
        let mut maps = 0;
        let mut ended = false;
        for _ in 0..20_000 {
            match reader.step(&mut WorkBudget::new(1), &OFF).unwrap() {
                Step::Ready(Event::Other(ContinuityEvent::Source(
                    ReaderEvent::Transport(_) | ReaderEvent::Continuity { .. },
                ))) => (),
                Step::Ready(Event::Other(ContinuityEvent::Source(ReaderEvent::Source(source)))) => {
                    if let SourceEventView::ProgramMap {
                        map, active: true, ..
                    } = source.event()
                    {
                        maps += 1;
                        published = map
                            .streams
                            .as_slice()
                            .iter()
                            .map(|stream| (stream.pid, stream.stream_type))
                            .collect();
                        if maps == 1 {
                            assert_eq!(published, [(PID, kind)]);
                        } else {
                            assert!(published.is_empty());
                        }
                    }
                }
                Step::NeedInput(request) => {
                    let start = usize::try_from(request.offset).unwrap();
                    let end = raw.len().min(start + request.maximum);
                    if start == end {
                        reader.finish(request.source, request.token).unwrap();
                    } else {
                        let bytes = Bytes::copy_from_slice(&pool, &raw[start..end]).unwrap();
                        reader
                            .provide(
                                &InputWindow::new(
                                    request.source,
                                    request.token,
                                    request.offset,
                                    bytes,
                                )
                                .unwrap(),
                            )
                            .unwrap();
                    }
                }
                Step::Yield => (),
                Step::End(end) => {
                    assert_eq!((end.source, end.offset), (ID, raw.len() as u64));
                    ended = true;
                    break;
                }
                other => panic!("unexpected step: {other:?}"),
            }
            let actual = (0..reader.track_count())
                .map(|index| {
                    let stream = reader.track(index).unwrap().stream();
                    (stream.pid, stream.stream_type)
                })
                .collect::<Vec<_>>();
            assert_eq!(actual, published);
            assert!(reader.track(actual.len()).is_none());
        }
        assert!(ended);
        assert_eq!(maps, 2);
    }
}
