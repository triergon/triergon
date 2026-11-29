use std::sync::atomic::AtomicBool;
use triergon_core::container::{ContainerReader, Event, PacketInfo};
use triergon_core::source::Provide;
use triergon_core::{
    Budget, Bytes, Error, InputRequest, InputToken, InputWindow, SourceCapabilities, SourceFailure,
    SourceId, Step, WorkBudget,
};
use triergon_mpegts::compat::annex_b::{ContinuityEvent, ContinuityReader};
use triergon_mpegts::psi::DescriptorNamespace;
use triergon_mpegts::reader::EntityTransition;
use triergon_mpegts::reader::SourceEventView;
use triergon_mpegts::stream::{CarrierObservation, FaultKind, TraceEvent};
use triergon_mpegts::transport::ContinuityOutcome;
use triergon_mpegts::{ReaderEvent, ReaderLimits};

const ID: SourceId = SourceId(9);
const THIRD: &[u8] = include_bytes!("../data/cc-third-copy.ts");
const TIMELINE: &[u8] = include_bytes!("../data/pcr-timeline-discontinuity.ts");
static OFF: AtomicBool = AtomicBool::new(false);

fn reader(pool: &Budget) -> ContinuityReader {
    reader_with_length(pool, None)
}

fn reader_with_length(pool: &Budget, length: Option<u64>) -> ContinuityReader {
    ContinuityReader::new(
        pool,
        ID,
        SourceCapabilities {
            length,
            random_access: false,
        },
        ReaderLimits::default(),
        37,
    )
    .unwrap()
}

fn provide(reader: &mut ContinuityReader, pool: &Budget, raw: &[u8], request: InputRequest) {
    let start = usize::try_from(request.offset).unwrap();
    let end = (start + request.maximum).min(raw.len());
    assert!(start < end);
    let bytes = Bytes::copy_from_slice(pool, &raw[start..end]).unwrap();
    reader
        .provide(&InputWindow::new(request.source, request.token, request.offset, bytes).unwrap())
        .unwrap();
}

#[test]
fn borrowed_carriers_keep_the_owned_events_in_source_order() {
    fn trace(raw: &[u8], grant: u64, borrowed: bool) -> Vec<String> {
        let pool = Budget::new(8 << 20).unwrap();
        let limits = ReaderLimits {
            descriptor_namespace: DescriptorNamespace::Dvb,
            ..ReaderLimits::default()
        };
        let caps = SourceCapabilities {
            length: None,
            random_access: false,
        };
        let mut reader = ContinuityReader::new(&pool, ID, caps, limits, 65536).unwrap();
        let mut events = Vec::new();
        for _ in 0..500_000 {
            let mut record = |event: CarrierObservation<'_>| {
                events.push(match event {
                    CarrierObservation::Transport(view) => {
                        let packet = view.to_packet().unwrap();
                        assert_eq!(view.pid(), packet.pid);
                        assert_eq!(view.source_bytes(), packet.source.as_ref());
                        assert_eq!(
                            view.source_location(),
                            packet
                                .source_id
                                .map(|source| triergon_core::SourceLocation {
                                    source,
                                    offset: packet.source_offset,
                                })
                        );
                        format!(
                            "carrier {:?} {} {:?} {:?} {:?} {:?}",
                            packet.source_id,
                            packet.source_offset,
                            packet.source.as_ref(),
                            packet.continuity_counter,
                            packet.payload.as_ref().map(AsRef::as_ref),
                            packet
                                .adaptation
                                .as_ref()
                                .map(|field| field.source.as_ref())
                        )
                    }
                    CarrierObservation::Continuity { pid, outcome } => {
                        format!("counter {pid} {outcome:?}")
                    }
                });
            };
            let mut work = WorkBudget::new(grant);
            let step = if borrowed {
                reader.step_with_carriers(&mut work, &OFF, &mut record)
            } else {
                reader.step(&mut work, &OFF)
            };
            match step.unwrap() {
                Step::Ready(Event::Other(ContinuityEvent::Source(ReaderEvent::Transport(
                    packet,
                )))) => {
                    assert!(!borrowed);
                    record(CarrierObservation::Transport((&packet).into()));
                }
                Step::Ready(Event::Other(ContinuityEvent::Source(ReaderEvent::Continuity {
                    pid,
                    outcome,
                }))) => {
                    assert!(!borrowed);
                    record(CarrierObservation::Continuity { pid, outcome });
                }
                Step::Ready(Event::Other(ContinuityEvent::Source(ReaderEvent::Source(source)))) => {
                    let kind = match source.event() {
                        SourceEventView::Pat(_) => "PAT".to_owned(),
                        SourceEventView::ProgramMap { .. } => "PMT".to_owned(),
                        SourceEventView::Pes(_) => "PES".to_owned(),
                        SourceEventView::UnboundedAdtsPes(_) => "unbounded ADTS PES".to_owned(),
                        SourceEventView::Other(event) => {
                            format!("{:?}", std::mem::discriminant(event))
                        }
                    };
                    events.push(format!("source {kind}"));
                }
                Step::Ready(Event::Other(event)) => {
                    events.push(format!("other {:?}", std::mem::discriminant(&event)));
                }
                Step::Ready(Event::Packet(packet)) => {
                    events.push(format!(
                        "packet {:?} {:?} {:?}",
                        packet.track(),
                        packet.pts(),
                        packet.payload()
                    ));
                }
                Step::NeedInput(request) if request.offset == raw.len() as u64 => {
                    reader.finish(request.source, request.token).unwrap();
                }
                Step::NeedInput(request) => provide(&mut reader, &pool, raw, request),
                Step::Yield => {}
                Step::End(end) => {
                    assert_eq!(end.offset, raw.len() as u64);
                    return events;
                }
                step => panic!("unexpected reader step: {step:?}"),
            }
        }
        panic!("reader did not reach EOF");
    }

    let coded = include_bytes!("../../../../harness/fixtures/hls/dvb-hevc-eac3-32000.ts");
    for (raw, grant) in [
        (THIRD, 1),
        (coded.as_slice(), 193),
        (coded.as_slice(), 4096),
        (coded.as_slice(), 65536),
    ] {
        let owned = trace(raw, grant, false);
        assert!(owned.iter().any(|event| event.starts_with("carrier")));
        assert_eq!(trace(raw, grant, true), owned);
    }
}

