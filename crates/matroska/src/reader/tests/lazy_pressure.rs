//! Controller polling after an inline span allocation is rejected.
use crate::reader::*;
use crate::test_kit;

fn pressure_trace(eager: bool) -> Vec<(u64, u64, usize, Option<usize>)> {
    let pool = Budget::new(65536).unwrap();
    let baseline = pool.used();
    let mut reader = test_kit::reader(&pool, SourceId(4017), None, true, 32);
    super::admit_inline_ebml(&mut reader);
    if eager {
        crate::element::tests::lazy_body::original_empty_workspace(&mut reader.stream.envelope);
    }
    let request = reader.request();
    reader
        .stream
        .envelope
        .range_input()
        .provide_inline(request.source, request.token, request.offset, b"a")
        .unwrap();
    let blocker = pool.reserve(pool.available()).unwrap();
    let mut rows = Vec::new();
    for _ in 0..4096 {
        let mut work = WorkBudget::new(1);
        let step = reader.step(&mut work, &AtomicBool::new(false)).unwrap();
        let blocked = match step {
            Step::Yield => None,
            Step::Backpressure(Backpressure {
                requested,
                available,
            }) => {
                assert!(requested > 0);
                assert_eq!(available, 0);
                Some(requested)
            }
            other => panic!("unexpected rejection progress {other:?}"),
        };
        rows.push((
            work.spent(),
            reader.position(),
            pool.used() - baseline,
            blocked,
        ));
        if blocked.is_some() {
            assert_eq!(reader.position(), 5); // rejected promotion consumed no input
            drop(blocker);
            reader.reset().unwrap();
            drop(reader);
            assert_eq!(pool.used(), baseline);
            return rows;
        }
    }
    panic!("allocation-pressure graph walk stalled");
}

#[test]
fn lazy_workspace_keeps_pressure_requests_and_work_budget() {
    let original = pressure_trace(true);
    let natural = pressure_trace(false);
    assert_eq!(
        natural, original,
        "same public pressure/work/source/charge trace"
    );
}
