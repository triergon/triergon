//! Ownership, pending publication and exact work of packet handoffs.
use super::*;

#[test]
fn hidden_parent_identity_packet_keeps_exact_seven_work_units_and_full_owner() {
    hidden_identity_packet(false);
}

#[test]
fn ready_slot_keeps_hidden_owner_and_exact_seven_units_until_synchronous_take() {
    hidden_identity_packet(true);
}

fn hidden_identity_packet(ready_slot: bool) {
    for quantum in [1, 2, 7, 8192] {
        let pool = Budget::new(128 * 1024).unwrap();
        let baseline = pool.used();
        let config = seed_configuration(&pool, &[]);
        let source = hidden_packet_source(&pool);
        let pointer = source[4..].as_ptr();
        let capacity = source.retained_capacity();
        let mut job = batch(source, true, 5, config, &pool);
        let mut blocker = ready_slot.then(|| pool.reserve(pool.available()).unwrap());
        let used = pool.used();
        let cancel = AtomicBool::new(false);
        let mut spent = 0;
        let mut direct_packet = None;
        let mut ready = false;
        for turn in 0..100 {
            let budget = if turn == 0 { 0 } else { quantum };
            let mut work = WorkBudget::new(budget);
            let step = if ready_slot {
                job.step_ready(None, &mut work, &cancel).unwrap()
            } else {
                match job.step(&mut work, &cancel).unwrap() {
                    ParseStep::Event(packet) => {
                        direct_packet = Some(packet);
                        ParseStep::Event(())
                    }
                    waiting => crate::step::pending(waiting).unwrap(),
                }
            };
            spent += work.spent();
            assert!(work.spent() <= budget);
            assert_eq!(pool.used(), used);
            if turn == 0 {
                assert!(matches!(step, ParseStep::Yield));
            }
            match step {
                ParseStep::Yield if !ready_slot => assert_owners_visible(&job, &pool),
                ParseStep::Yield => (),
                ParseStep::Event(()) => {
                    ready = true;
                    break;
                }
                other => panic!("identity handoff: {other:?}"),
            }
        }
        assert!(ready);
        assert_eq!(spent, 7);
        let packet = if ready_slot {
            // The ownership proof excludes the external reservation.
            drop(blocker.take());
            assert_owners_visible(&job, &pool);
            blocker = Some(pool.reserve(pool.available()).unwrap());
            let mut zero = WorkBudget::new(0);
            assert!(matches!(
                job.step_ready(None, &mut zero, &cancel).unwrap(),
                ParseStep::Event(())
            ));
            assert_eq!(zero.spent(), 0);
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            job.take_ready().unwrap()
        } else {
            assert!(matches!(
                job.step(&mut WorkBudget::new(0), &cancel).unwrap(),
                ParseStep::Finished
            ));
            direct_packet.unwrap()
        };
        assert_eq!(packet.packet.data.as_ptr(), pointer);
        assert_eq!(packet.packet.data.retained_capacity(), capacity);
        assert_eq!(packet.packet.pts_ns, Some(3_000_000));
        assert_eq!(pool.used(), used);
        drop((job, blocker));
        assert_eq!(packet.packet.data.as_ref(), b"VP");
        assert!(pool.used() > baseline);
        drop(packet);
        assert_eq!(pool.used(), baseline);
    }
}

#[test]
fn identity_publication_waits_for_its_work_unit_and_cancel_keeps_the_pending_owner() {
    let pool = Budget::new(128 * 1024).unwrap();
    let baseline = pool.used();
    let config = seed_configuration(&pool, &[]);
    let source = SharedBytes::copy_from_slice(&pool, &[0x81, 0, 0, 0x80, b'V']).unwrap();
    let before = pool.used();
    let mut job = batch(source, true, 0, config, &pool);
    for _ in 0..6 {
        let mut work = WorkBudget::new(1);
        assert!(matches!(
            job.step(&mut work, &AtomicBool::new(false)).unwrap(),
            ParseStep::Yield
        ));
        assert_eq!(work.spent(), 1);
        assert_eq!(pool.used(), before);
        assert_owners_visible(&job, &pool);
    }
    assert!(matches!(
        job.step(&mut WorkBudget::new(0), &AtomicBool::new(false))
            .unwrap(),
        ParseStep::Yield
    ));
    assert!(matches!(
        job.step(&mut WorkBudget::new(0), &AtomicBool::new(true)),
        Err(Error::Cancelled)
    ));
    assert_eq!(pool.used(), before);
    assert!(matches!(
        job.step(&mut WorkBudget::new(1), &AtomicBool::new(false)),
        Err(Error::Invalid(
            "packet batch requires replacement after error"
        ))
    ));
    drop(job);
    assert_eq!(pool.used(), baseline);
}