#[test]
fn continuity_residue_keeps_original_carriers_and_events_with_unit_work() {
    for (raw, strict_runs, residue_bytes) in [(THIRD, &[27][..], 81), (TIMELINE, &[27, 3][..], 30)]
    {
        let pool = Budget::new(8 << 20).unwrap();
        let mut reader = reader(&pool);
        let mut original = Vec::new();
        let mut reported = None;
        let mut eof = None;
        let mut strict_pes_bytes = 0;
        // The reader's own report of each run the fault or the clock epoch ended.
        let mut runs = Vec::new();
        let mut saw_inline_continuity = false;
        let mut ended = false;
        for _ in 0..500_000 {
            match reader.step(&mut WorkBudget::new(1), &OFF).unwrap() {
                Step::NeedInput(request) if request.offset == raw.len() as u64 => {
                    assert!(reported.is_none() && eof.is_none());
                    let Step::NeedInput(again) =
                        reader.step(&mut WorkBudget::new(1), &OFF).unwrap()
                    else {
                        panic!("starvation became EOF");
                    };
                    assert_eq!(again.token, request.token);
                    assert_eq!(again.offset, request.offset);
                    let cancelled = AtomicBool::new(true);
                    assert_eq!(
                        reader
                            .step(&mut WorkBudget::new(1), &cancelled)
                            .unwrap_err(),
                        Error::Cancelled
                    );
                    eof = Some(request.token.clone());
                    reader.finish(request.source, request.token).unwrap();
                }
                Step::NeedInput(request) => provide(&mut reader, &pool, raw, request),
                Step::Ready(Event::Other(event)) => match event {
                    ContinuityEvent::Residue(residue) => {
                        assert!(eof.is_some());
                        assert!(matches!(
                            original.last(),
                            Some(ReaderEvent::Source(source))
                                if matches!(source.event(), SourceEventView::Other(TraceEvent::Finished))
                        ));
                        assert!(reported.replace(residue).is_none());
                    }
                    ContinuityEvent::Source(event) | ContinuityEvent::Pending(event) => match event
                    {
                        ReaderEvent::Source(ref source) => {
                            assert!(!matches!(
                                source.event(),
                                SourceEventView::Other(TraceEvent::Continuity {
                                    outcome: ContinuityOutcome::First
                                        | ContinuityOutcome::Continuous,
                                    ..
                                })
                            ));
                            if let SourceEventView::Pes(pes) = source.event() {
                                strict_pes_bytes += pes.payload_len;
                            }
                            original.push(event);
                        }
                        ReaderEvent::Transport(_) => original.push(event),
                        ReaderEvent::Continuity { pid, outcome } => {
                            let Some(ReaderEvent::Transport(carrier)) = original.last() else {
                                panic!("ordinary continuity must follow its original carrier");
                            };
                            assert_eq!(pid, carrier.pid);
                            assert!(matches!(
                                outcome,
                                ContinuityOutcome::First | ContinuityOutcome::Continuous
                            ));
                            saw_inline_continuity = true;
                            original.push(event);
                        }
                        ReaderEvent::IncompleteVideo(video) => {
                            assert!(reported.is_none());
                            runs.push(video.bytes().len());
                        }
                        other => panic!("unexpected source event {other:?}"),
                    },
                },
                Step::End(end) => {
                    assert_eq!((end.source, end.offset), (ID, raw.len() as u64));
                    ended = true;
                    break;
                }
                Step::Yield => (),
                other => panic!("unexpected step {other:?}"),
            }
        }
        assert!(ended);
        assert!(saw_inline_continuity);
        assert_eq!(strict_pes_bytes, strict_runs.iter().sum::<usize>());
        assert_eq!(runs, strict_runs);
        reader.reset().unwrap();
        assert!(matches!(
            reader.finish(ID, eof.unwrap()),
            Err(Error::StaleGeneration { .. })
        ));
        reader.close();
        drop(reader);

        let residue = reported.unwrap();
        assert_eq!(residue.source_end().offset, raw.len() as u64);
        assert_eq!(residue.payload_len(), residue_bytes);
        assert_eq!(
            residue.payload().map(<[u8]>::len).sum::<usize>(),
            residue_bytes
        );
        assert_eq!(residue.clock().pts90, Some(90_000));
        assert_eq!(residue.clock().source_dts_raw33, None);
        for chunk in residue.chunks() {
            for span in chunk.spans.as_slice() {
                assert_eq!(span.source.entity, ID);
                let start = usize::try_from(span.source.offset).unwrap();
                assert_eq!(span.as_ref(), &raw[start..start + span.source.bytes]);
            }
        }
        let mut boundary_seen = false;
        for fact in residue.evidence() {
            let carrier_index = usize::try_from(fact.carrier_context.source_event_ordinal).unwrap();
            let event_index = usize::try_from(fact.context.source_event_ordinal).unwrap();
            assert!(carrier_index < event_index);
            let ReaderEvent::Transport(carrier) = &original[carrier_index] else {
                panic!("evidence carrier has no original transport event");
            };
            assert_eq!(carrier.source_offset, fact.carrier.source_offset);
            assert_eq!(carrier.source.as_ref(), fact.carrier.source.as_ref());
            let ReaderEvent::Source(source) = &original[event_index] else {
                panic!("evidence has no original source event");
            };
            assert!(crate::support::same_event(
                fact.event.event(),
                source.event()
            ));
            match fact.event.event() {
                SourceEventView::Other(TraceEvent::Diagnostic(fault)) => {
                    assert_eq!(fault.kind, FaultKind::Continuity);
                    assert_eq!(fault.error, Error::Invalid("TS excess duplicate"));
                    assert_eq!(fault.location.offset, 752);
                    boundary_seen = true;
                }
                SourceEventView::Other(TraceEvent::Timeline { clock_epoch: 1, .. }) => {
                    assert_eq!(fact.carrier_context.epochs.clock, 0);
                    assert_eq!(fact.context.epochs.clock, 1);
                    boundary_seen = true;
                }
                _ => (),
            }
        }
        assert!(boundary_seen);
        drop(residue);
        drop(original);
        assert_eq!(pool.used(), Budget::control_storage_bytes());
    }
}

