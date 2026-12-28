use super::*;
use crate::SourceEpochs;
use crate::compat::pes::PacketCompletion;
use crate::stream::TransportStream;
use crate::stream::test_source::{Item, Run, new_source, record};
use triergon_core::{Bytes, InputRequest, InputWindow, SourceCapabilities, SourceFailure, Step};
macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!("../../../../tests/data/", $name))
    };
}

const BAD_CRC: &[u8] = fixture!("psi-crc-invalid.ts");
const BASIC: &[u8] = fixture!("ts188-basic.ts");
const INACTIVE: &[u8] = fixture!("psi-pending-not-current.ts");
fn source(data: &[u8], budget: &Budget) -> Run {
    source_in_format(data, budget, PacketFormat::Ts188)
}

fn source_in_format(data: &[u8], budget: &Budget, format: PacketFormat) -> Run {
    record(data, budget, format, None)
}
fn view(b: &Budget) -> PacketCompletion {
    PacketCompletion::new(b.clone(), ParseLimits::default(), 1).unwrap()
}
fn feed(v: &mut PacketCompletion, item: &Item, input: &mut InputCursor) -> Result<bool> {
    let cancel = AtomicBool::new(false);
    match item {
        Item::Event(e, c, origin) => {
            let work = v.required_work(e)?;
            v.observe_traced(e, origin, *c, &mut WorkBudget::new(work), &cancel)
        }
        Item::End(end) => {
            let work = v.required_end_work()?;
            v.seal_physical_end(end, input, &mut WorkBudget::new(work), &cancel)
        }
    }
}
fn observe(
    view: &mut PacketCompletion,
    event: &TraceEvent,
    source: SourceId,
    context: SourceContext,
) -> Result<bool> {
    view.observe(
        event,
        source,
        context,
        &mut WorkBudget::new(1_000_000),
        &AtomicBool::new(false),
    )
}
fn all(v: &mut PacketCompletion, run: &mut Run) -> Result<()> {
    for item in &run.items {
        assert!(feed(v, item, &mut run.input)?);
    }
    Ok(())
}
fn admitted(data: &[u8], budget: &Budget) -> (PacketCompletion, Run) {
    let mut run = source(data, budget);
    let mut completion = view(budget);
    all(&mut completion, &mut run).unwrap();
    (completion, run)
}
fn finish(
    v: &mut PacketCompletion,
    input: &mut InputCursor,
) -> Result<Option<NoMediaConfirmation>> {
    let work = v.required_end_work()?;
    v.confirm_no_media(input, &mut WorkBudget::new(work), &AtomicBool::new(false))
}
/// PMT sections assembled on the PAT's PMT PIDs.
fn pmt_sections(v: &PacketCompletion) -> usize {
    v.routes.as_slice().iter().map(|route| route.sections).sum()
}
fn first_event(run: &Run) -> (&TraceEvent, &SourceContext, &TraceOrigin) {
    let Item::Event(event, context, origin) = &run.items[0] else {
        panic!("first source event");
    };
    (event, context, origin)
}
fn first(run: &Run) -> (&TransportPacket, SourceContext) {
    let (event, context, _) = first_event(run);
    let TraceEvent::Transport(packet) = event else {
        panic!("first source carrier");
    };
    (packet, *context)
}
fn bad_crc_view() -> (Budget, Run, PacketCompletion) {
    let budget = Budget::new(8 * 1024 * 1024).unwrap();
    let run = source(BAD_CRC, &budget);
    let completion = view(&budget);
    (budget, run, completion)
}
#[test]
fn control_completion_requires_the_same_cursor_and_parser_at_end() {
    let budget = Budget::new(8 * 1024 * 1024).unwrap();
    let mut original = source(BAD_CRC, &budget);
    let mut replacement = source(BAD_CRC, &budget);
    assert_eq!(original.input.source(), replacement.input.source());
    assert_eq!(original.input.position(), replacement.input.position());
    let mut completion = view(&budget);
    for item in &original.items {
        if matches!(item, Item::End(_)) {
            break;
        }
        assert!(feed(&mut completion, item, &mut original.input).unwrap());
    }
    let replacement_end = replacement
        .items
        .iter()
        .find(|item| matches!(item, Item::End(_)))
        .unwrap();
    assert!(feed(&mut completion, replacement_end, &mut replacement.input).is_err());
    assert!(completion.confirmation().is_none());
    let original_end = original
        .items
        .iter()
        .find(|item| matches!(item, Item::End(_)))
        .unwrap();
    assert!(feed(&mut completion, original_end, &mut original.input).unwrap());
    let replacement_finished = replacement.items.last().unwrap();
    assert!(
        feed(
            &mut completion,
            replacement_finished,
            &mut replacement.input
        )
        .is_err()
    );
    assert!(
        feed(
            &mut completion,
            original.items.last().unwrap(),
            &mut original.input
        )
        .unwrap()
    );
    assert!(
        finish(&mut completion, &mut original.input)
            .unwrap()
            .is_some()
    );
}

