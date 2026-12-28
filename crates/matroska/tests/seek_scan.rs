//! Seeks by scanning: the scanned prefix, receipts and replayed packets keep the
//! source's bytes, clocks, work and errors under every chunk size and work
//! schedule; an immutable seek index replaces the scan only when it is complete.
#[path = "support/ebml.rs"]
mod ebml_kit;
#[path = "support/reader.rs"]
mod reader_kit;
#[path = "support/seek_scan.rs"]
mod seek_scan_kit;
use ebml_kit::{ABC, cluster, element as e, uint as u};
use seek_scan_kit::{
    Feed, Fixture, PacketView, Receipt, drain, entry, file, group, immutable_fixture, new_reader,
    open, repeated, seek, seek_error, simple,
};
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Step, WorkBudget};
use triergon_matroska::{
    Error, Event, InitializationOrigin, Limits, MatroskaSeekReceipt, PayloadOwnership, Reader,
    ReaderOptions, SourcePosition, TypedPacket, timing,
};

struct Run {
    receipt: Receipt,
    packets: Vec<PacketView>,
    work: u64,
    initial_peak: usize,
    scan_peak: usize,
}

fn run(raw: &[u8], chunk: usize, quantum: u64, after_eof: bool, target: i64) -> Run {
    run_mode(raw, chunk, quantum, after_eof, target, true)
}

fn run_mode(
    raw: &[u8],
    chunk: usize,
    quantum: u64,
    after_eof: bool,
    target: i64,
    playback: bool,
) -> Run {
    let pool = Budget::new(4 * 1024 * 1024).unwrap();
    let baseline = pool.used();
    let mut reader = new_reader(&pool, raw, Limits::default());
    let mut feed = Feed::new(raw, chunk);
    open(&mut reader, &mut feed).unwrap();
    if after_eof {
        drop(drain(&mut reader, &mut feed, quantum).unwrap());
    }
    let initial_peak = pool.peak();
    if playback {
        reader.seek_for_playback(0, target).unwrap();
    } else {
        reader.seek_previous(0, target).unwrap();
    }
    let (receipt, work) = seek(&mut reader, &mut feed, quantum).unwrap();
    let scan_peak = pool.peak();
    let packets = drain(&mut reader, &mut feed, quantum).unwrap();
    drop((reader, feed));
    assert_eq!(pool.used(), baseline);
    Run {
        receipt,
        packets,
        work,
        initial_peak,
        scan_peak,
    }
}

fn assert_origin(run: &Run, fixture: &Fixture, count: usize) {
    assert_eq!(
        run.receipt,
        Receipt {
            requested: 0,
            actual: 0,
            scanned: fixture.clusters,
            indexed: false,
            discard_until: 0,
            preroll: 0,
            from_start: true,
        }
    );
    assert_eq!(run.packets.len(), count);
    for (index, packet) in run.packets.iter().enumerate() {
        assert_eq!(packet.track, 0);
        assert_eq!(packet.pts, Some(index as i64 * 1_000_000));
        assert_eq!(packet.duration, None);
        assert!(packet.key);
        assert_eq!(packet.padding, 0);
        assert_eq!(packet.tracks[0].initialization, b"initial");
    }
}

#[test]
fn negative_preroll_retry_counts_both_scans_in_the_receipt_and_limit() {
    let clusters = [cluster(0, simple(1, 1, 0, 0x80, &[b'x'; 512]))];
    let fixture = file(&entry(1, 1, &u(0x56bb, 80_000_000)), &[], &clusters);
    let result = run(&fixture.raw, 7, 1, false, 0);
    assert_eq!(result.receipt.actual, 0);
    assert_eq!(result.receipt.scanned, fixture.clusters * 2);

    let pool = Budget::new(128 * 1024).unwrap();
    let mut reader = new_reader(
        &pool,
        &fixture.raw,
        Limits {
            scan_bytes: fixture.clusters,
            ..Limits::default()
        },
    );
    let mut feed = Feed::new(&fixture.raw, 7);
    open(&mut reader, &mut feed).unwrap();
    reader.seek_for_playback(0, 0).unwrap();
    assert_eq!(
        seek(&mut reader, &mut feed, 8192).unwrap_err(),
        Error::Limit {
            requested: 1,
            maximum: 0
        }
    );
}

#[test]
fn scan_prefix_resource_scan_does_not_materialize_a_fragmented_32k_opaque_frame() {
    let fixture = repeated(1, 32 * 1024);
    let eligible = run(&fixture.raw, 64, 8192, false, 0);
    let fallback = run(&fixture.raw, 1, 1, false, 0);
    assert_origin(&eligible, &fixture, 1);
    assert_eq!(eligible.receipt, fallback.receipt);
    assert_eq!(eligible.packets, fallback.packets);
    assert_eq!(eligible.packets[0].payload, vec![b'x'; 32 * 1024]);
    // Scan-only high water, sampled before normal replay constructs its output.
    // One64-byte source window plus existing metadata fits comfortably in8KiB;
    // no scan output needs an additional32KiB owner.
    let growth = eligible.scan_peak.saturating_sub(eligible.initial_peak);
    assert!(growth <= 8192, "unused scan payload materialized: {growth}");
}

#[test]
fn scan_prefix_resource_linear_work_excludes_frame_staging_and_publication() {
    let small_fixture = repeated(64, 1);
    let large_fixture = repeated(128, 1);
    let small = run(&small_fixture.raw, 64, 8192, false, 0);
    let large = run(&large_fixture.raw, 64, 8192, false, 0);
    assert_origin(&small, &small_fixture, 64);
    assert_origin(&large, &large_fixture, 128);
    assert!(
        small
            .packets
            .iter()
            .chain(&large.packets)
            .all(|packet| packet.payload == b"x")
    );
    let growth = large.work.checked_sub(small.work).unwrap();
    // Each extra block has seven wire bytes. Nine further units per block
    // generously cover bounded envelope/prefix/track/timing checks;32 units
    // cover differing file/Cluster boundaries. No emitted scan packet exists.
    let bound = 64 * 16 + 32;
    assert!(
        growth <= bound,
        "scan performs unused frame work: {growth} > {bound}"
    );
}

