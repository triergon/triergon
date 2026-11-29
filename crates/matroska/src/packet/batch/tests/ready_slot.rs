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
fn ready_slot_keeps_hidden_owner_and_exact_seven_units_until_synchronous_take() {
    for quantum in [1, 2, 7, 8192] {
        let pool = Budget::new(128 * 1024).unwrap();
        let baseline = pool.used();
        let config = seed_configuration(&pool, &[]);
        let source = hidden_packet_source(&pool);
        let pointer = source[4..].as_ptr();
        let capacity = source.retained_capacity();
        let mut job = batch(source, true, 5, config, &pool);
        let blocker = pool.reserve(pool.available()).unwrap();
        let used = pool.used();
        let cancel = AtomicBool::new(false);
        assert!(matches!(
            job.step_ready(None, &mut WorkBudget::new(0), &cancel)
                .unwrap(),
            ParseStep::Yield
        ));
        let mut spent = 0;
        let mut ready = false;
        for _ in 0..100 {
            let mut work = WorkBudget::new(quantum);
            let step = job.step_ready(None, &mut work, &cancel).unwrap();
            spent += work.spent();
            assert!(work.spent() <= quantum);
            assert_eq!(pool.used(), used);
            match step {
                ParseStep::Event(()) => {
                    ready = true;
                    break;
                }
                ParseStep::Yield => (),
                other => panic!("identity readiness: {other:?}"),
            }
        }
        assert!(ready);
        assert_eq!(spent, 7);
        // Permanent own-storage proofs exclude external reservations. Validate
        // the graph without that caller owner, then restore the exact pressure.
        drop(blocker);
        assert_owners_visible(&job, &pool);
        let blocker = pool.reserve(pool.available()).unwrap();
        let used = pool.used();
        let mut zero = WorkBudget::new(0);
        assert!(matches!(
            job.step_ready(None, &mut zero, &cancel).unwrap(),
            ParseStep::Event(())
        ));
        assert_eq!(zero.spent(), 0);
        // No new cancellation boundary exists between ready and its synchronous
        // take: the old API already returned the packet at this point.
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        let packet = job.take_ready().unwrap();
        assert_eq!(packet.packet.data.as_ref(), b"VP");
        assert_eq!(packet.packet.data.as_ptr(), pointer);
        assert_eq!(packet.packet.data.retained_capacity(), capacity);
        assert_eq!(packet.packet.pts_ns, Some(3_000_000));
        assert_eq!(pool.used(), used);
        drop((job, blocker));
        assert!(pool.used() > baseline);
        drop(packet);
        assert_eq!(pool.used(), baseline);
    }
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
