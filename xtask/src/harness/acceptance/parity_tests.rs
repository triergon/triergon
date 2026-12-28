use super::*;

fn report(target: &str, parity: &str) -> Value {
    crate::json::parse(&format!(
        r#"{{"target": "{target}", "cases": [{{"id": "a", "parity": {parity}}}]}}"#
    ))
    .unwrap()
}

#[test]
fn a_result_the_registry_does_not_settle_is_unresolved() {
    let gate = crate::gate::TARGETS[0];
    let contract = crate::json::parse("{}").unwrap();
    let open = |target: &str, parity: &str| unresolved_parity(&contract, &report(target, parity));
    let settled = Ok(Vec::new());
    for parity in [
        r#"{"status": "pass", "source_timing_status": "pass"}"#,
        r#"{"status": "listed"}"#,
        r#"{"status": "listed-unpinned"}"#,
        r#"{"status": "skipped"}"#,
    ] {
        assert_eq!(open(gate, parity), settled, "{parity}");
    }
    for (parity, status) in [
        (
            r#"{"status": "pass", "source_timing_status": "mismatch"}"#,
            "pass",
        ),
        (r#"{"status": "pass"}"#, "pass"),
        (r#"{"status": "mismatch"}"#, "mismatch"),
        (r#"{"status": "unpinned"}"#, "unpinned"),
        ("{}", "no parity"),
    ] {
        assert_eq!(
            open(gate, parity),
            Ok(vec![format!("a ({status})")]),
            "{parity}"
        );
    }
    // Pins are recorded for the gate's targets alone.
    let unpinned = r#"{"status": "unpinned"}"#;
    assert_eq!(open("unqualified-x86_64", unpinned), settled);
    let declared = crate::json::parse(&format!(
        r#"{{"unpinned_targets": [{{"id": "a", "targets": ["{gate}"], "reason": "r"}}]}}"#
    ))
    .unwrap();
    assert_eq!(
        unresolved_parity(&declared, &report(gate, unpinned)),
        settled
    );
    // An oracle comparison has no source timing.
    let oracle = crate::json::parse(r#"{"oracle": {}}"#).unwrap();
    assert_eq!(
        unresolved_parity(&oracle, &report(gate, r#"{"status": "pass"}"#)),
        settled
    );
    let empty = crate::json::parse(&format!(r#"{{"target": "{gate}", "cases": []}}"#)).unwrap();
    assert!(unresolved_parity(&contract, &empty).is_err());
}