#[test]
fn original_control_only_bytes_complete_without_a_pes_scope() {
    for data in [
        BAD_CRC,
        INACTIVE,
        fixture!("psi-pointer-overrun.ts").as_slice(),
        fixture!("psi-length-over-policy.ts").as_slice(),
        fixture!("pat-incomplete-version.ts").as_slice(),
        fixture!("pat-network-pid-not-track.ts").as_slice(),
        fixture!("psi-pointer-finishes-old-starts-new.ts").as_slice(),
        fixture!("psi-two-sections-one-payload.ts").as_slice(),
        fixture!("pmt-descriptor-overrun.ts").as_slice(),
        fixture!("pmt-multi-section-forbidden.ts").as_slice(),
        fixture!("psi-stuffing-tail-invalid.ts").as_slice(),
        fixture!("psi-truncated-eof.ts").as_slice(),
    ] {
        let b = Budget::new(8 * 1024 * 1024).unwrap();
        let (mut v, mut run) = admitted(data, &b);
        let confirmation = finish(&mut v, &mut run.input).unwrap().unwrap();
        assert_eq!(confirmation.source_bytes(), data.len() as u64);
        assert_eq!(confirmation.physical_carriers(), data.len() / 188);
        for evidence in v.carriers.as_slice() {
            let p = &evidence.packet;
            assert_eq!(
                p.source.as_ref(),
                &data[p.source_offset as usize..p.source_offset as usize + 188]
            );
        }
    }
}

#[test]
fn atomic_pat_sections_prove_control_only_without_creating_a_scope() {
    let data = fixture!("pat-atomic-two-sections.ts");
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let (mut completion, mut run) = admitted(data, &b);
    let confirmation = finish(&mut completion, &mut run.input).unwrap().unwrap();
    assert_eq!(confirmation.physical_carriers(), 3);
    assert_eq!(completion.pat_facts, 2);
    assert_eq!(pmt_sections(&completion), 1);
}

#[test]
fn pmt_version_wrap_and_retyping_are_control_facts_without_media() {
    let data = fixture!("pmt-version-wrap-retypes-pid.ts");
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let mut run = source(data, &b);
    let maps: Vec<_> = run
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Event(
                TraceEvent::ProgramMap {
                    map, active: true, ..
                },
                _,
                _,
            ) => Some((map.header.version, map.streams.as_slice()[0].stream_type)),
            _ => None,
        })
        .collect();
    assert_eq!(maps, [(31, 0x1b), (0, 0x24)]);
    let mut completion = view(&b);
    all(&mut completion, &mut run).unwrap();
    let confirmation = finish(&mut completion, &mut run.input).unwrap().unwrap();
    assert_eq!(confirmation.physical_carriers(), 3);
    assert_eq!(pmt_sections(&completion), 2);
    assert_eq!(completion.diagnostics, 0);
}

#[test]
fn opaque_pmt_descriptors_remain_original_control_bytes() {
    let data = fixture!("pmt-opaque-language-descriptors.ts");
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let (mut completion, mut run) = admitted(data, &b);
    let confirmation = finish(&mut completion, &mut run.input).unwrap().unwrap();
    assert_eq!(confirmation.physical_carriers(), 2);
    assert_eq!(pmt_sections(&completion), 1);
    assert_eq!(
        completion.carriers.as_slice()[1].packet.source.as_ref(),
        &data[188..]
    );
    assert_eq!(completion.diagnostics, 0);
}