#[test]
fn scan_prefix_first_span_widths_empty_payload_and_source_clock() {
    for width in 1..=8 {
        for payload in [&b""[..], &b"body"[..]] {
            let fixture = file(
                &entry(1, 1, &u(0x56aa, 333_333)),
                &[],
                &[cluster(10, simple(1, width, -2, 0x89, payload))],
            );
            for after_eof in [false, true] {
                let eligible = run(&fixture.raw, 64, 8192, after_eof, 9_000_000);
                let fallback = run(&fixture.raw, 1, 1, after_eof, 9_000_000);
                assert_eq!(eligible.receipt, fallback.receipt);
                assert_eq!(eligible.packets, fallback.packets);
                assert_eq!(eligible.receipt.actual, 7_666_667);
                assert_eq!(eligible.receipt.scanned, fixture.clusters);
                assert_eq!(eligible.packets.len(), 1);
                assert_eq!(eligible.packets[0].payload, payload);
                assert_eq!(eligible.packets[0].pts, Some(7_666_667));
            }
        }
    }
}

#[test]
fn scan_prefix_physical_equal_time_and_other_tracks_use_identical_receipts() {
    let entries = [entry(1, 1, &[]), entry(2, 17, &[])].concat();
    let fixture = file(
        &entries,
        &[],
        &[
            cluster(
                0,
                [simple(2, 1, 0, 0x80, b"s0"), simple(1, 1, 0, 0x80, b"v0")].concat(),
            ),
            cluster(
                10,
                [
                    simple(2, 1, 0, 0x80, b"s10"),
                    simple(1, 1, 0, 0x80, b"first"),
                    simple(1, 1, 0, 0x80, b"tie"),
                    simple(2, 1, 1, 0x80, b"s11"),
                ]
                .concat(),
            ),
            cluster(20, simple(1, 1, 0, 0x80, b"v20")),
        ],
    );
    for after_eof in [false, true] {
        let a = run(&fixture.raw, 64, 8192, after_eof, 15_000_000);
        let b = run(&fixture.raw, 1, 1, after_eof, 15_000_000);
        assert_eq!(a.receipt, b.receipt);
        assert_eq!(a.packets, b.packets);
        assert_eq!(a.receipt.actual, 10_000_000);
        let payloads: Vec<_> = a
            .packets
            .iter()
            .map(|packet| packet.payload.as_slice())
            .collect();
        assert_eq!(payloads, [&b"s10"[..], b"first", b"tie", b"s11", b"v20"]);
    }
}

#[test]
fn previous_seek_reports_the_real_block_and_its_epoch() {
    let entries = [entry(1, 1, &[]), entry(2, 17, &[])].concat();
    let fixture = file(
        &entries,
        &[],
        &[
            cluster(0, simple(1, 1, 0, 0x80, b"v0")),
            cluster(
                10,
                [
                    simple(2, 1, 0, 0x80, b"before"),
                    simple(1, 1, 0, 0x80, b"first"),
                    simple(1, 1, 0, 0x80, b"tie"),
                ]
                .concat(),
            ),
            cluster(20, simple(1, 1, 0, 0x80, b"v20")),
        ],
    );
    for after_eof in [false, true] {
        let a = run_mode(&fixture.raw, 64, 8192, after_eof, 15_000_000, false);
        let b = run_mode(&fixture.raw, 1, 1, after_eof, 15_000_000, false);
        assert_eq!(a.receipt, b.receipt);
        assert_eq!(a.packets, b.packets);
        assert_eq!(a.receipt.actual, 10_000_000);
        assert!(!a.receipt.from_start && !a.receipt.indexed);
        let payloads: Vec<_> = a
            .packets
            .iter()
            .map(|packet| packet.payload.as_slice())
            .collect();
        assert_eq!(payloads, [&b"first"[..], b"tie", b"v20"]);
    }
}

#[test]
fn scan_prefix_all_track_preroll_keeps_original_source_packets() {
    let entries = [entry(1, 1, &[]), entry(2, 2, &u(0x56bb, 12_000_000))].concat();
    let fixture = file(
        &entries,
        &[],
        &[
            cluster(
                0,
                [simple(2, 1, 0, 0x80, b"a0"), simple(1, 1, 0, 0x80, b"v0")].concat(),
            ),
            cluster(
                10,
                [simple(2, 1, 0, 0x80, b"a10"), simple(1, 1, 0, 0x80, b"v10")].concat(),
            ),
            cluster(20, simple(1, 1, 0, 0x80, b"v20")),
        ],
    );
    for after_eof in [false, true] {
        let a = run(&fixture.raw, 64, 8192, after_eof, 15_000_000);
        let b = run(&fixture.raw, 1, 1, after_eof, 15_000_000);
        assert_eq!(a.receipt, b.receipt);
        assert_eq!(a.packets, b.packets);
        assert_eq!(
            a.receipt,
            Receipt {
                requested: 15_000_000,
                actual: 0,
                scanned: fixture.clusters,
                indexed: false,
                discard_until: 15_000_000,
                preroll: 12_000_000,
                from_start: true,
            }
        );
        let payloads: Vec<_> = a
            .packets
            .iter()
            .map(|packet| packet.payload.as_slice())
            .collect();
        assert_eq!(payloads, [&b"a0"[..], b"v0", b"a10", b"v10", b"v20"]);
    }
}

#[test]
fn scan_prefix_invalid_or_valid_prefix_keeps_late_source_error_priority() {
    for prefix in [
        vec![0x81, 0, 0, 0x80],
        vec![0, 0, 0, 0x80],
        vec![0x83, 0, 0, 0x80],
    ] {
        let block = e(0xa3, &[prefix, vec![b'x'; 128]].concat());
        let fixture = file(&entry(1, 1, &[]), &[], &[cluster(0, block)]);
        let cut = fixture.raw.len() - 8;
        assert!(matches!(
            seek_error(&fixture, Some((cut, false)), 64),
            Error::Truncated
        ));
        assert!(matches!(
            seek_error(&fixture, Some((cut, true)), 64),
            Error::Transport
        ));
    }
}

