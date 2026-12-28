use super::*;
use crate::Event;
use crate::ebml_kit::{crc32, element, mkv, track, uint};
use crate::seek_scan_kit::{Feed, new_reader};
use crate::test_kit;
use crate::test_kit::{exact_floor, seed_configuration};
use std::io::Cursor;
use triergon_core::{SourceId, Step};

fn epoch_target(pool: &Budget) -> (ElementReader, EpochTarget, Vec<u8>, u64) {
    let first_body = [
        uint(0xe7, 0),
        element(
            0xa3,
            &[vec![0x81, 0, 0, 0x80], vec![b'x'; 32 * 1024]].concat(),
        ),
    ]
    .concat();
    let first = element(0x1f43b675, &first_body);
    let second = element(
        0x1f43b675,
        &[uint(0xe7, 10), element(0xa3, &[0x81, 0, 0, 0x80, b'y'])].concat(),
    );
    let raw = mkv(&[first.clone(), second].concat());
    let reader = test_kit::envelope(pool, SourceId(2011), Some(raw.len() as u64), true, 4096);
    let (mut reader, anchor, raw) = test_kit::cluster_anchor(reader, raw, 7, 64);
    let target = anchor.offset() + first.len() as u64;
    reader
        .begin_internal_cluster_range(&anchor, target)
        .unwrap();
    let replay = loop {
        match reader
            .step(&mut WorkBudget::new(7), &AtomicBool::new(false))
            .unwrap()
        {
            ParseStep::NeedInput(request) => {
                test_kit::feed_envelope(&mut reader, &raw, request, 64).unwrap();
            }
            ParseStep::Event(ElementEvent::Leaf { header, .. }) if header.id == 0xa3 => {
                break reader.block_replay_location(header, Some(10)).unwrap();
            }
            ParseStep::Event(_) | ParseStep::Yield => (),
            other => panic!("authored replay location: {other:?}"),
        }
    };
    let target_context = EpochTarget {
        anchor,
        replay,
        whole_cluster: true,
        reference: None,
        segment_data: 0,
        remaining: 128 * 1024,
    };
    (reader, target_context, raw, target)
}

fn epoch_setup(pool: &Budget) -> (ElementReader, EpochRestoreJob, Vec<u8>, u64) {
    let (reader, target_context, raw, target) = epoch_target(pool);
    let configuration = seed_configuration(pool, &[]).rebind(reader.generation(), 3);
    let job = EpochRestoreJob::new(configuration, target_context, Limits::default(), pool).unwrap();
    (reader, job, raw, target)
}

#[test]
fn epoch_skips_unused_simpleblock_allocation_but_charges_all_source_bytes() {
    let pool = Budget::new(16 * 1024).unwrap();
    let baseline = pool.used();
    let (mut reader, mut job, raw, target) = epoch_setup(&pool);
    let first = job_boundary_start_for_test(&raw);
    let mut result = None;
    for _ in 0..200_000 {
        let mut work = WorkBudget::new(1);
        match job
            .step(&mut reader, &mut work, &AtomicBool::new(false))
            .unwrap()
        {
            ParseStep::NeedInput(request) => {
                test_kit::feed_envelope(&mut reader, &raw, request, 64).unwrap();
            }
            ParseStep::Yield => (),
            ParseStep::Event(value) => {
                result = Some(value);
                break;
            }
            ParseStep::Backpressure(_) => {
                panic!("irrelevant SimpleBlock body must not require a32KiB collected owner")
            }
            other @ ParseStep::Finished => panic!("bounded source epoch: {other:?}"),
        }
        assert!(work.spent() <= 1);
    }
    let result = result.expect("bounded byte scan must finish");
    // Target Cluster header has ID4+size1. No payload byte is excluded from
    // the source-consumption counter even though its unused owner is omitted.
    assert_eq!(result.scanned_bytes, target - first + 5);
    assert_eq!(reader.position(), target);
    assert!(pool.peak() <= pool.limit());
    drop((reader, job, result));
    assert_eq!(pool.used(), baseline);
}

fn job_boundary_start_for_test(raw: &[u8]) -> u64 {
    // Independent fixture byte search, not a production seek/index helper.
    raw.windows(4)
        .position(|bytes| bytes == [0x1f, 0x43, 0xb6, 0x75])
        .unwrap() as u64
}

