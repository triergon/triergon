use super::*;
use crate::psi::{PMT_PROGRAM_IDENTITY, PsiCrc32};
use crate::stream::test_source;
use triergon_core::SourceCapabilities;
const BAD_DESC: &[u8] = include_bytes!("../../../../tests/data/pmt-descriptor-overrun.ts");
const BAD_NUMBER: &[u8] = include_bytes!("../../../../tests/data/pmt-multi-section-forbidden.ts");
const PARTIAL_PAT: &[u8] = include_bytes!("../../../../tests/data/pat-incomplete-version.ts");
struct Item {
    event: TraceEvent,
    context: SourceContext,
}
struct SourceRun {
    items: Vec<Item>,
    end: MediaEntityEnd,
    input: InputCursor,
}
fn source(data: &[u8], budget: &Budget) -> SourceRun {
    let run = test_source::record(data, budget, PacketFormat::Ts188, Some(data.len() as u64));
    let mut items = Vec::new();
    let mut end = None;
    for record in run.items {
        match record {
            test_source::Item::Event(event, context, _) => items.push(Item { event, context }),
            test_source::Item::End(witness) => end = Some(witness),
        }
    }
    SourceRun {
        items,
        end: end.unwrap(),
        input: run.input,
    }
}
fn view(budget: &Budget, policies: PsiCompatibilityPolicies) -> Catalogue {
    let mut v = Catalogue::new(budget.clone(), ParseLimits::default(), 1).unwrap();
    v.enable_psi_compatibility(policies).unwrap();
    v
}
fn enabled_fixture(data: &[u8]) -> (SourceRun, Catalogue) {
    let budget = Budget::new(8 * 1024 * 1024).unwrap();
    (
        source(data, &budget),
        view(&budget, PsiCompatibilityPolicies::ALL),
    )
}

fn feed(v: &mut Catalogue, item: &Item) -> Result<bool> {
    let cost = v.required_psi_compatibility_work(&item.event)?;
    v.observe_psi_compatibility(
        &item.event,
        SourceId(1),
        item.context,
        &mut WorkBudget::new(cost),
        &AtomicBool::new(false),
    )
}
fn feed_before_finish(view: &mut Catalogue, run: &SourceRun) {
    for item in &run.items {
        if !matches!(item.event, TraceEvent::Finished) {
            assert!(feed(view, item).unwrap());
        }
    }
}

fn finish(view: &mut Catalogue, run: &SourceRun) -> Result<bool> {
    let cost = view.required_psi_compatibility_finish_work().unwrap();
    view.finish_psi_compatibility(
        &run.end,
        &run.input,
        &mut WorkBudget::new(cost),
        &AtomicBool::new(false),
    )
}

fn before_rejection(v: &mut Catalogue, run: &SourceRun) -> usize {
    let index = run
        .items
        .iter()
        .position(|i| matches!(&i.event, TraceEvent::Diagnostic(f) if f.kind == FaultKind::Psi))
        .unwrap();
    for item in &run.items[..index] {
        assert!(feed(v, item).unwrap());
    }
    index
}
#[test]
fn no_policy_cannot_activate_the_operation() {
    let b = Budget::new(1024 * 1024).unwrap();
    let mut v = Catalogue::new(b, ParseLimits::default(), 1).unwrap();
    assert!(
        v.enable_psi_compatibility(PsiCompatibilityPolicies::NONE)
            .is_err()
    );
}
#[test]
fn policies_are_explicit_and_independent() {
    let only = PsiCompatibilityPolicies::one(PsiCompatibility::PmtNonzeroSection);
    assert!(only.contains(PsiCompatibility::PmtNonzeroSection));
    assert!(!only.contains(PsiCompatibility::PmtDescriptorStopsAfterStreamIdentity));
    assert!(!only.contains(PsiCompatibility::CurrentPatSectionBeforeWholeTable));
}
fn plain_refusal(view: &mut Catalogue, run: &SourceRun) -> Option<Error> {
    let cancel = AtomicBool::new(false);
    run.items.iter().find_map(|item| {
        view.observe(&item.event, &mut WorkBudget::new(1_000_000), &cancel)
            .err()
    })
}