#[test]
fn scan_prefix_bad_prefix_and_clock_errors_are_not_silently_accepted() {
    let invalid = file(
        &entry(1, 1, &[]),
        &[],
        &[cluster(0, e(0xa3, &[0, 0, 0, 0x80, b'x']))],
    );
    assert!(matches!(
        seek_error(&invalid, None, 64),
        Error::Invalid("zero VINT marker")
    ));
    let unknown = file(
        &entry(1, 1, &[]),
        &[],
        &[cluster(0, simple(3, 1, 0, 0x80, b"x"))],
    );
    assert!(matches!(
        seek_error(&unknown, None, 64),
        Error::Invalid("unregistered block track")
    ));
    let overflow = file(
        &entry(1, 1, &[]),
        &e(0x1549a966, &u(0x2ad7b1, u64::MAX)),
        &[cluster(u64::MAX, simple(1, 1, 0, 0x80, &[b'x'; 128]))],
    );
    assert!(matches!(seek_error(&overflow, None, 64), Error::Overflow));
    let cut = overflow.raw.len() - 8;
    assert!(matches!(
        seek_error(&overflow, Some((cut, false)), 64),
        Error::Truncated
    ));
    assert!(matches!(
        seek_error(&overflow, Some((cut, true)), 64),
        Error::Transport
    ));
}

fn encoding(algorithm: u64, settings: &[u8]) -> Vec<u8> {
    e(
        0x6d80,
        &e(
            0x6240,
            &[
                u(0x5032, 1),
                e(
                    0x5034,
                    &[u(0x4254, algorithm), e(0x4255, settings)].concat(),
                ),
            ]
            .concat(),
        ),
    )
}

#[test]
fn scan_prefix_lacing_compression_restoration_and_codec_state_use_full_validation() {
    let mut cases = Vec::new();
    for (mode, body) in [
        (1, vec![1, 1, b'a', b'b']),
        (2, vec![1, b'a', b'b']),
        (3, vec![1, 0x81, b'a', b'b']),
    ] {
        cases.push((
            Vec::new(),
            simple(1, 1, 0, 0x80 | (mode << 1), &body),
            vec![b"a".to_vec(), b"b".to_vec()],
        ));
    }
    cases.push((
        encoding(0, &[]),
        simple(1, 1, 0, 0x80, &ABC),
        vec![b"abc".to_vec()],
    ));
    cases.push((
        encoding(3, b"P"),
        simple(1, 1, 0, 0x80, b"x"),
        vec![b"Px".to_vec()],
    ));
    cases.push((u(0x55ee, 1), group(false), vec![b"g".to_vec()]));
    for (extra, block, expected) in cases {
        let fixture = file(&entry(1, 1, &extra), &[], &[cluster(0, block)]);
        for after_eof in [false, true] {
            let a = run(&fixture.raw, 64, 8192, after_eof, 0);
            let b = run(&fixture.raw, 1, 1, after_eof, 0);
            assert_eq!(a.receipt, b.receipt);
            assert_eq!(a.packets, b.packets);
            assert_eq!(
                a.packets
                    .iter()
                    .map(|packet| &packet.payload)
                    .collect::<Vec<_>>(),
                expected.iter().collect::<Vec<_>>()
            );
            if let Some(group) = &a.packets[0].group {
                assert!(group.1.is_some());
                assert_eq!(a.packets[0].tracks[0].initialization, b"new-state");
                assert!(matches!(
                    a.packets[0].tracks[0].origin,
                    InitializationOrigin::CodecState(Some(_))
                ));
            }
        }
    }
}

#[test]
fn scan_prefix_group_crc_and_last_compressed_lace_error_precede_seek_receipt() {
    let fixture = file(&entry(1, 1, &u(0x55ee, 1)), &[], &[cluster(0, group(true))]);
    assert!(
        matches!(seek_error(&fixture, None, 64), Error::Invalid(reason) if reason.contains("CRC"))
    );
    let mut laces = vec![1];
    laces.extend(ABC);
    laces.extend(ABC);
    *laces.last_mut().unwrap() ^= 1;
    let fixture = file(
        &entry(1, 1, &encoding(0, &[])),
        &[],
        &[cluster(0, simple(1, 1, 0, 0x84, &laces))],
    );
    assert!(matches!(
        seek_error(&fixture, None, 64),
        Error::Invalid("Adler-32 mismatch")
    ));
}

#[test]
fn scan_prefix_zero_work_cancel_reset_and_hidden_owner_lifetime() {
    let fixture = repeated(1, 4096);
    let pool = Budget::new(128 * 1024).unwrap();
    let baseline = pool.used();
    let mut reader = new_reader(&pool, &fixture.raw, Limits::default());
    let mut feed = Feed::new(&fixture.raw, 64);
    open(&mut reader, &mut feed).unwrap();
    reader.seek_for_playback(0, 0).unwrap();
    feed.hidden = true;
    feed.hold = true;
    let body_start = fixture.raw.len() - 4096 - 4;
    let mut reached = false;
    for _ in 0..100_000 {
        let step = reader
            .step(&mut WorkBudget::new(32), &AtomicBool::new(false))
            .unwrap();
        if let Step::NeedInput(request) = step {
            feed.supply(&mut reader, request).unwrap();
        }
        if reader.position() >= body_start as u64 + 16
            && reader.position() < fixture.raw.len() as u64
        {
            reached = true;
            break;
        }
    }
    assert!(reached, "reach real partial body input before cancel");
    let position = reader.position();
    let used = pool.used();
    let mut zero = WorkBudget::new(0);
    assert!(matches!(
        reader.step(&mut zero, &AtomicBool::new(false)).unwrap(),
        Step::Yield
    ));
    assert_eq!(
        (reader.position(), pool.used(), zero.spent()),
        (position, used, 0)
    );
    assert!(matches!(
        reader.step(&mut WorkBudget::new(1), &AtomicBool::new(true)),
        Err(Error::Cancelled)
    ));
    assert!(
        reader
            .step(&mut WorkBudget::new(1), &AtomicBool::new(false))
            .is_err()
    );
    let alias = feed.alias.take().unwrap();
    let charge = alias.retained_storage_bytes();
    assert!(alias.retained_capacity() > alias.len());
    let generation = reader.generation();
    reader.reset().unwrap();
    assert_ne!(reader.generation(), generation);
    drop((reader, feed));
    assert_eq!(pool.used(), baseline + charge);
    drop(alias);
    assert_eq!(pool.used(), baseline);
}