#[test]
fn source_failure_does_not_publish_a_continuity_residue() {
    let pool = Budget::new(8 << 20).unwrap();
    let mut reader = reader(&pool);
    for _ in 0..500_000 {
        match reader.step(&mut WorkBudget::new(1), &OFF).unwrap() {
            Step::NeedInput(request) if request.offset == THIRD.len() as u64 => {
                reader
                    .fail(request.source, request.token, SourceFailure::Transport)
                    .unwrap();
                assert_eq!(
                    reader.step(&mut WorkBudget::new(1), &OFF).unwrap_err(),
                    Error::Transport
                );
                reader.close();
                assert_eq!(pool.used(), Budget::control_storage_bytes());
                return;
            }
            Step::NeedInput(request) => provide(&mut reader, &pool, THIRD, request),
            Step::Ready(Event::Other(ContinuityEvent::Source(_) | ContinuityEvent::Pending(_)))
            | Step::Yield => (),
            other => panic!("source ended without an EOF signal: {other:?}"),
        }
    }
    panic!("source did not reach its final input request");
}

fn buffered_diagnostic(reader: &mut ContinuityReader, pool: &Budget) -> InputRequest {
    for _ in 0..50_000 {
        match reader.step(&mut WorkBudget::new(1), &OFF).unwrap() {
            Step::NeedInput(request) => provide(reader, pool, THIRD, request),
            Step::Ready(Event::Other(ContinuityEvent::Source(ReaderEvent::IncompleteVideo(
                video,
            )))) => {
                // The run the excess duplicate ends comes first. The inner reader then
                // restarts the lane with one unit and publishes the diagnostic with the
                // next; the continuity proof still needs another grant to process it.
                assert_eq!(video.bytes().len(), 27);
                for _ in 0..2 {
                    assert!(matches!(
                        reader.step(&mut WorkBudget::new(1), &OFF).unwrap(),
                        Step::Yield
                    ));
                }
                return reader.request().unwrap();
            }
            Step::Yield | Step::Ready(Event::Other(_)) => (),
            other => panic!("unexpected step before continuity diagnostic: {other:?}"),
        }
    }
    panic!("source did not buffer its continuity diagnostic");
}

