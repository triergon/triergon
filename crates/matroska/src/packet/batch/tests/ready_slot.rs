//! The ready slot: hidden owners, exact work until a synchronous take, poisoning
//! and configuration changes before publication.
use super::*;

#[test]
fn packet_ready_layout() {
    println!(
        "PACKET_READY_LAYOUT reader={} batch={} event={} batch_result={} compact_result={}",
        size_of::<crate::Reader>(),
        size_of::<PacketBatchJob>(),
        size_of::<crate::reader::Event>(),
        size_of::<Result<ParseStep<TypedPacket>>>(),
        size_of::<Result<ParseStep<()>>>()
    );
}

#[test]
fn cancellation_observed_by_ready_poll_poisoning_cannot_be_bypassed_by_take() {
    let pool = Budget::new(128 * 1024).unwrap();
    let baseline = pool.used();
    let config = seed_configuration(&pool, &[]);
    let source = SharedBytes::copy_from_slice(&pool, &[0x81, 0, 0, 0x80, b'V']).unwrap();
    let mut job = batch(source, true, 0, config, &pool);
    let used = pool.used();
    assert!(matches!(
        job.step_ready(None, &mut WorkBudget::new(7), &AtomicBool::new(false))
            .unwrap(),
        ParseStep::Event(())
    ));
    assert!(matches!(
        job.step_ready(None, &mut WorkBudget::new(0), &AtomicBool::new(true)),
        Err(Error::Cancelled)
    ));
    assert!(matches!(
        job.take_ready(),
        Err(Error::Invalid(
            "packet batch requires replacement after error"
        ))
    ));
    assert_eq!(pool.used(), used);
    assert_owners_visible(&job, &pool);
    drop(job);
    assert_eq!(pool.used(), baseline);
}

#[test]
fn premature_take_poisoning_preserves_the_exact_source_until_drop() {
    let pool = Budget::new(128 * 1024).unwrap();
    let baseline = pool.used();
    let config = seed_configuration(&pool, &[]);
    let source = SharedBytes::copy_from_slice(&pool, &[0x81, 0, 0, 0x80, b'V']).unwrap();
    let mut job = batch(source, true, 0, config, &pool);
    let used = pool.used();
    assert!(matches!(
        job.take_ready(),
        Err(Error::Invalid("packet is not ready"))
    ));
    assert_eq!(pool.used(), used);
    assert!(matches!(
        job.step_ready(None, &mut WorkBudget::new(7), &AtomicBool::new(false)),
        Err(Error::Invalid(
            "packet batch requires replacement after error"
        ))
    ));
    assert_owners_visible(&job, &pool);
    drop(job);
    assert_eq!(pool.used(), baseline);
}

#[test]
fn recovery_prefix_still_drops_early_video_and_keeps_unknown_second_lace() {
    let pool = Budget::new(128 * 1024).unwrap();
    let baseline = pool.used();
    let config = seed_configuration(&pool, &[]);
    let source = SharedBytes::copy_from_slice(&pool, &[0x81, 0, 0, 0x84, 1, b'A', b'B']).unwrap();
    let mut job = batch(source, true, 0, config, &pool);
    let mut packets = Vec::new();
    let mut finished = false;
    for _ in 0..1000 {
        let mut work = WorkBudget::new(1);
        match job
            .step_ready(
                Some(RecoveryCutoff {
                    lower_ns: 1,
                    block_start_ticks: None,
                }),
                &mut work,
                &AtomicBool::new(false),
            )
            .unwrap()
        {
            ParseStep::Yield => (),
            ParseStep::Event(()) => packets.push(job.take_ready().unwrap()),
            ParseStep::Finished => {
                finished = true;
                break;
            }
            other => panic!("recovery readiness: {other:?}"),
        }
        assert!(work.spent() <= 1);
    }
    assert!(finished);
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].packet.data.as_ref(), b"B");
    assert_eq!(packets[0].packet.pts_ns, None);
    assert_eq!(packets[0].packet.timing.frame, 1);
    drop((job, packets));
    assert_eq!(pool.used(), baseline);
}