#[test]
fn storage_pressure_cannot_become_a_no_media_confirmation() {
    let (b, run, mut completion) = bad_crc_view();
    let (event, context, _) = first_event(&run);
    let before = b.used();
    let pressure = b.reserve(b.available()).unwrap();
    let work = completion.required_work(event).unwrap();
    assert!(matches!(
        completion.observe(
            event,
            SourceId(1),
            *context,
            &mut WorkBudget::new(work),
            &AtomicBool::new(false)
        ),
        Err(Error::Backpressure { .. })
    ));
    assert!(completion.confirmation().is_none());
    drop(pressure);
    assert!(completion.fault.is_some());
    assert!(
        completion
            .observe(
                event,
                SourceId(1),
                *context,
                &mut WorkBudget::new(work),
                &AtomicBool::new(false)
            )
            .is_err()
    );
    drop(completion);
    assert_eq!(b.used(), before);
}
#[test]
fn inactive_pat_association_stays_inactive_and_raw() {
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let (mut v, mut run) = admitted(INACTIVE, &b);
    finish(&mut v, &mut run.input).unwrap().unwrap();
    // The PAT is not current, and its PMT PID still has a route from it.
    assert_eq!(v.pat_facts, 1);
    assert_eq!(v.routes.as_slice()[0].association, 0);
    assert_eq!(pmt_sections(&v), 1);
}
#[test]
fn zero_event_work_is_unconsumed_and_retryable() {
    let (_budget, run, mut v) = bad_crc_view();
    let (e, c, _) = first_event(&run);
    assert!(
        !v.observe(
            e,
            SourceId(1),
            *c,
            &mut WorkBudget::new(0),
            &AtomicBool::new(false)
        )
        .unwrap()
    );
    assert!(v.carriers.is_empty());
    let cost = v.required_work(e).unwrap();
    assert!(
        v.observe(
            e,
            SourceId(1),
            *c,
            &mut WorkBudget::new(cost),
            &AtomicBool::new(false)
        )
        .unwrap()
    );
}
#[test]
fn cancellation_before_event_cannot_allocate_or_consume() {
    let (b, run, mut v) = bad_crc_view();
    let (e, c, _) = first_event(&run);
    let before = b.used();
    assert_eq!(
        v.observe(
            e,
            SourceId(1),
            *c,
            &mut WorkBudget::new(1_000_000),
            &AtomicBool::new(true)
        ),
        Err(Error::Cancelled)
    );
    assert_eq!(b.used(), before);
    assert!(v.carriers.is_empty());
}
#[test]
fn foreign_pool_carrier_cannot_be_a_source_witness() {
    let a = Budget::new(8 * 1024 * 1024).unwrap();
    let run = source(BAD_CRC, &a);
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let mut v = view(&b);
    let (e, c, _) = first_event(&run);
    assert_eq!(observe(&mut v, e, SourceId(1), *c), Err(Error::ForeignPool));
}
#[test]
fn decoded_pid_cannot_replace_actual_wire_pid() {
    let (_budget, run, mut v) = bad_crc_view();
    let (p, c) = first(&run);
    let mut p = p.clone();
    p.pid = 4096;
    assert!(observe(&mut v, &TraceEvent::Transport(p), SourceId(1), c).is_err());
}
#[test]
fn decoded_payload_cannot_replace_physical_bytes() {
    let (budget, run, mut v) = bad_crc_view();
    let (p, c) = first(&run);
    let mut p = p.clone();
    p.payload = Some(Bytes::copy_from_slice(&budget, b"different").unwrap());
    assert!(observe(&mut v, &TraceEvent::Transport(p), SourceId(1), c).is_err());
}
#[test]
fn a_section_must_be_the_payload_of_its_carriers() {
    let budget = Budget::new(8 * 1024 * 1024).unwrap();
    let (completion, run) = admitted(BASIC, &budget);
    let mut carriers = completion.carriers.as_slice().to_vec();
    let section = run
        .items
        .iter()
        .find_map(|item| match item {
            Item::Event(TraceEvent::Section(section), _, _) => Some(section),
            _ => None,
        })
        .unwrap();
    let cancel = AtomicBool::new(false);
    let mut held = 0;
    let count = |_: &ObservedCarrier| {
        held += 1;
        Ok(())
    };
    confirm_section(section, &carriers, &cancel, count).unwrap();
    assert_eq!(held, 1);
    assert_eq!(
        confirm_section(section, &[], &cancel, |_| Ok(())),
        Err(Error::Invalid("section source range has no carrier"))
    );
    let holder = carriers
        .iter_mut()
        .find(|carrier| carrier.packet.pid == section.pid())
        .unwrap();
    let mut payload = holder.packet.payload.as_deref().unwrap().to_vec();
    for byte in &mut payload {
        *byte ^= 0xff;
    }
    holder.packet.payload = Some(Bytes::copy_from_slice(&budget, &payload).unwrap());
    assert_eq!(
        confirm_section(section, &carriers, &cancel, |_| Ok(())),
        Err(Error::Invalid("section differs from its carrier's payload"))
    );
}
#[test]
fn repeated_source_ordinal_is_sticky() {
    let (_budget, mut run, mut v) = bad_crc_view();
    feed(&mut v, &run.items[0], &mut run.input).unwrap();
    assert!(feed(&mut v, &run.items[0], &mut run.input).is_err());
    assert!(v.fault.is_some());
}
#[test]
fn foreign_entity_is_not_the_original_source() {
    let (_budget, run, mut v) = bad_crc_view();
    let (e, c, _) = first_event(&run);
    assert!(observe(&mut v, e, SourceId(2), *c).is_err());
}
#[test]
fn missing_physical_carrier_cannot_be_empty_completion() {
    let (_budget, mut run, mut v) = bad_crc_view();
    let (event, c, origin) = first_event(&run);
    let TraceEvent::Transport(p) = event else {
        panic!("first carrier")
    };
    let mut shifted = p.clone();
    shifted.source_offset += 188;
    shifted.payload_source_offset += 188;
    v.observe_traced(
        &TraceEvent::Transport(shifted),
        origin,
        *c,
        &mut WorkBudget::new(1_000_000),
        &AtomicBool::new(false),
    )
    .unwrap();
    for item in &run.items {
        if matches!(item, Item::End(_) | Item::Event(TraceEvent::Finished, _, _)) {
            feed(&mut v, item, &mut run.input).unwrap();
        }
    }
    assert!(finish(&mut v, &mut run.input).is_err());
    assert!(v.confirmation().is_none());
}
#[test]
fn actual_nonempty_source_pes_requires_real_scoped_observer() {
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let (mut v, mut run) = admitted(BASIC, &b);
    assert!(v.empty_refusal().is_some());
    assert!(finish(&mut v, &mut run.input).is_err());
}