#[test]
fn default_observe_still_refuses_the_rejected_pmt() {
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let run = source(BAD_DESC, &b);
    let mut v = Catalogue::new(b, ParseLimits::default(), 1).unwrap();
    let error = plain_refusal(&mut v, &run);
    assert_eq!(
        error,
        Some(Error::Unsupported(
            "rejected PMT requires explicit compatibility review"
        ))
    );
}
#[test]
fn enabling_does_not_change_the_default_entry_point() {
    let (run, mut v) = enabled_fixture(BAD_DESC);
    let error = plain_refusal(&mut v, &run);
    assert!(error.is_some());
    assert!(v.psi_compatibility_evidence().is_empty());
}
#[test]
fn zero_work_does_not_consume_a_source_event() {
    let (run, mut v) = enabled_fixture(PARTIAL_PAT);
    let item = &run.items[0];
    assert!(
        !v.observe_psi_compatibility(
            &item.event,
            SourceId(1),
            item.context,
            &mut WorkBudget::new(0),
            &AtomicBool::new(false)
        )
        .unwrap()
    );
    assert!(v.compatibility.as_ref().unwrap().history.is_empty());
    assert!(feed(&mut v, item).unwrap());
}
#[test]
fn cancelled_event_does_not_consume_source_or_allocate_evidence() {
    let (run, mut v) = enabled_fixture(PARTIAL_PAT);
    let item = &run.items[0];
    assert_eq!(
        v.observe_psi_compatibility(
            &item.event,
            SourceId(1),
            item.context,
            &mut WorkBudget::new(1_000_000),
            &AtomicBool::new(true)
        ),
        Err(Error::Cancelled)
    );
    assert!(v.compatibility.as_ref().unwrap().history.is_empty());
    assert!(v.psi_compatibility_evidence().is_empty());
    assert!(feed(&mut v, item).unwrap());
}
#[test]
fn foreign_pool_actual_carrier_is_refused() {
    let a = Budget::new(8 * 1024 * 1024).unwrap();
    let run = source(PARTIAL_PAT, &a);
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let mut v = view(&b, PsiCompatibilityPolicies::ALL);
    assert_eq!(feed(&mut v, &run.items[0]), Err(Error::ForeignPool));
    assert!(v.fault().is_some());
}
#[test]
fn repeated_source_ordinal_is_sticky() {
    let (run, mut v) = enabled_fixture(PARTIAL_PAT);
    assert!(feed(&mut v, &run.items[0]).unwrap());
    assert!(feed(&mut v, &run.items[0]).is_err());
    assert!(v.fault().is_some());
}
#[test]
fn changed_entity_cannot_reuse_a_source_context() {
    let (run, mut v) = enabled_fixture(PARTIAL_PAT);
    let item = &run.items[0];
    assert!(
        v.observe_psi_compatibility(
            &item.event,
            SourceId(2),
            item.context,
            &mut WorkBudget::new(1_000_000),
            &AtomicBool::new(false)
        )
        .is_err()
    );
}
#[test]
fn actual_raw_carrier_cannot_have_its_decoded_pid_replaced() {
    let (run, mut v) = enabled_fixture(PARTIAL_PAT);
    let TraceEvent::Transport(original) = &run.items[0].event else {
        panic!("carrier fixture")
    };
    let mut changed = original.clone();
    changed.pid = 4096;
    let event = TraceEvent::Transport(changed);
    assert!(
        v.observe_psi_compatibility(
            &event,
            SourceId(1),
            run.items[0].context,
            &mut WorkBudget::new(1_000_000),
            &AtomicBool::new(false)
        )
        .is_err()
    );
}
fn reject_changed_pmt(change: impl FnOnce(&mut TraceFault, &mut SourceContext)) {
    let (mut run, mut view) = enabled_fixture(BAD_DESC);
    let index = before_rejection(&mut view, &run);
    let item = &mut run.items[index];
    let TraceEvent::Diagnostic(fault) = &mut item.event else {
        panic!("diagnostic");
    };
    change(fault, &mut item.context);
    assert!(
        view.observe_psi_compatibility(
            &item.event,
            SourceId(1),
            item.context,
            &mut WorkBudget::new(1_000_000),
            &AtomicBool::new(false)
        )
        .is_err()
    );
    assert!(view.psi_compatibility_evidence().is_empty());
}
#[test]
fn a_different_real_source_error_is_not_the_enabled_policy() {
    reject_changed_pmt(|fault, _| fault.error = Error::Invalid("descriptor header"));
}
#[test]
fn a_rejection_from_another_carrier_is_not_accepted() {
    reject_changed_pmt(|fault, _| fault.location.offset = 0);
}
#[test]
fn epoch_change_does_not_relabel_the_rejected_source_section() {
    reject_changed_pmt(|_, context| context.epochs.clock = 9);
}
#[test]
fn future_diagnostic_ordinal_is_not_an_actual_consecutive_rejection() {
    reject_changed_pmt(|_, context| context.source_event_ordinal += 10);
}
#[test]
fn unsupported_source_policy_remains_a_refusal() {
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let run = source(BAD_DESC, &b);
    let mut v = view(
        &b,
        PsiCompatibilityPolicies::one(PsiCompatibility::PmtNonzeroSection),
    );
    let index = before_rejection(&mut v, &run);
    assert!(feed(&mut v, &run.items[index]).is_err());
    assert!(v.psi_compatibility_evidence().is_empty());
}
#[test]
fn a_source_section_without_its_real_transports_cannot_be_admitted() {
    let (run, mut v) = enabled_fixture(PARTIAL_PAT);
    let item = run
        .items
        .iter()
        .find(|i| matches!(i.event, TraceEvent::Section(_)))
        .unwrap();
    assert!(feed(&mut v, item).is_err());
    assert!(v.programs().is_empty());
}
#[test]
fn partial_pat_retains_source_incompleteness_and_real_demux_metadata() {
    let (run, mut v) = enabled_fixture(PARTIAL_PAT);
    feed_before_finish(&mut v, &run);
    assert!(v.has_pending_current_pat());
    assert_eq!(v.programs()[0].pcr_pid, 256);
    assert_eq!(v.streams()[0].pid, 256);
    assert!(v.psi_compatibility_evidence().iter().any(|e| matches!(
        e.source_status(),
        PsiCompatibilitySourceStatus::IncompleteCurrentPat {
            last_section_number: 1,
            ..
        }
    )));
    assert!(finish(&mut v, &run).unwrap());
    assert!(
        v.has_pending_current_pat(),
        "demux EOF must leave the source PAT partial"
    );
}
#[test]
fn original_nonzero_section_numbers_are_not_rewritten() {
    let (run, mut v) = enabled_fixture(BAD_NUMBER);
    feed_before_finish(&mut v, &run);
    let e = &v.psi_compatibility_evidence()[0];
    assert_eq!(
        (
            e.wire_header().section_number,
            e.wire_header().last_section_number
        ),
        (1, 1)
    );
    assert!(matches!(
        e.source_status(),
        PsiCompatibilitySourceStatus::RejectedPmt {
            error: Error::Invalid(PMT_PROGRAM_IDENTITY),
            ..
        }
    ));
}
#[test]
fn original_descriptor_tail_and_actual_error_location_are_retained() {
    let (run, mut v) = enabled_fixture(BAD_DESC);
    feed_before_finish(&mut v, &run);
    let e = &v.psi_compatibility_evidence()[0];
    assert_eq!(e.descriptor_stop_offset(), Some(17));
    assert_eq!(
        &e.section_bytes().as_ref()[17..23],
        &[0x0a, 8, b'e', b'n', b'g', 0]
    );
    assert!(matches!(
        e.source_status(),
        PsiCompatibilitySourceStatus::RejectedPmt {
            location: triergon_core::SourceLocation { offset: 188, .. },
            ..
        }
    ));
}
#[test]
fn end_with_unconfirmed_actual_source_diagnostic_is_not_eof() {
    let (run, mut v) = enabled_fixture(BAD_DESC);
    let _ = before_rejection(&mut v, &run);
    assert!(finish(&mut v, &run).is_err());
    assert!(!v.is_ended());
}
#[test]
fn cancelled_end_cannot_publish_a_successful_object() {
    let (run, mut v) = enabled_fixture(BAD_DESC);
    feed_before_finish(&mut v, &run);
    assert_eq!(
        v.finish_psi_compatibility(
            &run.end,
            &run.input,
            &mut WorkBudget::new(1_000_000),
            &AtomicBool::new(true)
        ),
        Err(Error::Cancelled)
    );
    assert!(!v.is_ended());
}
#[test]
fn wrong_core_cursor_cannot_supply_the_demux_terminal_witness() {
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let run = source(BAD_DESC, &b);
    let mut v = view(&b, PsiCompatibilityPolicies::ALL);
    feed_before_finish(&mut v, &run);
    let wrong = InputCursor::new(
        &b,
        SourceId(2),
        SourceCapabilities {
            length: Some(376),
            random_access: false,
        },
        4096,
    )
    .unwrap();
    assert!(
        v.finish_psi_compatibility(
            &run.end,
            &wrong,
            &mut WorkBudget::new(1_000_000),
            &AtomicBool::new(false)
        )
        .is_err()
    );
    assert!(!v.is_ended());
}
#[test]
fn exhausted_retained_history_is_explicit_and_releases_its_backings() {
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let run = source(BAD_DESC, &b);
    let before = b.used();
    let limits = ParseLimits {
        source_spans: 1,
        ..ParseLimits::default()
    };
    let mut v = Catalogue::new(b.clone(), limits, 1).unwrap();
    v.enable_psi_compatibility(PsiCompatibilityPolicies::ALL)
        .unwrap();
    let refusal = run.items.iter().find_map(|item| feed(&mut v, item).err());
    assert_eq!(
        refusal,
        Some(Error::Policy("PSI compatibility carrier history limit"))
    );
    assert!(!v.is_ended());
    drop(v);
    assert_eq!(b.used(), before);
}
#[test]
fn invalid_crc_never_activates_a_compatibility_fact() {
    let mut bytes = BAD_DESC.to_vec();
    *bytes.last_mut().unwrap() ^= 1;
    let (run, mut v) = enabled_fixture(&bytes);
    feed_before_finish(&mut v, &run);
    assert!(v.psi_compatibility_evidence().is_empty());
    assert!(v.streams().is_empty());
    assert!(run.items.iter().any(|item| matches!(&item.event, TraceEvent::Diagnostic(f) if f.error == Error::Invalid("PSI table identity/CRC"))));
}
#[test]
fn zero_terminal_work_keeps_the_witness_retryable() {
    let (run, mut v) = enabled_fixture(PARTIAL_PAT);
    feed_before_finish(&mut v, &run);
    assert!(
        !v.finish_psi_compatibility(
            &run.end,
            &run.input,
            &mut WorkBudget::new(0),
            &AtomicBool::new(false)
        )
        .unwrap()
    );
    assert!(!v.is_ended());
    assert!(finish(&mut v, &run).unwrap());
}
#[test]
fn compatibility_cannot_be_enabled_after_a_source_fact() {
    let b = Budget::new(8 * 1024 * 1024).unwrap();
    let run = source(PARTIAL_PAT, &b);
    let mut v = Catalogue::new(b, ParseLimits::default(), 1).unwrap();
    let section = run
        .items
        .iter()
        .find(|item| matches!(item.event, TraceEvent::Section(_)))
        .unwrap();
    assert!(
        v.observe(
            &section.event,
            &mut WorkBudget::new(1_000_000),
            &AtomicBool::new(false)
        )
        .unwrap()
    );
    assert!(
        v.enable_psi_compatibility(PsiCompatibilityPolicies::ALL)
            .is_err()
    );
}