#[test]
fn epoch_zero_work_and_cancel_preserve_cursor_and_sticky_failure() {
    let pool = Budget::new(16 * 1024).unwrap();
    let (mut reader, mut job, _, _) = epoch_setup(&pool);
    let position = reader.position();
    let cancel = AtomicBool::new(false);
    let mut zero = WorkBudget::new(0);
    assert!(matches!(
        job.step(&mut reader, &mut zero, &cancel).unwrap(),
        ParseStep::Yield
    ));
    assert_eq!((reader.position(), zero.spent()), (position, 0));
    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(matches!(
        job.step(&mut reader, &mut WorkBudget::new(1), &cancel),
        Err(Error::Cancelled)
    ));
    cancel.store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(
        job.step(&mut reader, &mut WorkBudget::new(1), &cancel)
            .is_err()
    );
    assert_eq!(reader.position(), position);
}

struct SeekFixture {
    raw: Vec<u8>,
    prefix: usize,
    target_prefix: usize,
    target_header: usize,
    all_clusters: usize,
}

fn checkpoint_file(indexed: bool, states: bool, bad_crc: bool, false_state: bool) -> SeekFixture {
    let video = track(1, 1, &element(0x63a2, b"video-initial"));
    let audio = track(2, 2, &element(0x63a2, b"audio-initial"));
    let tracks = element(0x1654ae6b, &[video, audio].concat());
    let simple = |track: u8, value: u8| element(0xa3, &[0x80 | track, 0, 0, 0x80, value]);
    let group = |track: u8, value: u8, state: &[u8], corrupt: bool| {
        let block = element(0xa1, &[0x80 | track, 0, 0, 0, value]);
        let body = [block.clone(), element(0xa4, state)].concat();
        let crc = crc32(&body) ^ u32::from(corrupt);
        let checksum = element(0xbf, &crc.to_le_bytes());
        let encoded_body = [checksum.clone(), body].concat();
        let encoded = element(0xa0, &encoded_body);
        let state_offset = encoded.len() - encoded_body.len() + checksum.len() + block.len();
        (encoded, state_offset)
    };
    let (video_first, video_state_offset) = if states {
        group(1, b'0', b"video-before", bad_crc)
    } else {
        (simple(1, b'0'), 0)
    };
    let audio_first = if states {
        group(2, b'a', b"audio-before", false).0
    } else {
        simple(2, b'a')
    };
    let first_body = [uint(0xe7, 0), video_first, audio_first].concat();
    let first = element(0x1f43b675, &first_body);
    let timestamp = uint(0xe7, 10);
    let before_rap = [timestamp.clone(), simple(2, b'b')].concat();
    let second_body = [before_rap.clone(), simple(1, b'1')].concat();
    let second = element(0x1f43b675, &second_body);
    let third_body = [
        uint(0xe7, 20),
        if states {
            group(1, b'2', b"video-after", false).0
        } else {
            simple(1, b'2')
        },
        if states {
            group(2, b'c', b"audio-after", false).0
        } else {
            simple(2, b'c')
        },
    ]
    .concat();
    let third = element(0x1f43b675, &third_body);
    let cues = |cluster, state| {
        element(
            0x1c53bb6b,
            &element(
                0xbb,
                &[
                    uint(0xb3, 10),
                    element(
                        0xb7,
                        &[
                            uint(0xf7, 1),
                            uint(0xf1, cluster),
                            uint(0xf0, before_rap.len() as u64),
                            uint(0x5378, 2),
                            uint(0xea, state),
                        ]
                        .concat(),
                    ),
                ]
                .concat(),
            ),
        )
    };
    let index_size = if indexed { cues(0, 0).len() } else { 0 };
    let first_position = tracks.len() + index_size;
    let state_position =
        first_position + first.len() - first_body.len() + uint(0xe7, 0).len() + video_state_offset;
    let index = if indexed {
        cues(
            (first_position + first.len()) as u64,
            if states && !false_state {
                state_position as u64
            } else {
                0
            },
        )
    } else {
        Vec::new()
    };
    assert_eq!(index.len(), index_size);
    let body = [tracks, index, first.clone(), second.clone(), third.clone()].concat();
    SeekFixture {
        raw: mkv(&body),
        prefix: first.len(),
        target_prefix: second.len(),
        target_header: second.len() - second_body.len(),
        all_clusters: first.len() + second.len() + third.len(),
    }
}