#[test]
fn admitted_carriers_without_a_control_only_proof_fail_completion() {
    for (case, data) in [
        (
            "unknown PES PID",
            fixture!("packet-completion-v1/unknown-pid-pes-after-pat-control.ts").as_slice(),
        ),
        (
            "unknown continuation",
            fixture!("packet-completion-v1/unknown-pid-continuation-after-control.ts").as_slice(),
        ),
        (
            "media after inactive PAT",
            fixture!("packet-completion-v1/inactive-pat-then-unrouted-pes.ts").as_slice(),
        ),
        (
            "unfinished PMT",
            fixture!("packet-completion-v1/pmt-control-truncated-section.ts").as_slice(),
        ),
        (
            "physical truncated tail",
            fixture!("packet-completion-v1/physical-truncated-tail.ts").as_slice(),
        ),
    ] {
        let budget = Budget::new(8 * 1024 * 1024).unwrap();
        let (mut completion, mut run) = admitted(data, &budget);
        assert!(finish(&mut completion, &mut run.input).is_err(), "{case}");
        assert!(completion.confirmation().is_none(), "{case}");
    }
}

#[test]
fn pmt_pid_requires_an_actual_control_section_start() {
    for data in [
        fixture!("packet-completion-v1/pes-on-declared-pmt-pid.ts").as_slice(),
        fixture!("packet-completion-v1/unanchored-pmt-control.ts").as_slice(),
    ] {
        let budget = Budget::new(8 * 1024 * 1024).unwrap();
        let mut run = source(data, &budget);
        let mut completion = view(&budget);
        assert!(all(&mut completion, &mut run).is_err());
        assert!(completion.confirmation().is_none());
    }
}

#[test]
fn rejected_transport_and_malformed_pes_cannot_confirm_no_media() {
    for data in [
        fixture!("transport-afc-reserved.ts").as_slice(),
        fixture!("transport-adaptation-overrun.ts").as_slice(),
        fixture!("pes-optional-header-overrun.ts").as_slice(),
        fixture!("pes-start-prefix-invalid.ts").as_slice(),
        fixture!("packet-completion-v1/tei-rejected-control.ts").as_slice(),
    ] {
        let budget = Budget::new(8 * 1024 * 1024).unwrap();
        let mut run = source(data, &budget);
        let mut completion = view(&budget);
        let admission = all(&mut completion, &mut run);
        assert!(admission.is_err() || finish(&mut completion, &mut run.input).is_err());
        assert!(completion.confirmation().is_none());
    }
}