#[test]
fn scan_prefix_complete_first_span_keeps_zero_and_one_work_boundaries() {
    let fixture = repeated(1, 128);
    let expected = run(&fixture.raw, 64, 8192, false, 0);
    let pool = Budget::new(128 * 1024).unwrap();
    let baseline = pool.used();
    let mut reader = new_reader(&pool, &fixture.raw, Limits::default());
    let mut feed = Feed::new(&fixture.raw, 64);
    open(&mut reader, &mut feed).unwrap();
    reader.seek_for_playback(0, 0).unwrap();
    let body_start = fixture.raw.len() - 128 - 4;
    let mut supplied_body = false;
    for _ in 0..100_000 {
        match reader
            .step(&mut WorkBudget::new(1), &AtomicBool::new(false))
            .unwrap()
        {
            Step::NeedInput(request) => {
                let is_body = request.offset == body_start as u64;
                feed.supply(&mut reader, request).unwrap();
                if is_body {
                    supplied_body = true;
                    break;
                }
            }
            Step::Yield | Step::Ready(Event::Envelope(_)) => (),
            other => panic!("reach first actual source span before receipt: {other:?}"),
        }
    }
    assert!(supplied_body);
    let mut first_span_work = WorkBudget::new(11);
    assert!(matches!(
        reader
            .step(&mut first_span_work, &AtomicBool::new(false))
            .unwrap(),
        Step::Yield
    ));
    assert_eq!(first_span_work.spent(), 11);
    assert_eq!(reader.position(), body_start as u64 + 11);
    let position = reader.position();
    let used = pool.used();
    let mut zero = WorkBudget::new(0);
    assert!(matches!(
        reader.step(&mut zero, &AtomicBool::new(false)).unwrap(),
        Step::Yield
    ));
    assert_eq!(
        (reader.position(), pool.used(), zero.spent()),
        (position, used, 0)
    );
    let (receipt, _) = seek(&mut reader, &mut feed, 1).unwrap();
    assert_eq!(receipt, expected.receipt);
    assert_eq!(drain(&mut reader, &mut feed, 1).unwrap(), expected.packets);
    drop((reader, feed));
    assert_eq!(pool.used(), baseline);
}

#[test]
fn scan_prefix_caller_pressure_can_be_released_without_losing_seek_progress() {
    let fixture = repeated(1, 4096);
    let expected = run(&fixture.raw, 64, 8192, false, 0);
    let pool = Budget::new(16 * 1024).unwrap();
    let baseline = pool.used();
    let mut reader = new_reader(&pool, &fixture.raw, Limits::default());
    let mut feed = Feed::new(&fixture.raw, 64);
    open(&mut reader, &mut feed).unwrap();
    let mut caller = Some(
        pool.reserve(pool.available().checked_sub(1024).unwrap())
            .unwrap(),
    );
    reader.seek_for_playback(0, 0).unwrap();
    let mut receipt = None;
    for _ in 0..200_000 {
        let mut work = WorkBudget::new(8192);
        match reader.step(&mut work, &AtomicBool::new(false)).unwrap() {
            Step::NeedInput(request) => feed.supply(&mut reader, request).unwrap(),
            Step::Backpressure(_) => {
                assert!(
                    caller.is_some(),
                    "caller-retained pressure must be sufficient to explain rejection"
                );
                let position = reader.position();
                let mut zero = WorkBudget::new(0);
                assert!(matches!(
                    reader.step(&mut zero, &AtomicBool::new(false)).unwrap(),
                    Step::Yield | Step::Backpressure(_)
                ));
                assert_eq!((reader.position(), zero.spent()), (position, 0));
                drop(caller.take());
            }
            Step::Ready(Event::Seek(value)) => {
                receipt = Some(Receipt::from(value));
                break;
            }
            Step::Ready(Event::Packet(_)) => panic!("no packet before seek completion"),
            Step::Yield | Step::Ready(_) => (),
            other @ Step::End(_) => {
                panic!("transient pressure cannot become permanent exhaustion: {other:?}")
            }
        }
        assert!(work.spent() <= 8192);
    }
    // If the optimized scan needs no allocation, it need not invent pressure.
    // In either path the normal output replay retains its original requirements.
    drop(caller);
    assert_eq!(receipt.unwrap(), expected.receipt);
    assert_eq!(
        drain(&mut reader, &mut feed, 8192).unwrap(),
        expected.packets
    );
    drop((reader, feed));
    assert_eq!(pool.used(), baseline);
}

#[test]
fn scan_prefix_short_prefix_and_missing_timestamp_keep_body_error_order() {
    for body in [vec![0x81], vec![0x81, 0], vec![1, 0, 0, 0, 0, 0, 1]] {
        let fixture = file(&entry(1, 1, &[]), &[], &[cluster(0, e(0xa3, &body))]);
        assert!(matches!(seek_error(&fixture, None, 64), Error::Truncated));
    }
    let block = simple(1, 1, 0, 0x80, &[b'x'; 128]);
    let fixture = file(&entry(1, 1, &[]), &[], &[e(0x1f43b675, &block)]);
    assert!(matches!(
        seek_error(&fixture, None, 64),
        Error::Invalid("Block before Cluster Timestamp")
    ));
    let cut = fixture.raw.len() - 8;
    assert!(matches!(
        seek_error(&fixture, Some((cut, false)), 64),
        Error::Truncated
    ));
    assert!(matches!(
        seek_error(&fixture, Some((cut, true)), 64),
        Error::Transport
    ));
}

