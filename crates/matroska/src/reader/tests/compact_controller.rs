//! Late controller debits drop a new ready leaf before the error; a read limit
//! keeps the unpublished body owner until reset.
use crate::element::control::CompactEnvelopeProgress;
use crate::reader::*;
use crate::test_kit;

fn admitted_body(pool: &Budget) -> Reader {
    let mut reader = test_kit::reader(pool, SourceId(3013), None, true, 32);
    super::admit_inline_ebml(&mut reader);
    let request = reader.request();
    reader
        .stream
        .envelope
        .range_input()
        .provide_inline(request.source, request.token, request.offset, b"abc")
        .unwrap();
    reader
}
#[test]
fn compact_controller_late_counter_overflow_drops_new_ready_leaf_before_error() {
    let pool = Budget::new(4096).unwrap();
    let baseline = pool.used();
    let mut reader = admitted_body(&pool);
    // Exercise the existing checked controller debit after real leaf completion.
    // The source bytes/header/work still pass through the actual parser.
    reader.stream.scan = Some(ScanAllowance {
        left: u64::MAX,
        read: u64::MAX,
    });
    assert!(matches!(
        reader.step(&mut WorkBudget::new(8192), &AtomicBool::new(false)),
        Err(Error::Overflow)
    ));
    assert_eq!(reader.position(), 8);
    assert!(reader.failed());
    assert_eq!(pool.used(), baseline);
    // Error priority consumed the ready owner, exactly like dropping old progress.
    // The envelope had already completed the leaf and may now request a header.
    assert!(
        matches!(reader.stream.envelope.step_typed_compact(&mut WorkBudget::new(0),&AtomicBool::new(false)).unwrap(),CompactEnvelopeProgress::Step(ParseStep::NeedInput(request)) if request.offset==8 && request.maximum==1)
    );
    reader.reset().unwrap();
    assert_eq!(pool.used(), baseline);
}
#[test]
fn compact_controller_read_limit_keeps_unpublished_body_owner_until_reset() {
    let pool = Budget::new(4096).unwrap();
    let baseline = pool.used();
    let mut reader = admitted_body(&pool);
    reader.stream.scan = Some(ScanAllowance { left: 0, read: 0 });
    assert!(matches!(
        reader.step(&mut WorkBudget::new(8192), &AtomicBool::new(false)),
        Err(Error::Limit {
            requested: 3,
            maximum: 0
        })
    ));
    assert_eq!(reader.position(), 8);
    assert!(pool.used() > baseline);
    // This failure occurred before LeafReady: do not over-clean the old body.
    reader.reset().unwrap();
    assert_eq!(pool.used(), baseline);
}