#[test]
fn later_transport_failure_with_same_eof_token_remains_failure() {
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let (mut v, mut run) = admitted(BAD_CRC, &b);
    let token = run.input.token();
    let position = run.input.position();
    run.input
        .fail(SourceId(1), token, SourceFailure::Transport)
        .unwrap();
    assert_eq!(run.input.token(), token);
    assert_eq!(run.input.position(), position);
    assert_eq!(finish(&mut v, &mut run.input), Err(Error::Transport));
    assert!(v.confirmation().is_none());
}
#[test]
fn cancellation_after_end_does_not_publish_a_confirmation() {
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let (mut v, mut run) = admitted(BAD_CRC, &b);
    assert_eq!(
        v.confirm_no_media(
            &mut run.input,
            &mut WorkBudget::new(1_000_000),
            &AtomicBool::new(true)
        ),
        Err(Error::Cancelled)
    );
    assert!(v.confirmation().is_none());
    assert!(finish(&mut v, &mut run.input).unwrap().is_some());
}
#[test]
fn actual_other_core_cursor_cannot_supply_end() {
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let (mut v, _run) = admitted(BAD_CRC, &b);
    let mut other = InputCursor::new(
        &b,
        SourceId(2),
        SourceCapabilities {
            length: Some(188),
            random_access: false,
        },
        4096,
    )
    .unwrap();
    assert!(finish(&mut v, &mut other).is_err());
}
#[test]
fn another_request_on_the_same_cursor_cannot_complete_the_first() {
    let (_budget, mut run, mut view) = bad_crc_view();
    let end = run
        .items
        .iter()
        .find_map(|item| match item {
            Item::End(end) => Some(end.clone()),
            Item::Event(..) => None,
        })
        .unwrap();
    let old_token = run.input.token();
    run.input
        .continue_source(
            end.location.source,
            SourceCapabilities {
                length: Some(end.location.offset),
                random_access: true,
            },
        )
        .unwrap();
    let request = run.input.request_range(end.location.offset).unwrap();
    run.input.finish(request.source, request.token).unwrap();
    assert_eq!(old_token.generation(), request.token.generation());
    assert_ne!(old_token, request.token);

    assert!(feed(&mut view, &run.items[0], &mut run.input).unwrap());
    let Item::Event(event, context, origin) = &run.items[1] else {
        panic!("expected a second observed control event");
    };
    // Hold the issuer and all other facts constant to exercise the token check.
    let mut later_origin = origin.clone();
    later_origin.token = request.token;
    let mut work = WorkBudget::new(u64::MAX);
    let cancel = AtomicBool::new(false);
    assert_eq!(
        view.observe_traced(event, &later_origin, *context, &mut work, &cancel),
        Err(Error::Invalid("packet completion trace source mismatch"))
    );
    for item in run
        .items
        .iter()
        .skip(1)
        .take_while(|item| !matches!(item, Item::End(_)))
    {
        assert!(feed(&mut view, item, &mut run.input).unwrap());
    }

    let mut later_end = end;
    later_end.token = request.token;
    assert_eq!(
        view.seal_physical_end(&later_end, &mut run.input, &mut work, &cancel),
        Err(Error::Invalid(
            "packet completion actual core/framer End mismatch"
        ))
    );
    assert!(view.physical_end.is_none());
}