#[test]
fn scan_prefix_declared_block_and_overall_scan_limits_stay_permanent() {
    let fixture = repeated(2, 128);
    for (limits, expected) in [
        (
            Limits {
                block_bytes: 64,
                ..Limits::default()
            },
            Error::Limit {
                requested: 132,
                maximum: 64,
            },
        ),
        (
            Limits {
                scan_bytes: fixture.clusters - 1,
                ..Limits::default()
            },
            Error::Limit {
                requested: 132,
                maximum: 131,
            },
        ),
    ] {
        let pool = Budget::new(128 * 1024).unwrap();
        let mut reader = new_reader(&pool, &fixture.raw, limits);
        let mut feed = Feed::new(&fixture.raw, 64);
        open(&mut reader, &mut feed).unwrap();
        reader.seek_for_playback(0, 0).unwrap();
        assert_eq!(seek(&mut reader, &mut feed, 8192).unwrap_err(), expected);
    }
}

#[test]
fn scan_prefix_real_subtitle_recovery_prefix_preserves_all_native_suffix_rows() {
    const RAW: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/seek-subtitle-recovery/observed-11.mkv"
    ));
    const NATIVE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/seek-subtitle-recovery/native-11.tsv"
    ));
    let a = run(RAW, 512, 8192, false, 8_000_000_000);
    let b = run(RAW, 1, 1, false, 8_000_000_000);
    assert_eq!(a.receipt, b.receipt);
    assert_eq!(a.packets, b.packets);
    assert_eq!(a.packets.len(), 78);
    assert_eq!(a.packets.len(), NATIVE.lines().count());
    assert_eq!(
        a.packets
            .iter()
            .map(|packet| packet.payload.len())
            .sum::<usize>(),
        76_247
    );
    for (packet, line) in a.packets.iter().zip(NATIVE.lines()) {
        let fields: Vec<_> = line.split('\t').collect();
        assert_eq!(fields.len(), 8);
        let signed = |text: &str| {
            if text == "null" {
                None
            } else {
                Some(text.parse::<i64>().unwrap())
            }
        };
        let unsigned = |text: &str| {
            if text == "null" {
                None
            } else {
                Some(text.parse::<u64>().unwrap())
            }
        };
        assert_eq!(packet.track, fields[0].parse::<usize>().unwrap());
        assert_eq!(packet.pts, signed(fields[1]));
        assert_eq!(signed(fields[2]), None);
        assert_eq!(packet.duration, unsigned(fields[3]));
        assert_eq!(packet.key, fields[4] == "true");
        assert_eq!(packet.padding, fields[6].parse::<i64>().unwrap());
        let hex: String = packet
            .payload
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(hex, fields[7]);
    }
    assert_eq!(
        (a.packets[0].track, a.packets[0].pts, a.packets[0].duration),
        (2, Some(7_200_000_000), None)
    );
}

fn seek_with_quanta(reader: &mut Reader, feed: &mut Feed<'_>, quanta: &[u64]) -> Receipt {
    for &quantum in quanta.iter().cycle().take(200_000) {
        let mut work = WorkBudget::new(quantum);
        let step = reader.step(&mut work, &AtomicBool::new(false)).unwrap();
        assert!(work.spent() <= quantum);
        match step {
            Step::NeedInput(request) => {
                let current = reader.request();
                assert_eq!(
                    (request.source, request.token, request.offset),
                    (current.source, current.token, current.offset)
                );
                assert!(request.maximum <= current.maximum);
                feed.supply(reader, request).unwrap();
            }
            Step::Ready(Event::Seek(receipt)) => return receipt.into(),
            Step::Ready(Event::Packet(_)) => panic!("packet before seek receipt"),
            Step::Yield | Step::Ready(_) => (),
            other => panic!("seek did not finish: {other:?}"),
        }
    }
    panic!("seek stalled");
}

#[test]
fn fragmented_scan_replays_the_selected_packet_and_its_suffix() {
    let fixture = file(
        &[entry(1, 1, &[]), entry(17, 17, &[])].concat(),
        &[],
        &[
            cluster(
                0,
                [
                    simple(1, 1, 10, 0x80, b"late"),
                    simple(1, 1, 5, 0x80, b"first"),
                    simple(17, 1, 6, 0, b"sub"),
                ]
                .concat(),
            ),
            cluster(
                0,
                [
                    simple(1, 1, 7, 0x80, b"best"),
                    simple(1, 1, 5, 0x80, b"last"),
                ]
                .concat(),
            ),
        ],
    );
    for (chunk, quanta) in [
        (1, vec![0, 1, 0, 7]),
        (7, vec![1]),
        (64, vec![7]),
        (8192, vec![8192]),
    ] {
        let pool = Budget::new(4 * 1024 * 1024).unwrap();
        let baseline = pool.used();
        let mut reader = new_reader(&pool, &fixture.raw, Limits::default());
        let mut feed = Feed::new(&fixture.raw, chunk);
        feed.hidden = true;
        feed.hold = true;
        open(&mut reader, &mut feed).unwrap();
        reader.seek_previous(0, 8_000_000).unwrap();
        let receipt = seek_with_quanta(&mut reader, &mut feed, &quanta);
        assert_eq!(receipt.actual, 7_000_000);
        assert!(!receipt.indexed);
        let packets = drain(&mut reader, &mut feed, 7).unwrap();
        assert_eq!(
            packets
                .iter()
                .map(|p| p.payload.as_slice())
                .collect::<Vec<_>>(),
            [b"best", b"last"]
        );
        drop((reader, feed));
        assert_eq!(pool.used(), baseline);
    }
}