fn finish_as(
    reader: &mut ContinuityReader,
    token: InputToken,
    continues: bool,
) -> Result<(), Error> {
    if continues {
        reader.finish_entity(
            ID,
            token,
            SourceId(ID.0 + 1),
            SourceCapabilities {
                length: None,
                random_access: false,
            },
            EntityTransition::Contiguous,
        )
    } else {
        reader.finish(ID, token)
    }
}

#[test]
fn truncated_completion_drops_a_buffered_diagnostic() {
    for continues in [false, true] {
        let pool = Budget::new(8 << 20).unwrap();
        let mut reader = reader_with_length(&pool, Some(THIRD.len() as u64 + 188));
        let request = buffered_diagnostic(&mut reader, &pool);
        assert_eq!(
            finish_as(&mut reader, request.token, continues),
            Err(Error::Truncated)
        );
        assert_eq!(reader.track_count(), 0);
        assert!(reader.track(0).is_none());
        assert_eq!(
            reader.step(&mut WorkBudget::new(1), &OFF).unwrap_err(),
            Error::Truncated
        );
        assert_eq!(pool.used(), Budget::control_storage_bytes());
    }
}

#[test]
fn stale_completion_preserves_a_buffered_diagnostic_and_its_proof() {
    for continues in [false, true] {
        let pool = Budget::new(8 << 20).unwrap();
        let mut reader = reader_with_length(&pool, Some(THIRD.len() as u64));
        let stale = reader.request().unwrap().token;
        reader.reset().unwrap();
        let request = buffered_diagnostic(&mut reader, &pool);
        assert!(matches!(
            finish_as(&mut reader, stale, continues),
            Err(Error::StaleGeneration { .. })
        ));
        reader.finish(request.source, request.token).unwrap();
        let mut diagnostic = false;
        let mut residue = false;
        let mut ended = false;
        for _ in 0..50_000 {
            match reader.step(&mut WorkBudget::new(1), &OFF).unwrap() {
                Step::Ready(Event::Other(ContinuityEvent::Pending(ReaderEvent::Source(
                    source,
                )))) => {
                    let SourceEventView::Other(TraceEvent::Diagnostic(fault)) = source.event()
                    else {
                        panic!("missing buffered diagnostic");
                    };
                    assert_eq!(fault.error, Error::Invalid("TS excess duplicate"));
                    assert!(!diagnostic);
                    diagnostic = true;
                }
                Step::Ready(Event::Other(ContinuityEvent::Residue(observation))) => {
                    assert!(diagnostic && !residue);
                    assert_eq!(observation.payload_len(), 81);
                    residue = true;
                }
                Step::End(end) => {
                    assert!(diagnostic && residue);
                    assert_eq!((end.source, end.offset), (ID, THIRD.len() as u64));
                    ended = true;
                    break;
                }
                Step::Yield | Step::Ready(Event::Other(ContinuityEvent::Source(_))) => (),
                other => panic!("unexpected step after retry: {other:?}"),
            }
        }
        assert!(ended);
    }
}