#[test]
fn packet_timing_failure_retains_owned_frame_until_failed_job_is_replaced() {
    let pool = Budget::new(128 * 1024).unwrap();
    let baseline = pool.used();
    let config = seed_configuration(&pool, &[]);
    let source = SharedBytes::copy_from_slice(&pool, &[0x81, 0, 0, 0x80, b'V']).unwrap();
    let before = pool.used();
    let mut job = PacketBatchJob::new(
        source,
        true,
        None,
        u64::MAX,
        NonZeroU64::MAX,
        config,
        Limits::default(),
        &pool,
    )
    .unwrap();
    assert!(matches!(
        job.step(&mut WorkBudget::new(8192), &AtomicBool::new(false)),
        Err(Error::Overflow)
    ));
    assert_eq!(
        pool.used(),
        before,
        "fallible timestamp preparation precedes taking ready storage"
    );
    assert_owners_visible(&job, &pool);
    drop(job);
    assert_eq!(pool.used(), baseline);
}

#[test]
fn restored_laces_retry_real_pressure_and_keep_independent_decoded_capacity() {
    for capacity in [64 * 1024, 128 * 1024] {
        let pool = Budget::new(capacity).unwrap();
        let baseline = pool.used();
        let config = seed_configuration(&pool, &zlib_encoding(1));
        let source = SharedBytes::copy_from_slice(&pool, &abc_laces(false)).unwrap();
        let mut job = batch(source, true, 0, config, &pool);
        let blocker = pool.reserve(pool.available()).unwrap();
        let mut blocked = false;
        for _ in 0..1000 {
            match job
                .step(&mut WorkBudget::new(1), &AtomicBool::new(false))
                .unwrap()
            {
                ParseStep::Yield => (),
                ParseStep::Backpressure { .. } => {
                    blocked = true;
                    break;
                }
                other => panic!("real output admission must wait: {other:?}"),
            }
        }
        assert!(blocked);
        drop(blocker);
        let mut packets = Vec::new();
        let mut finished = false;
        for _ in 0..10_000 {
            let mut work = WorkBudget::new(1);
            let step = job.step(&mut work, &AtomicBool::new(false)).unwrap();
            assert!(work.spent() <= 1);
            match step {
                ParseStep::Yield if packets.is_empty() => assert_owners_visible(&job, &pool),
                ParseStep::Yield => (),
                ParseStep::Event(packet) => packets.push(packet),
                ParseStep::Finished => {
                    finished = true;
                    break;
                }
                other => panic!("restored batch retry: {other:?}"),
            }
        }
        assert!(finished);
        assert_eq!(packets.len(), 2);
        for packet in &packets {
            assert_eq!(packet.packet.data.as_ref(), b"abc");
            assert_eq!(packet.packet.data.storage.retained_capacity(), 3);
        }
        assert!(
            !packets[0]
                .packet
                .data
                .storage
                .shares_storage_with(&packets[1].packet.data.storage)
        );
        drop(job);
        assert!(pool.used() > baseline);
        drop(packets);
        assert_eq!(pool.used(), baseline);
    }
}

#[test]
fn plain_lace_keeps_exact_work_and_independent_frames_across_quanta() {
    for quantum in [1, 8192] {
        let pool = Budget::new(128 * 1024).unwrap();
        let baseline = pool.used();
        let config = seed_configuration(&pool, &[]);
        let source =
            SharedBytes::copy_from_slice(&pool, &[0x81, 0, 0, 0x84, 1, b'A', b'B', b'C', b'D'])
                .unwrap();
        let original = source.clone();
        let mut job = batch(source, true, 5, config, &pool);
        let mut packets = Vec::new();
        let mut spent = 0;
        let cancel = AtomicBool::new(false);
        for _ in 0..100 {
            let mut work = WorkBudget::new(quantum);
            let step = job.step(&mut work, &cancel).unwrap();
            spent += work.spent();
            match step {
                ParseStep::Yield => (),
                ParseStep::Event(packet) => packets.push(packet),
                ParseStep::Finished => break,
                other => panic!("plain lace: {other:?}"),
            }
        }
        assert_eq!(spent, 24);
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].packet.pts_ns, Some(5_000_000));
        assert_eq!(packets[1].packet.pts_ns, None);
        for (packet, payload) in packets.iter().zip([b"AB", b"CD"]) {
            assert_eq!(packet.packet.data.as_ref(), payload);
            assert_eq!(packet.packet.data.retained_capacity(), 2);
            assert!(!packet.packet.data.storage.shares_storage_with(&original));
        }
        assert!(
            !packets[0]
                .packet
                .data
                .shares_storage_with(&packets[1].packet.data)
        );
        drop((job, original, packets));
        assert_eq!(pool.used(), baseline);
    }
}