#[test]
fn repeated_seeks_restore_the_initialization_at_each_landing() {
    let fixture = file(
        &entry(1, 1, &u(0x55ee, 1)),
        &[],
        &[
            cluster(0, group(false)),
            cluster(1, simple(1, 1, 0, 0x80, b"best")),
            cluster(2, [group(false), simple(1, 1, 1, 0, b"tail")].concat()),
        ],
    );
    let pool = Budget::new(4 * 1024 * 1024).unwrap();
    let baseline = pool.used();
    let mut reader = new_reader(&pool, &fixture.raw, Limits::default());
    let mut feed = Feed::new(&fixture.raw, 7);
    feed.hidden = true;
    open(&mut reader, &mut feed).unwrap();
    for target in [1_000_000, 0, 2_000_000, 1_000_000] {
        reader.seek_for_playback(0, target).unwrap();
        let receipt = seek_with_quanta(&mut reader, &mut feed, &[0, 1, 7]);
        let packets = drain(&mut reader, &mut feed, 1).unwrap();
        assert_eq!(receipt.requested, target);
        assert_eq!(packets[0].pts, Some(receipt.actual));
        assert_eq!(packets[0].tracks[0].initialization, b"new-state");
    }
    drop((reader, feed));
    assert_eq!(pool.used(), baseline);
}

#[test]
fn pull_seek_before_first_keyframe_requires_playback_policy() {
    let clusters = [(20, 0, b"n"), (100, 0x80, b"a"), (200, 0x80, b"b")]
        .map(|(time, flags, payload)| cluster(time, simple(1, 1, 0, flags, payload)));
    let fixture = file(&entry(1, 1, &u(0x56bb, 80_000_000)), &[], &clusters);

    for indexed in [false, true] {
        let pool = Budget::new(4 * 1024 * 1024).unwrap();
        let (mut reader, mut feed) = if indexed {
            immutable_fixture(&fixture.raw, Limits::default())
        } else {
            (
                new_reader(&pool, &fixture.raw, Limits::default()),
                Feed::new(&fixture.raw, 7),
            )
        };
        open(&mut reader, &mut feed).unwrap();
        if indexed {
            drain(&mut reader, &mut feed, 8192).unwrap();
        }

        // These exercise negative preroll, a positive target before the
        // first keyframe, and a prior keyframe with a later one available.
        for target in [0, 90_000_000, 230_000_000] {
            reader.seek_for_playback(0, target).unwrap();
            let (landing, _) = seek(&mut reader, &mut feed, 1).unwrap();
            assert_eq!(landing.actual, 100_000_000);
            assert_eq!(landing.discard_until, target);
            assert_eq!(landing.preroll, 80_000_000);
            assert_eq!(landing.indexed, indexed);
            assert_eq!(landing.scanned == 0, indexed);
            let packets = drain(&mut reader, &mut feed, 128).unwrap();
            let replay: Vec<_> = packets
                .iter()
                .map(|p| (p.pts, p.key, p.payload.as_slice()))
                .collect();
            assert_eq!(
                replay,
                [
                    (Some(100_000_000), true, b"a".as_slice()),
                    (Some(200_000_000), true, b"b".as_slice()),
                ]
            );
        }

        reader.seek_previous(0, 90_000_000).unwrap();
        assert!(matches!(
            seek(&mut reader, &mut feed, 1),
            Err(Error::Unsupported("no previous random-access block"))
        ));
    }
}

#[test]
fn immutable_playback_seek_reuses_complete_index_and_earliest_equal_timestamp() {
    let clusters = [(0, b"a"), (100, b"b"), (100, b"c"), (200, b"d")]
        .map(|(time, payload)| cluster(time, simple(1, 1, 0, 0x80, payload)));
    let fixture = file(&entry(1, 1, &[]), &[], &clusters);
    let (mut reader, mut feed) = immutable_fixture(&fixture.raw, Limits::default());
    open(&mut reader, &mut feed).unwrap();
    drain(&mut reader, &mut feed, 8192).unwrap();
    for target in [200_000_000, 100_000_000, 300_000_000, 0] {
        let baseline = run(&fixture.raw, 7, 8192, true, target);
        reader.seek_for_playback(0, target).unwrap();
        let (receipt, work) = seek(&mut reader, &mut feed, 1).unwrap();
        assert!(receipt.indexed);
        assert_eq!(receipt.scanned, 0);
        assert_eq!(receipt.actual, baseline.receipt.actual);
        assert_eq!(receipt.from_start, baseline.receipt.from_start);
        assert_eq!(receipt.discard_until, baseline.receipt.discard_until);
        assert_eq!(receipt.preroll, baseline.receipt.preroll);
        assert!(work < baseline.work);
        let packets = drain(&mut reader, &mut feed, 128).unwrap();
        let payloads: Vec<_> = packets.iter().map(|packet| &packet.payload).collect();
        let expected: Vec<_> = baseline
            .packets
            .iter()
            .map(|packet| &packet.payload)
            .collect();
        assert_eq!(payloads, expected);
    }
}

#[test]
fn immutable_seek_falls_back_for_incomplete_unordered_bounded_and_stateful_sources() {
    let first = cluster(0, simple(1, 1, 0, 0x80, b"a"));
    let second = cluster(100, simple(1, 1, 0, 0x80, b"b"));
    let plain = file(&entry(1, 1, &[]), &[], &[first.clone(), second.clone()]);
    let unordered = file(&entry(1, 1, &[]), &[], &[second, first.clone()]);
    let state = cluster(100, group(false));
    let stateful = file(&entry(1, 1, &u(0x55ee, 1)), &[], &[first, state]);
    for (fixture, complete, index_entries) in [
        (&plain, false, 8),
        (&unordered, true, 8),
        (&plain, true, 1),
        (&stateful, true, 8),
    ] {
        let limits = Limits {
            index_entries,
            ..Limits::default()
        };
        let (mut reader, mut feed) = immutable_fixture(&fixture.raw, limits);
        open(&mut reader, &mut feed).unwrap();
        if complete {
            drain(&mut reader, &mut feed, 8192).unwrap();
        }
        reader.seek_for_playback(0, 100_000_000).unwrap();
        let (receipt, _) = seek(&mut reader, &mut feed, 8192).unwrap();
        assert!(!receipt.indexed);
        assert_eq!(receipt.actual, 100_000_000);
        assert!(receipt.scanned > 0);
    }
}