#[test]
fn epoch_validated_unchanged_target_prefix_is_not_read_twice_for_epoch_proof() {
    let fixture = checkpoint_file(true, false, false, false);
    let expected = fixture.target_prefix + fixture.prefix + fixture.target_header;
    let mut reader =
        crate::BlockingReader::open(Cursor::new(fixture.raw).into(), Limits::default()).unwrap();
    let receipt = reader
        .seek_for_playback(0, 10_000_000, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(
        receipt.scanned_bytes, expected as u64,
        "Cue target validated fully once; prefix epoch stops at proven unchanged Cluster boundary"
    );
    let audio = reader
        .next_typed_packet(&AtomicBool::new(false))
        .unwrap()
        .unwrap();
    let video = reader
        .next_typed_packet(&AtomicBool::new(false))
        .unwrap()
        .unwrap();
    assert_eq!(
        (audio.packet.track, audio.packet.data.as_ref()),
        (1, &b"b"[..])
    );
    assert_eq!(
        (video.packet.track, video.packet.data.as_ref()),
        (0, &b"1"[..])
    );
}

#[test]
fn epoch_missing_index_reuses_all_track_configuration_at_validated_scan_boundary() {
    let fixture = checkpoint_file(false, true, false, false);
    let expected = fixture.all_clusters;
    let pool = Budget::new(256 * 1024).unwrap();
    let baseline = pool.used();
    let mut reader =
        crate::BlockingReader::open_in(Cursor::new(fixture.raw).into(), Limits::default(), &pool)
            .unwrap();
    let receipt = reader
        .seek_for_playback(0, 10_000_000, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(
        receipt.scanned_bytes, expected as u64,
        "the full fallback scan already proved the actual all-track boundary; no second prefix pass"
    );
    let packet = reader
        .next_typed_packet(&AtomicBool::new(false))
        .unwrap()
        .unwrap();
    assert_eq!(packet.packet.data.as_ref(), b"b");
    assert_eq!(
        packet.configuration.initialization(0).unwrap().data,
        b"video-before"
    );
    assert_eq!(
        packet.configuration.initialization(1).unwrap().data,
        b"audio-before"
    );
    drop(reader);
    assert_eq!(
        packet.configuration.initialization(0).unwrap().data,
        b"video-before"
    );
    drop(packet);
    assert_eq!(pool.used(), baseline);
}

#[test]
fn epoch_unchanged_target_proof_still_restores_prior_states_on_every_track() {
    let fixture = checkpoint_file(true, true, false, false);
    let mut reader =
        crate::BlockingReader::open(Cursor::new(fixture.raw).into(), Limits::default()).unwrap();
    reader
        .seek_for_playback(0, 10_000_000, &AtomicBool::new(false))
        .unwrap();
    let packet = reader
        .next_typed_packet(&AtomicBool::new(false))
        .unwrap()
        .unwrap();
    assert_eq!(
        packet.configuration.initialization(0).unwrap().data,
        b"video-before"
    );
    assert_eq!(
        packet.configuration.initialization(1).unwrap().data,
        b"audio-before"
    );
}

#[test]
fn epoch_prefix_bad_crc_fails_and_a_false_initial_state_is_replaced_by_the_source_state() {
    let cancel = AtomicBool::new(false);
    let open = |bad_crc, false_state| {
        let fixture = checkpoint_file(true, true, bad_crc, false_state);
        crate::BlockingReader::open(Cursor::new(fixture.raw).into(), Limits::default()).unwrap()
    };
    assert!(
        open(true, false)
            .seek_for_playback(0, 10_000_000, &cancel)
            .is_err()
    );
    let mut reader = open(false, true);
    let receipt = reader.seek_for_playback(0, 10_000_000, &cancel).unwrap();
    assert!(!receipt.used_index);
    let packet = reader.next_typed_packet(&cancel).unwrap().unwrap();
    for (track, state) in [(0, &b"video-before"[..]), (1, b"audio-before")] {
        assert_eq!(
            packet.configuration.initialization(track).unwrap().data,
            state
        );
    }
}

#[test]
fn epoch_foreign_pool_configuration_is_rejected_before_range_io() {
    let pool = Budget::new(16 * 1024).unwrap();
    let (_, target, _, _) = epoch_target(&pool);
    let other = Budget::new(16 * 1024).unwrap();
    assert!(matches!(
        EpochRestoreJob::new(
            seed_configuration(&other, &[]),
            target,
            Limits::default(),
            &pool
        ),
        Err(Error::ForeignPool)
    ));
}

#[test]
fn epoch_skipped_payload_keeps_the_full_remaining_scan_limit() {
    let pool = Budget::new(16 * 1024).unwrap();
    let (mut reader, mut target, raw, _) = epoch_target(&pool);
    target.remaining = 64;
    let configuration = seed_configuration(&pool, &[]).rebind(reader.generation(), 3);
    let mut job = EpochRestoreJob::new(configuration, target, Limits::default(), &pool).unwrap();
    let mut error = None;
    for _ in 0..1000 {
        let mut work = WorkBudget::new(1);
        match job.step(&mut reader, &mut work, &AtomicBool::new(false)) {
            Ok(ParseStep::NeedInput(request)) => {
                test_kit::feed_envelope(&mut reader, &raw, request, 64).unwrap();
            }
            Ok(ParseStep::Yield) => (),
            Err(value) => {
                error = Some(value);
                break;
            }
            other => panic!("scan limit must precede unused payload collection: {other:?}"),
        }
        assert!(work.spent() <= 1);
    }
    assert_eq!(
        error,
        Some(Error::Limit {
            requested: 32 * 1024 + 4,
            maximum: 43,
        })
    );
}

/// Opens `raw`, seeks its first track to `target_ns` and reads to the end one unit of
/// work at a time, comparing the listed owners with the pool after each.
fn prove_owners_of_a_seek(raw: &[u8], target_ns: i64) {
    let pool = Budget::new(4 * 1024 * 1024).unwrap();
    let mut reader = new_reader(&pool, raw, Limits::default());
    let mut feed = Feed::new(raw, 7);
    let (mut sought, mut landed, mut packets) = (false, false, 0);
    for _ in 0..100_000 {
        if reader.is_ready() && !sought {
            reader.seek_for_playback(0, target_ns).unwrap();
            sought = true;
        }
        match reader
            .step(&mut WorkBudget::new(1), &AtomicBool::new(false))
            .unwrap()
        {
            Step::NeedInput(request) => feed.supply(&mut reader, request).unwrap(),
            Step::Ready(Event::Seek(_)) => landed = true,
            Step::Ready(Event::Packet(_)) => packets += usize::from(landed),
            Step::Ready(_) | Step::Yield => (),
            Step::End(_) => {
                assert!(landed && packets != 0);
                return;
            }
            other @ Step::Backpressure(_) => panic!("ample pool must finish: {other:?}"),
        }
        exact_floor(&reader, 0);
    }
    panic!("seek and replay did not finish")
}

#[test]
fn a_seek_lists_every_owner_through_cues_scans_and_codec_states() {
    for (indexed, states) in [(true, true), (true, false), (false, true), (false, false)] {
        let fixture = checkpoint_file(indexed, states, false, false);
        prove_owners_of_a_seek(&fixture.raw, 10_000_000);
    }
}

#[test]
fn a_seek_lists_every_owner_while_it_reads_metadata_behind_the_clusters() {
    let entry = |id: u32, position: usize| {
        let position = u32::try_from(position).unwrap().to_be_bytes();
        element(
            0x4dbb,
            &[
                element(0x53ab, &id.to_be_bytes()),
                element(0x53ac, &position),
            ]
            .concat(),
        )
    };
    let head = |cues, tags| {
        element(
            0x114d9b74,
            &[entry(0x1c53bb6b, cues), entry(0x1254c367, tags)].concat(),
        )
    };
    let tracks = element(0x1654ae6b, &track(1, 1, &[]));
    let block = element(0xa3, &[0x81, 0, 0, 0x80, b'v']);
    let cluster = element(0x1f43b675, &[uint(0xe7, 0), block].concat());
    let first = head(0, 0).len() + tracks.len();
    let positions = [uint(0xf7, 1), uint(0xf1, first as u64)].concat();
    let point = [uint(0xb3, 0), element(0xb7, &positions)].concat();
    let cues = element(0x1c53bb6b, &element(0xbb, &point));
    let tag = [element(0x45a3, b"TITLE"), element(0x4487, b"source")].concat();
    let tags = element(0x1254c367, &element(0x7373, &element(0x67c8, &tag)));
    let behind = first + cluster.len();
    let head = head(behind, behind + cues.len());
    let raw = mkv(&[head, tracks, cluster, cues, tags].concat());
    prove_owners_of_a_seek(&raw, 0);
}