/// One TS188 carrier of a complete PAT that lists only `program`.
fn pat_carrier(counter: u8, version: u8, program: u16) -> Vec<u8> {
    let [high, low] = program.to_be_bytes();
    let mut section = vec![0, 0xb0, 13, 0, 1, 0xc1 | (version << 1), 0, 0];
    section.extend([high, low, 0xf0, 0]);
    section.extend(PsiCrc32::of(&section).to_be_bytes());
    let mut carrier = vec![0x47, 0x40, 0, 0x10 | counter, 0];
    carrier.extend(section);
    carrier.resize(188, 0xff);
    carrier
}
/// The evidence records that each PAT's section adds by itself, before the source reports its
/// table. Each PAT is a version and its one program; the view selects program 1.
fn records_of_sections(pats: &[(u8, u16)]) -> Vec<usize> {
    let data: Vec<u8> = pats
        .iter()
        .zip(0..)
        .flat_map(|(&(version, program), counter)| pat_carrier(counter, version, program))
        .collect();
    let budget = Budget::new(8 * 1024 * 1024).unwrap();
    let run = source(&data, &budget);
    let mut v =
        Catalogue::new_selected_carriage(budget, ParseLimits::default(), 1, PacketFormat::Ts188)
            .unwrap();
    v.enable_psi_compatibility(PsiCompatibilityPolicies::ALL)
        .unwrap();
    let mut added = Vec::new();
    for item in &run.items {
        let before = v.evidence().len();
        assert!(feed(&mut v, item).unwrap());
        if matches!(item.event, TraceEvent::Section(_)) {
            added.push(v.evidence().len() - before);
        }
    }
    added
}
#[test]
fn only_a_repeat_of_the_selected_programs_pat_is_retained_again() {
    assert_eq!(records_of_sections(&[(0, 1), (0, 1)]), [0, 1]);
    assert_eq!(records_of_sections(&[(0, 2), (0, 2)]), [0, 0]);
    assert_eq!(records_of_sections(&[(0, 1), (1, 2), (1, 2)]), [0, 0, 0]);
    assert_eq!(records_of_sections(&[(0, 1), (1, 2), (0, 1)]), [0, 0, 1]);
}