#[test]
fn source_finished_without_actual_physical_end_is_refused() {
    let (_budget, mut run, mut v) = bad_crc_view();
    let item = run
        .items
        .iter()
        .find(|i| matches!(i, Item::Event(TraceEvent::Finished, _, _)))
        .unwrap();
    assert!(feed(&mut v, item, &mut run.input).is_err());
}
fn waiting_for_source_tail(
    budget: &Budget,
    length: Option<u64>,
) -> (PacketCompletion, TransportStream, InputCursor, InputRequest) {
    let (mut stream, mut input) = new_source(budget, PacketFormat::Ts188, length);
    let mut completion = view(budget);
    let cancel = AtomicBool::new(false);
    let mut ordinal = 0;
    let mut supplied = false;
    for _ in 0..500_000 {
        match stream
            .poll(&mut input, &mut WorkBudget::new(17), &cancel)
            .unwrap()
        {
            Step::Ready(event) => {
                let context = SourceContext {
                    source_event_ordinal: ordinal,
                    epochs: stream.source_epochs(),
                    byte_run_epoch: None,
                };
                ordinal += 1;
                let cost = completion.required_work(&event).unwrap();
                completion
                    .observe(
                        &event,
                        SourceId(1),
                        context,
                        &mut WorkBudget::new(cost),
                        &cancel,
                    )
                    .unwrap();
            }
            Step::Yield => {}
            Step::NeedInput(request) if supplied => return (completion, stream, input, request),
            Step::NeedInput(request) => {
                let bytes = Bytes::copy_from_slice(budget, BAD_CRC).unwrap();
                input
                    .provide(
                        &InputWindow::new(request.source, request.token, request.offset, bytes)
                            .unwrap(),
                    )
                    .unwrap();
                supplied = true;
            }
            Step::End(_) => panic!("source has not established physical end"),
        }
    }
    panic!("source did not reach the next input request");
}

#[test]
fn advertised_length_and_drained_bytes_are_not_eof() {
    for length in [None, Some(188)] {
        let budget = Budget::new(8 * 1024 * 1024).unwrap();
        let (mut completion, _stream, mut input, _) = waiting_for_source_tail(&budget, length);
        assert!(finish(&mut completion, &mut input).is_err());
        assert!(completion.confirmation().is_none());
    }
}
#[test]
fn source_finished_is_required_after_sealed_physical_end() {
    let (_budget, mut run, mut v) = bad_crc_view();
    for item in &run.items {
        if matches!(item, Item::Event(TraceEvent::Finished, _, _)) {
            break;
        }
        feed(&mut v, item, &mut run.input).unwrap();
    }
    assert!(finish(&mut v, &mut run.input).is_err());
}
#[test]
fn zero_end_and_terminal_work_is_retryable() {
    let (_budget, mut run, mut v) = bad_crc_view();
    for item in &run.items {
        if let Item::End(end) = item {
            assert!(
                !v.seal_physical_end(
                    end,
                    &mut run.input,
                    &mut WorkBudget::new(0),
                    &AtomicBool::new(false)
                )
                .unwrap()
            );
            assert!(v.physical_end.is_none());
        }
        feed(&mut v, item, &mut run.input).unwrap();
    }
    assert!(
        v.confirm_no_media(
            &mut run.input,
            &mut WorkBudget::new(0),
            &AtomicBool::new(false)
        )
        .unwrap()
        .is_none()
    );
    assert!(v.confirmation().is_none());
    assert!(finish(&mut v, &mut run.input).unwrap().is_some());
}
fn seal_recorded_end(completion: &mut PacketCompletion, run: &mut Run) -> Result<bool> {
    let end = run
        .items
        .iter()
        .find_map(|item| match item {
            Item::End(end) => Some(end),
            Item::Event(..) => None,
        })
        .unwrap();
    completion.seal_physical_end(
        end,
        &mut run.input,
        &mut WorkBudget::new(1_000_000),
        &AtomicBool::new(false),
    )
}