#[test]
fn immutable_cold_seek_coalesces_refills_and_keeps_scan_faults() {
    let fixture = repeated(48, 200);
    let target = 16_000_000;
    let limits = Limits::default();
    for fault in [
        None,
        Some((fixture.raw.len() - 1, false)),
        Some((fixture.raw.len() - 1, true)),
    ] {
        let (mut fast, mut fast_feed) = immutable_fixture(&fixture.raw, limits);
        let pool = Budget::new(4 * 1024 * 1024).unwrap();
        let mut ordinary = new_reader(&pool, &fixture.raw, limits);
        let mut ordinary_feed = Feed::new(&fixture.raw, 4096);
        open(&mut ordinary, &mut ordinary_feed).unwrap();
        open(&mut fast, &mut fast_feed).unwrap();

        fast_feed.chunk = 4096;
        ordinary_feed.fault = fault;
        fast_feed.fault = fault;
        ordinary_feed.requests = 0;
        fast_feed.requests = 0;
        ordinary.seek_for_playback(0, target).unwrap();
        fast.seek_for_playback(0, target).unwrap();
        let ordinary_result = seek(&mut ordinary, &mut ordinary_feed, 8192);
        let fast_result = seek(&mut fast, &mut fast_feed, 8192);
        assert!(fast_feed.requests < ordinary_feed.requests);
        match (ordinary_result, fast_result) {
            (Ok((expected, _)), Ok((receipt, _))) => assert_eq!(receipt, expected),
            (Err(expected), Err(error)) => assert_eq!(error, expected),
            (ordinary, fast) => panic!("ordinary {ordinary:?}, immutable {fast:?}"),
        }
    }
}

/// One audio track of a Segment without video.
struct Audio {
    codec: &'static [u8],
    fields: Vec<u8>,
    delay_ns: i64,
    /// Block timestamps in milliseconds, by Cluster.
    clusters: Vec<Vec<u64>>,
}

/// AAC at 44.1 kHz, AC-3 and Opus at 48 kHz: four Clusters of twelve frames each. The
/// Opus track has a CodecDelay of 7 ms and a SeekPreRoll of 80 ms.
fn audio_tracks() -> [Audio; 3] {
    let rate = |hz: f64| e(0xe1, &e(0xb5, &hz.to_be_bytes()));
    let clusters = |tick: fn(u64) -> u64| {
        let ticks: Vec<_> = (0..48).map(tick).collect();
        ticks.chunks(12).map(<[u64]>::to_vec).collect()
    };
    let head = b"OpusHead\x01\x02\x38\x01\x80\xbb\0\0\0\0\0";
    [
        Audio {
            codec: b"A_AAC",
            fields: [e(0x63a2, &[0x12, 0x10]), rate(44_100.0)].concat(),
            delay_ns: 0,
            clusters: clusters(|frame| (frame * 1024 * 1000 + 22_050) / 44_100),
        },
        Audio {
            codec: b"A_AC3",
            fields: rate(48_000.0),
            delay_ns: 0,
            clusters: clusters(|frame| frame * 32),
        },
        Audio {
            codec: b"A_OPUS",
            fields: [
                e(0x63a2, head),
                u(0x56aa, 7_000_000),
                u(0x56bb, 80_000_000),
                rate(48_000.0),
            ]
            .concat(),
            delay_ns: 7_000_000,
            clusters: clusters(|frame| frame * 20 + 1),
        },
    ]
}

impl Audio {
    fn pts(&self, tick: u64) -> i64 {
        tick as i64 * 1_000_000 - self.delay_ns
    }
    /// The latest Block at or before `target`.
    fn landing(&self, target: i64) -> u64 {
        let mut ticks = self.clusters.iter().flatten();
        *ticks.rfind(|tick| self.pts(**tick) <= target).unwrap()
    }
    /// A file whose Cues hold a time in milliseconds, a Cluster and an error in that
    /// Cluster's position. Each payload is its Block's timestamp.
    fn file(&self, cues: &[(u64, usize, u64)]) -> Vec<u8> {
        let tracks = e(
            0x1654_ae6b,
            &e(
                0xae,
                &[
                    u(0xd7, 1),
                    u(0x73c5, 1),
                    u(0x83, 2),
                    e(0x86, self.codec),
                    self.fields.clone(),
                ]
                .concat(),
            ),
        );
        let clusters: Vec<_> = self
            .clusters
            .iter()
            .map(|ticks| {
                let blocks: Vec<_> = ticks
                    .iter()
                    .map(|tick| simple(1, 1, (tick - ticks[0]) as i16, 0x80, &tick.to_be_bytes()))
                    .collect();
                cluster(ticks[0], blocks.concat())
            })
            .collect();
        let index = |media: usize| {
            let points: Vec<_> = cues
                .iter()
                .map(|&(tick, at, error)| {
                    let position = media + clusters[..at].iter().map(Vec::len).sum::<usize>();
                    let track = [u(0xf7, 1), u(0xf1, position as u64 + error)].concat();
                    e(0xbb, &[u(0xb3, tick), e(0xb7, &track)].concat())
                })
                .collect();
            if points.is_empty() {
                Vec::new()
            } else {
                e(0x1c53_bb6b, &points.concat())
            }
        };
        let media = tracks.len() + index(0).len();
        ebml_kit::mkv(&[tracks, index(media), clusters.concat()].concat())
    }
    /// A Cue for the first Block of every Cluster.
    fn cued(&self) -> Vec<(u64, usize, u64)> {
        let starts = self.clusters.iter().enumerate();
        starts.map(|(at, ticks)| (ticks[0], at, 0)).collect()
    }
}

