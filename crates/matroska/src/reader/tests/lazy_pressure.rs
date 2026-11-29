//! Controller polling after an inline span allocation is rejected.
use crate::reader::*;
use crate::test_kit;

fn pressure_trace(original_workspace: bool) -> Vec<String> {
    let pool = Budget::new(65536).unwrap();
    let baseline = pool.used();
    let mut reader = test_kit::reader(&pool, SourceId(4017), None, true, 32);
    super::admit_inline_ebml(&mut reader);
    if original_workspace {
        // Conservative control: the original begin() constructs this exact
        // empty workspace. No charge, source byte or work credit is fabricated.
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
        let (label, done) = match step {
            Step::Yield => ("yield".to_owned(), false),
            Step::Backpressure(Backpressure {
                requested,
                available,
            }) => {
                assert!(requested > 0);
                assert_eq!(available, 0);
                (format!("pressure {requested} {available}"), true)
            }
            other => panic!("unexpected rejection progress {other:?}"),
        };
        rows.push(format!(
            "{label} work={} pos={} live={}",
            work.spent(),
            reader.position(),
            pool.used() - baseline
        ));
        if done {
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
fn lazy_pressure_public_poll_schedule_keeps_original_empty_workspace_descriptor() {
    let original = pressure_trace(true);
    let natural = pressure_trace(false);
    println!("LAZY_PRESSURE_ORIGINAL {original:?}");
    println!("LAZY_PRESSURE_NATURAL {natural:?}");
    assert_eq!(
        natural, original,
        "same public pressure/work/source/charge trace"
    );
}