#[test]
fn duplicate_end_and_confirmation_cannot_replay_completion() {
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let (mut v, mut run) = admitted(BAD_CRC, &b);
    assert!(seal_recorded_end(&mut v, &mut run).is_err());
    finish(&mut v, &mut run.input).unwrap().unwrap();
    assert!(finish(&mut v, &mut run.input).is_err());
}
#[test]
fn bounded_retained_history_releases_all_new_backings() {
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let mut run = source(INACTIVE, &b);
    let before = b.used();
    let mut v = PacketCompletion::new(
        b.clone(),
        ParseLimits {
            source_spans: 1,
            ..ParseLimits::default()
        },
        1,
    )
    .unwrap();
    assert!(all(&mut v, &mut run).is_err());
    drop(v);
    assert_eq!(b.used(), before);
}
#[test]
fn foreign_epoch_context_cannot_relabel_real_end() {
    let (_budget, mut run, mut v) = bad_crc_view();
    let (p, mut c) = first(&run);
    c.epochs = SourceEpochs {
        clock: 9,
        configuration: 9,
    };
    v.observe(
        &TraceEvent::Transport(p.clone()),
        SourceId(1),
        c,
        &mut WorkBudget::new(1_000_000),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(seal_recorded_end(&mut v, &mut run).is_err());
}
#[test]
fn real_transport_failure_before_core_end_is_not_eof() {
    let budget = Budget::new(8 * 1024 * 1024).unwrap();
    let (mut v, mut stream, mut input, request) = waiting_for_source_tail(&budget, None);
    input
        .fail(request.source, request.token, SourceFailure::Transport)
        .unwrap();
    assert!(matches!(
        stream.poll(
            &mut input,
            &mut WorkBudget::new(4096),
            &AtomicBool::new(false)
        ),
        Err(Error::Transport)
    ));
    assert!(finish(&mut v, &mut input).is_err());
    assert!(v.confirmation().is_none());
}
#[test]
fn changed_prefix_cannot_replace_original_physical_source() {
    let budget = Budget::new(8 * 1024 * 1024).unwrap();
    let format = PacketFormat::M2ts192;
    let mut run = source_in_format(M2TS, &budget, format);
    let Item::Event(event, context, origin) = &mut run.items[0] else {
        panic!("expected an issued carrier");
    };
    let TraceEvent::Transport(packet) = event else {
        panic!("expected a transport packet");
    };
    packet.prefix = Some(Bytes::copy_from_slice(&budget, &[255, 254, 253, 252]).unwrap());
    let mut completion =
        PacketCompletion::new_for_format(budget, ParseLimits::default(), 1, format).unwrap();
    let work = completion.required_work(event).unwrap();
    assert!(
        completion
            .observe_traced(
                event,
                origin,
                *context,
                &mut WorkBudget::new(work),
                &AtomicBool::new(false)
            )
            .is_err()
    );
    assert!(completion.carriers.is_empty());
}

#[test]
fn rejected_carrier_from_foreign_pool_cannot_escape_backing() {
    let a = Budget::new(8 * 1024 * 1024).unwrap();
    let run = source(fixture!("transport-afc-reserved.ts"), &a);
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let mut v = view(&b);
    let item = run
        .items
        .iter()
        .find(|i| matches!(i,Item::Event(TraceEvent::Diagnostic(f), _, _) if f.rejected.is_some()))
        .unwrap();
    let Item::Event(event, context, _) = item else {
        panic!("actual rejection")
    };
    assert_eq!(
        observe(&mut v, event, SourceId(1), *context),
        Err(Error::ForeignPool)
    );
}

const M2TS: &[u8] = fixture!("m2ts192-opaque-prefix.m2ts");

/// The first M2TS carrier of `data` observed by a fresh M2TS completion.
fn observe_first_m2ts(budget: &Budget, run: &Run) -> PacketCompletion {
    let mut v = PacketCompletion::new_for_format(
        budget.clone(),
        ParseLimits::default(),
        1,
        PacketFormat::M2ts192,
    )
    .unwrap();
    let (e, c, origin) = first_event(run);
    let n = v.required_work(e).unwrap();
    assert_eq!(n, 192 * 512 + 16384);
    assert!(
        v.observe_traced(
            e,
            origin,
            *c,
            &mut WorkBudget::new(n),
            &AtomicBool::new(false)
        )
        .unwrap()
    );
    v
}

#[test]
fn explicit_packet_format_charges_physical_192_and_retains_prefix() {
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let run = source_in_format(M2TS, &b, PacketFormat::M2ts192);
    let v = observe_first_m2ts(&b, &run);
    assert_eq!(
        v.carriers.as_slice()[0].packet.source.as_ref(),
        &M2TS[..192]
    );
}

#[test]
fn caller_alias_keeps_full_charge_after_view_and_source_drop() {
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let baseline = b.used();
    let run = source_in_format(M2TS, &b, PacketFormat::M2ts192);
    let v = observe_first_m2ts(&b, &run);
    let held = v.carriers.as_slice()[0].packet.source.clone();
    drop(v);
    drop(run);
    assert!(b.used() >= baseline + held.retained_capacity());
    assert_eq!(held.as_ref(), &M2TS[..192]);
    drop(held);
    assert_eq!(b.used(), baseline);
}

#[test]
fn a_configured_completion_carrier_bound_is_a_policy() {
    let budget = Budget::new(8 * 1024 * 1024).unwrap();
    let mut run = source(BASIC, &budget);
    let limits = ParseLimits {
        source_spans: 1,
        ..ParseLimits::default()
    };
    let mut view = PacketCompletion::new(budget, limits, 1).unwrap();
    assert_eq!(
        all(&mut view, &mut run),
        Err(Error::Policy("packet completion physical-carrier limit"))
    );
}