/// The timestamp of a packet of [`Audio::file`].
fn tick(packet: &PacketView) -> u64 {
    u64::from_be_bytes(packet.payload.as_slice().try_into().unwrap())
}

#[test]
fn audio_lands_on_the_last_block_at_or_before_the_target() {
    let [aac, ac3, opus] = audio_tracks();
    assert_eq!(aac.pts(aac.landing(1_010_000_000)), 998_000_000);
    assert_eq!(ac3.pts(ac3.landing(127_600_000)), 96_000_000);
    assert_eq!(opus.pts(opus.landing(500_000_000)), 494_000_000);
    for audio in [aac, ac3, opus] {
        let (cued, plain) = (audio.file(&audio.cued()), audio.file(&[]));
        for target in [0, 127_600_000, 128_000_000, 500_000_000, 900_000_000] {
            let landing = audio.landing(target);
            for (raw, indexed) in [(&cued, true), (&plain, false)] {
                for (chunk, quantum) in [(4096, 8192), (7, 1)] {
                    let run = run_mode(raw, chunk, quantum, false, target, false);
                    assert_eq!(run.receipt.actual, audio.pts(landing), "{target}");
                    assert_eq!(run.receipt.indexed, indexed);
                    assert_eq!((run.receipt.preroll, tick(&run.packets[0])), (0, landing));
                }
            }
        }
    }
}

#[test]
fn audio_playback_replays_the_cluster_of_the_target_less_the_preroll() {
    for (audio, preroll) in audio_tracks().into_iter().zip([0, 0, 80_000_000]) {
        let raw = audio.file(&audio.cued());
        let last = audio.clusters[3][0];
        for target in [500_000_000, 900_000_000, audio.pts(last) + 90_000_000] {
            let run = run(&raw, 4096, 8192, false, target);
            let wanted = target - preroll as i64;
            let starts = audio.clusters.iter().map(|ticks| ticks[0]);
            let start = starts.filter(|tick| audio.pts(*tick) <= wanted).last();
            // After the last Cue the landing is the last Block before the preroll.
            let landing = start.map(|start| {
                if start == last {
                    audio.landing(wanted)
                } else {
                    start
                }
            });
            assert_eq!(
                Some(run.receipt.actual),
                landing.map(|tick| audio.pts(tick))
            );
            assert_eq!(Some(tick(&run.packets[0])), start);
            assert_eq!(run.receipt.preroll, preroll);
            assert_eq!(run.receipt.discard_until, target);
            assert!(run.receipt.indexed);
        }
    }
}

#[test]
fn audio_without_a_preceding_cue_or_with_a_stale_one_is_scanned() {
    for audio in audio_tracks() {
        let second = audio.clusters[1][0];
        for cues in [
            // The first Cue follows the target.
            vec![(second, 1, 0)],
            // The chosen Cue points past its Cluster's start, or gives a time at which
            // no Block starts.
            vec![(audio.clusters[0][0], 0, 1), (second, 1, 0)],
            vec![(audio.clusters[0][0] + 3, 0, 0), (second, 1, 0)],
        ] {
            let raw = audio.file(&cues);
            let landing = audio.landing(130_000_000);
            let exact = run_mode(&raw, 4096, 8192, false, 130_000_000, false);
            assert_eq!(exact.receipt.actual, audio.pts(landing));
            assert!(!exact.receipt.indexed);
            assert_eq!(tick(&exact.packets[0]), landing);
            let playback = run(&raw, 4096, 8192, false, 130_000_000);
            assert!(!playback.receipt.indexed && playback.receipt.from_start);
            assert_eq!(tick(&playback.packets[0]), audio.clusters[0][0]);
        }
    }
}

#[test]
fn audio_before_the_block_of_the_next_cue_is_found_in_its_cluster() {
    for audio in audio_tracks() {
        let cues = [
            (audio.clusters[0][0], 0, 0),
            (audio.clusters[1][6], 1, 0),
            (audio.clusters[2][6], 2, 0),
        ];
        let raw = audio.file(&cues);
        let landing = audio.clusters[1][3];
        let run = run_mode(&raw, 4096, 8192, false, audio.pts(landing) + 1, false);
        assert_eq!(run.receipt.actual, audio.pts(landing));
        assert!(run.receipt.indexed);
    }
}

#[test]
fn audio_beside_video_is_refused_and_the_reader_goes_on() {
    let clusters = [cluster(
        0,
        [simple(1, 1, 0, 0x80, b"v"), simple(2, 1, 0, 0x80, b"a")].concat(),
    )];
    let entries = [entry(1, 1, &[]), entry(2, 2, &[])].concat();
    let fixture = file(&entries, &[], &clusters);
    let pool = Budget::new(256 * 1024).unwrap();
    let mut reader = new_reader(&pool, &fixture.raw, Limits::default());
    let mut feed = Feed::new(&fixture.raw, 64);
    open(&mut reader, &mut feed).unwrap();
    for track in [1, 2] {
        assert!(matches!(
            reader.seek_for_playback(track, 0),
            Err(Error::Unsupported(_))
        ));
    }
    assert_eq!(drain(&mut reader, &mut feed, 8192).unwrap().len(), 2);
}

#[test]
fn audio_beside_subtitles_and_other_audio_replays_every_track() {
    let clusters = [0, 1000].map(|time| {
        cluster(
            time,
            [
                simple(1, 1, 0, 0x80, b"a"),
                simple(2, 1, 0, 0x80, b"b"),
                simple(3, 1, 0, 0x80, b"s"),
                simple(1, 1, 500, 0x80, b"a"),
            ]
            .concat(),
        )
    });
    let entries = [entry(1, 2, &[]), entry(2, 2, &[]), entry(3, 17, &[])].concat();
    let fixture = file(&entries, &[], &clusters);
    let run = run(&fixture.raw, 4096, 8192, false, 1_200_000_000);
    assert_eq!(run.receipt.actual, 1_000_000_000);
    let tracks: Vec<_> = run.packets.iter().map(|packet| packet.track).collect();
    assert_eq!(tracks, [0, 1, 2, 0]);
}
