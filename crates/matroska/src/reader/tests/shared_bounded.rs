//! The shared-bounded payload policy: borrowed input parents, retention, the pool
//! graph, generations, cancellation and transport.
use crate::BlockingSource;
use crate::reader::*;
use crate::storage::PayloadOwnership;
use std::io::Cursor;
use triergon_core::Bytes;

const BLOCK: [u8; 7] = [0x81, 0, 0, 0x80, b'a', b'b', b'c'];

fn pending(pool: &Budget, policy: PayloadOwnership, block: bool) -> Reader {
    let mut reader = Reader::with_options(
        pool,
        SourceId(2201),
        ReaderOptions::new(
            SourceCapabilities {
                length: None,
                random_access: false,
            },
            Limits::default(),
            256,
        )
        .with_payload_ownership(policy),
    )
    .unwrap();
    let mut prefix = vec![0x1a, 0x45, 0xdf, 0xa3, 0x80, 0x18, 0x53, 0x80, 0x67, 0xff];
    if block {
        prefix.extend([0x1f, 0x43, 0xb6, 0x75, 0xff, 0xa3, 0x87]);
    } else {
        prefix.extend([0x15, 0x49, 0xa9, 0x66, 0x87]);
    }
    let request = reader.request();
    reader
        .provide(
            &InputWindow::new(
                request.source,
                request.token,
                0,
                Bytes::copy_from_slice(pool, &prefix).unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
    for _ in 0..10 {
        match reader
            .stream
            .envelope
            .step(&mut WorkBudget::new(64), &AtomicBool::new(false))
            .unwrap()
        {
            ParseStep::NeedInput(request) => {
                assert_eq!(request.offset, prefix.len() as u64);
                assert_eq!(request.maximum, 7);
                return reader;
            }
            ParseStep::Event(_) => (),
            other => panic!("prefix {other:?}"),
        }
    }
    panic!("missing block body request");
}

fn parent(pool: &Budget, payload: &[u8]) -> Bytes {
    let mut data = Vec::with_capacity(128);
    data.extend_from_slice(b"pre");
    data.extend_from_slice(payload);
    data.extend_from_slice(b"tail");
    Bytes::try_from_vec(pool, data).unwrap()
}

fn supply(reader: &mut Reader, root: &Bytes, length: usize) {
    let request = reader.request();
    reader
        .provide(
            &InputWindow::new(
                request.source,
                request.token,
                request.offset,
                root.slice(3..3 + length).unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
}

fn leaf(reader: &mut Reader, quantum: u64) -> (SharedBytes, u64) {
    let mut total = 0;
    for _ in 0..100 {
        let mut work = WorkBudget::new(quantum);
        let step = reader
            .stream
            .envelope
            .step(&mut work, &AtomicBool::new(false))
            .unwrap();
        total += work.spent();
        assert!(work.spent() <= quantum);
        match step {
            ParseStep::Yield => (),
            ParseStep::Event(ElementEvent::Leaf { data, .. }) => return (data, total),
            other => panic!("body {other:?}"),
        }
    }
    panic!("bounded body did not finish");
}

#[test]
fn owned_exact_default_and_explicit_policy_keep_the_legacy_hidden_parent_rule() {
    let pool = Budget::new(4096).unwrap();
    let plain = Reader::new(
        &pool,
        SourceId(2200),
        SourceCapabilities {
            length: None,
            random_access: false,
        },
        Limits::default(),
        256,
    )
    .unwrap();
    assert_eq!(plain.payload_ownership(), PayloadOwnership::OwnedExact);
    drop(plain);
    let mut reader = pending(&pool, PayloadOwnership::OwnedExact, true);
    let root = parent(&pool, &BLOCK);
    supply(&mut reader, &root, 7);
    let (output, total) = leaf(&mut reader, 8192);
    assert_eq!(total, 15);
    assert_eq!(output.as_ref(), BLOCK);
    assert_eq!(output.retained_capacity(), 7);
    assert!(!output.shares_storage_with(&SharedBytes::from_core(root.clone())));
}

#[test]
fn shared_bounded_complete_block_borrows_the_actual_input_parent() {
    let pool = Budget::new(4096).unwrap();
    let mut reader = pending(&pool, PayloadOwnership::SharedBounded, true);
    let root = parent(&pool, &BLOCK);
    supply(&mut reader, &root, 7);
    let (output, total) = leaf(&mut reader, 8192);
    assert_eq!(total, 15);
    assert_eq!(output.as_ref(), BLOCK);
    assert!(
        output.shares_storage_with(&SharedBytes::from_core(root.clone())),
        "explicit SharedBounded must share the source parent"
    );
    assert_eq!(output.retained_capacity(), root.retained_capacity());
}

#[test]
fn shared_bounded_last_alias_keeps_full_parent_charge_after_reader_drop() {
    let pool = Budget::new(4096).unwrap();
    let baseline = pool.used();
    let mut reader = pending(&pool, PayloadOwnership::SharedBounded, true);
    let root = parent(&pool, &BLOCK);
    let charge = root.retained_storage_bytes();
    let capacity = root.retained_capacity();
    supply(&mut reader, &root, 7);
    let (output, _) = leaf(&mut reader, 8192);
    assert_eq!(
        output.retained_capacity(),
        capacity,
        "never report leafN for a larger shared parent"
    );
    let alias = output.clone();
    drop((root, reader, output));
    assert_eq!(pool.used(), baseline + charge);
    assert_eq!(alias.as_ref(), BLOCK);
    drop(alias);
    assert_eq!(pool.used(), baseline);
}

#[test]
fn shared_bounded_precharged_parent_needs_no_new_leaf_owner_under_full_pool() {
    let pool = Budget::new(4096).unwrap();
    let mut reader = pending(&pool, PayloadOwnership::SharedBounded, true);
    let root = parent(&pool, &BLOCK);
    supply(&mut reader, &root, 7);
    let hold = pool.reserve(pool.available()).unwrap();
    let before = pool.used();
    let mut work = WorkBudget::new(15);
    let output = match reader
        .stream
        .envelope
        .step(&mut work, &AtomicBool::new(false))
        .unwrap()
    {
        ParseStep::Event(ElementEvent::Leaf { data, .. }) => data,
        other => panic!("SharedBounded must use the already charged parent: {other:?}"),
    };
    assert_eq!(work.spent(), 15);
    assert_eq!(pool.used(), before);
    assert_eq!(output.as_ref(), BLOCK);
    drop((hold, root, output, reader));
}

#[test]
fn shared_bounded_fragmented_block_keeps_the_owned_exact_fallback() {
    let pool = Budget::new(4096).unwrap();
    let mut reader = pending(&pool, PayloadOwnership::SharedBounded, true);
    let a = parent(&pool, &BLOCK[..3]);
    supply(&mut reader, &a, 3);
    let mut first = WorkBudget::new(8192);
    assert!(matches!(
        reader
            .stream
            .envelope
            .step(&mut first, &AtomicBool::new(false))
            .unwrap(),
        ParseStep::NeedInput(_)
    ));
    assert_eq!(first.spent(), 6);
    let b = parent(&pool, &BLOCK[3..]);
    supply(&mut reader, &b, 4);
    let (output, rest) = leaf(&mut reader, 8192);
    assert_eq!(first.spent() + rest, 15);
    assert_eq!(output.as_ref(), BLOCK);
    assert_eq!(output.retained_capacity(), 7);
    assert!(!output.shares_storage_with(&SharedBytes::from_core(a)));
    assert!(!output.shares_storage_with(&SharedBytes::from_core(b)));
}

#[test]
fn shared_bounded_does_not_change_metadata_parent_ownership() {
    let pool = Budget::new(4096).unwrap();
    let mut reader = pending(&pool, PayloadOwnership::SharedBounded, false);
    let root = parent(&pool, b"opaque!");
    supply(&mut reader, &root, 7);
    let (output, total) = leaf(&mut reader, 8192);
    assert_eq!(total, 15);
    assert_eq!(output.as_ref(), b"opaque!");
    assert_eq!(output.retained_capacity(), 7);
    assert!(!output.shares_storage_with(&SharedBytes::from_core(root)));
}

#[test]
fn both_policies_keep_zero_work_and_literal_byte_work_under_one_seven_large_schedules() {
    for policy in [
        PayloadOwnership::OwnedExact,
        PayloadOwnership::SharedBounded,
    ] {
        for quantum in [1, 7, 8192] {
            let pool = Budget::new(4096).unwrap();
            let mut reader = pending(&pool, policy, true);
            let root = parent(&pool, &BLOCK);
            supply(&mut reader, &root, 7);
            let position = reader.position();
            let used = pool.used();
            let mut zero = WorkBudget::new(0);
            assert!(matches!(
                reader
                    .stream
                    .envelope
                    .step(&mut zero, &AtomicBool::new(false))
                    .unwrap(),
                ParseStep::Yield
            ));
            assert_eq!(
                (reader.position(), zero.spent(), pool.used()),
                (position, 0, used)
            );
            let (output, total) = leaf(&mut reader, quantum);
            assert_eq!(total, 15);
            assert_eq!(output.as_ref(), BLOCK);
            assert_eq!(reader.position(), position + 7);
        }
    }
}

#[test]
fn policy_persists_across_logical_reset_without_retaining_old_payload() {
    let pool = Budget::new(4096).unwrap();
    let baseline = pool.used();
    let mut reader = pending(&pool, PayloadOwnership::SharedBounded, true);
    let root = parent(&pool, &BLOCK);
    supply(&mut reader, &root, 7);
    let (output, _) = leaf(&mut reader, 8192);
    reader.stream.envelope.reset().unwrap();
    assert_eq!(reader.payload_ownership(), PayloadOwnership::SharedBounded);
    assert_eq!(output.as_ref(), BLOCK);
    drop((reader, output, root));
    assert_eq!(pool.used(), baseline);
}

#[test]
fn transport_still_precedes_cancel_zero_work_and_any_publication() {
    let pool = Budget::new(4096).unwrap();
    let mut reader = pending(&pool, PayloadOwnership::SharedBounded, true);
    let root = parent(&pool, &BLOCK);
    supply(&mut reader, &root, 7);
    let request = reader.request();
    reader
        .stream
        .envelope
        .fail(request.source, request.token, SourceFailure::Transport)
        .unwrap();
    let position = reader.position();
    assert!(matches!(
        reader
            .stream
            .envelope
            .step(&mut WorkBudget::new(0), &AtomicBool::new(true)),
        Err(Error::Transport)
    ));
    assert_eq!(reader.position(), position);
    assert_eq!(root.as_ref(), [b"pre".as_slice(), &BLOCK, b"tail"].concat());
}

const RAW: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/shared_bounded/hevc-aac.mkv"
));

fn data_owner(packet: &crate::packet::Packet) -> Bytes {
    use crate::storage::usage::{Owner, Packets, Storage};
    let slot = Some(packet.clone());
    match Packets(std::slice::from_ref(&slot))
        .storage_owner(0)
        .unwrap()
    {
        Some(Owner::Bytes(bytes)) => bytes,
        other => panic!("missing actual packet owner: {other:?}"),
    }
}

fn reader(pool: &Budget) -> Reader {
    crate::reader_kit::source_reader(
        pool,
        Some(RAW.len() as u64),
        Limits::default(),
        4096,
        PayloadOwnership::SharedBounded,
    )
}

fn packet(reader: &mut Reader, root: &Bytes) -> TypedPacket {
    let cancel = AtomicBool::new(false);
    for _ in 0..1_000_000 {
        match reader.step(&mut WorkBudget::new(8192), &cancel).unwrap() {
            Step::NeedInput(request) => {
                let at = request.offset as usize;
                if at == RAW.len() {
                    reader.finish(request.source, request.token).unwrap();
                } else {
                    assert!(at < RAW.len() && request.maximum != 0);
                    let end = at.saturating_add(request.maximum).min(RAW.len());
                    reader
                        .provide(
                            &InputWindow::new(
                                request.source,
                                request.token,
                                request.offset,
                                root.slice(at..end).unwrap(),
                            )
                            .unwrap(),
                        )
                        .unwrap();
                }
            }
            Step::Ready(Event::Packet(packet)) => return packet,
            Step::Ready(_) | Step::Yield => (),
            other => panic!("real typed source {other:?}"),
        }
    }
    panic!("bounded first packet did not finish");
}

// Pinned source facts: first block at3178 has two spans915+967 and
// capacity1882. The next block at5063 has one complete1141-byte span.
fn complete_packet(reader: &mut Reader, root: &Bytes) -> TypedPacket {
    let first = packet(reader, root);
    assert_eq!(reader.position(), 5063);
    assert_eq!(first.packet.data.retained_capacity(), 1882);
    drop(first);
    let complete = packet(reader, root);
    assert_eq!(reader.position(), 6207);
    assert_eq!(reader.payload_ownership(), PayloadOwnership::SharedBounded);
    complete
}

#[test]
fn shared_bounded_real_first_fragmented_packet_keeps_exact_capacity() {
    let pool = Budget::new(4 * 1024 * 1024).unwrap();
    let root = Bytes::copy_from_slice(&pool, RAW).unwrap();
    let mut reader = reader(&pool);
    let first = packet(&mut reader, &root);
    assert_eq!(reader.position(), 5063);
    assert_eq!(first.packet.data.retained_capacity(), 1882);
    assert!(!data_owner(&first.packet).shares_storage_with(&root));
}

#[test]
fn shared_bounded_real_typed_packet_keeps_full_parent_only_until_last_data_alias() {
    let pool = Budget::new(4 * 1024 * 1024).unwrap();
    let baseline = pool.used();
    let root = Bytes::copy_from_slice(&pool, RAW).unwrap();
    let charge = root.retained_storage_bytes();
    let mut reader = reader(&pool);
    let packet = complete_packet(&mut reader, &root);
    let data = data_owner(&packet.packet);
    assert!(data.shares_storage_with(&root));
    assert_eq!(data.retained_capacity(), root.retained_capacity());
    assert!(!data.is_empty());
    let expected = data.as_ref().to_vec();
    drop((packet, reader, root));
    assert_eq!(pool.used(), baseline + charge);
    assert_eq!(data.as_ref(), expected);
    drop(data);
    assert_eq!(pool.used(), baseline);
}

#[test]
fn shared_bounded_real_typed_owner_graph_deduplicates_input_and_packet_parent() {
    let pool = Budget::new(4 * 1024 * 1024).unwrap();
    let root = Bytes::copy_from_slice(&pool, RAW).unwrap();
    let mut reader = reader(&pool);
    let packet = complete_packet(&mut reader, &root);
    assert!(data_owner(&packet.packet).shares_storage_with(&root));
    let used = pool.used();
    for extra in [0, 1] {
        let requested = pool.limit() - used + extra;
        let mut proof = Pressure::new(requested);
        let mut done = false;
        for _ in 0..2_000_000 {
            let mut work = WorkBudget::new(7);
            let result = proof.step(&reader, &pool, &mut work, &AtomicBool::new(false));
            assert!(work.spent() <= 7);
            match result {
                Ok(ParseStep::Yield) => (),
                Ok(ParseStep::Event(())) => {
                    assert_eq!(extra, 0, "missing owned capacity");
                    done = true;
                    break;
                }
                Err(Error::Limit { requested, maximum })
                    if maximum == pool.limit() && requested > maximum =>
                {
                    assert_eq!(extra, 1, "double-counted shared parent");
                    done = true;
                    break;
                }
                other => panic!("owner graph {other:?}"),
            }
        }
        assert!(done);
    }
}

#[test]
fn shared_bounded_real_reset_changes_generation_preserves_policy_and_old_data() {
    let pool = Budget::new(4 * 1024 * 1024).unwrap();
    let baseline = pool.used();
    let root = Bytes::copy_from_slice(&pool, RAW).unwrap();
    let charge = root.retained_storage_bytes();
    let mut reader = reader(&pool);
    let first = complete_packet(&mut reader, &root);
    let data = data_owner(&first.packet);
    let expected = data.as_ref().to_vec();
    let old = reader.request();
    let stale = InputWindow::new(
        old.source,
        old.token.clone(),
        old.offset,
        root.slice(old.offset as usize..old.offset as usize + 1)
            .unwrap(),
    )
    .unwrap();
    let next = reader.reset().unwrap();
    assert_ne!(old.token.generation(), next.token.generation());
    assert_eq!(reader.payload_ownership(), PayloadOwnership::SharedBounded);
    assert!(reader.provide(&stale).is_err());
    assert_eq!(reader.position(), 0);
    let second = complete_packet(&mut reader, &root);
    assert_eq!(first.packet.track, second.packet.track);
    assert_eq!(first.packet.pts_ns, second.packet.pts_ns);
    assert_eq!(first.packet.data.as_ref(), second.packet.data.as_ref());
    assert_eq!(data.as_ref(), expected);
    drop((reader, first, second, stale, root));
    assert_eq!(pool.used(), baseline + charge);
    drop(data);
    assert_eq!(pool.used(), baseline);
}

fn pending_commit(pool: &Budget) -> (Reader, Bytes) {
    let mut reader = Reader::with_options(
        pool,
        SourceId(2302),
        ReaderOptions::new(
            SourceCapabilities {
                length: None,
                random_access: false,
            },
            Limits::default(),
            256,
        )
        .with_payload_ownership(PayloadOwnership::SharedBounded),
    )
    .unwrap();
    let prefix = [
        0x1a, 0x45, 0xdf, 0xa3, 0x80, 0x18, 0x53, 0x80, 0x67, 0xff, 0x1f, 0x43, 0xb6, 0x75, 0xff,
        0xa3, 0x87,
    ];
    let request = reader.request();
    reader
        .provide(
            &InputWindow::new(
                request.source,
                request.token,
                0,
                Bytes::copy_from_slice(pool, &prefix).unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
    let mut waiting = false;
    for _ in 0..10 {
        if let ParseStep::NeedInput(_) = reader
            .stream
            .envelope
            .step(&mut WorkBudget::new(64), &AtomicBool::new(false))
            .unwrap()
        {
            waiting = true;
            break;
        }
    }
    assert!(waiting, "bounded prefix did not reach its body");
    let root = Bytes::copy_from_slice(pool, b"pre\x81\0\0\x80abctail").unwrap();
    let request = reader.request();
    reader
        .provide(
            &InputWindow::new(
                request.source,
                request.token,
                request.offset,
                root.slice(3..10).unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
    let mut work = WorkBudget::new(8);
    assert!(matches!(
        reader
            .stream
            .envelope
            .step(&mut work, &AtomicBool::new(false))
            .unwrap(),
        ParseStep::Yield
    ));
    assert_eq!(work.spent(), 8); // Read seven, commit one: no publication yet.
    (reader, root)
}

#[test]
fn shared_bounded_partial_commit_cancel_has_no_early_output_and_reset_releases_parent() {
    let pool = Budget::new(4096).unwrap();
    let baseline = pool.used();
    let (mut reader, root) = pending_commit(&pool);
    assert!(matches!(
        reader
            .stream
            .envelope
            .step(&mut WorkBudget::new(0), &AtomicBool::new(true)),
        Err(Error::Cancelled)
    ));
    assert_eq!(root.as_ref(), b"pre\x81\0\0\x80abctail");
    reader.reset().unwrap();
    assert_eq!(reader.payload_ownership(), PayloadOwnership::SharedBounded);
    drop((reader, root));
    assert_eq!(pool.used(), baseline);
}

#[test]
fn shared_bounded_partial_commit_transport_stays_before_cancel_and_final_unit() {
    let pool = Budget::new(4096).unwrap();
    let baseline = pool.used();
    let (mut reader, root) = pending_commit(&pool);
    let request = reader.request();
    reader
        .fail(request.source, request.token, SourceFailure::Transport)
        .unwrap();
    assert!(matches!(
        reader
            .stream
            .envelope
            .step(&mut WorkBudget::new(1), &AtomicBool::new(true)),
        Err(Error::Transport)
    ));
    assert_eq!(root.as_ref(), b"pre\x81\0\0\x80abctail");
    drop((reader, root));
    assert_eq!(pool.used(), baseline);
}

#[derive(Debug, PartialEq)]
struct Fact(usize, Option<i64>, Option<u64>, bool, i64, Vec<u8>);

fn facts(policy: PayloadOwnership) -> Vec<Fact> {
    let mut reader = BlockingReader::open(
        BlockingSource::from(Cursor::new(RAW)).with_payload_ownership(policy),
        Limits::default(),
    )
    .unwrap();
    let mut facts = Vec::new();
    while let Some(packet) = reader.next_typed_packet(&AtomicBool::new(false)).unwrap() {
        let p = packet.packet;
        facts.push(Fact(
            p.track,
            p.pts_ns,
            p.duration_ns,
            p.keyframe,
            p.discard_padding_ns,
            p.data.as_ref().to_vec(),
        ));
    }
    facts
}

#[test]
fn shared_bounded_blocking_real_source_keeps_all_packet_bytes_and_clocks() {
    let old = facts(PayloadOwnership::OwnedExact);
    let shared = facts(PayloadOwnership::SharedBounded);
    assert_eq!(old.len(), 237);
    assert_eq!(old, shared);
}
