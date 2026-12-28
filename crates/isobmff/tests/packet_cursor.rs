use crate::common;
use common::child;
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
use triergon_core::{Budget, Error, TimeBase, WorkBudget};
use triergon_isobmff::{
    CursorStatus,
    compat::mov::packets::{
        CompleteSource, DemuxTrack, PacketCursor, PacketLimits, PacketSource, ResumePoint,
        TrackSelection,
    },
    movie::TrackHeader,
    table::SampleTable,
};

type Table = (u32, TimeBase, SampleTable);

fn parse(budget: &Budget, bytes: &[u8]) -> (Vec<Table>, Vec<Range<u64>>) {
    let roots = common::roots(budget, bytes).unwrap();
    let media = roots
        .iter()
        .filter(|root| root.header().kind == *b"mdat")
        .map(|root| root.header().payload_range().unwrap())
        .collect();
    let movie = roots
        .iter()
        .find(|root| root.header().kind == *b"moov")
        .unwrap();
    let tables = common::children(movie, 0)
        .unwrap()
        .iter()
        .filter(|track| track.header().kind == *b"trak")
        .map(|track| {
            let mdia = child(track, b"mdia").unwrap();
            let header = TrackHeader::parse(
                &child(track, b"tkhd").unwrap(),
                &child(&mdia, b"mdhd").unwrap(),
                &child(&mdia, b"hdlr").unwrap(),
            )
            .unwrap();
            let table = common::table(
                child(&child(&mdia, b"minf").unwrap(), b"stbl").unwrap(),
                budget,
                1,
            )
            .unwrap();
            (header.track_id, header.time_base().unwrap(), table)
        })
        .collect();
    (tables, media)
}
fn tracks(tables: &[Table]) -> Vec<DemuxTrack<'_>> {
    tables
        .iter()
        .map(|(id, base, table)| DemuxTrack {
            track_id: *id,
            table,
            fragments: &[],
            media_base: *base,
            edits: None,
        })
        .collect()
}

#[test]
fn demux_cursor_exact_global_sequence_survives_tiny_work_and_held_ready() {
    let budget = Budget::new(2 * 1024 * 1024).unwrap();
    let (tables, media) = parse(&budget, include_bytes!("fixtures/r-multitrack.mov"));
    let sources = tracks(&tables);
    let baseline = budget.used();
    let raw: Vec<_> = tables
        .iter()
        .map(|(_, _, table)| table.raw().bytes().as_ref().to_vec())
        .collect();
    let expected = [
        (1, 1),
        (1, 2),
        (2, 1),
        (2, 2),
        (1, 3),
        (2, 3),
        (1, 4),
        (1, 5),
        (2, 4),
        (1, 6),
        (2, 5),
        (2, 6),
    ];
    for quantum in [1, 7] {
        let mut cursor = PacketCursor::with_source(
            &budget,
            &sources,
            &media,
            PacketLimits::default(),
            PacketSource::Partial,
        )
        .unwrap();
        assert_eq!(
            cursor
                .poll(&mut WorkBudget::new(0), &AtomicBool::new(false))
                .unwrap(),
            CursorStatus::Yield
        );
        let mut actual = Vec::new();
        let mut ended = false;
        for _ in 0..100_000 {
            match cursor
                .poll(&mut WorkBudget::new(quantum), &AtomicBool::new(false))
                .unwrap()
            {
                CursorStatus::Yield => {}
                CursorStatus::End => {
                    ended = true;
                    break;
                }
                CursorStatus::Ready => {
                    let held = budget.used();
                    assert_eq!(
                        cursor
                            .poll(&mut WorkBudget::new(0), &AtomicBool::new(false))
                            .unwrap(),
                        CursorStatus::Ready
                    );
                    assert_eq!(budget.used(), held);
                    let occurrence = cursor.take_occurrence().unwrap();
                    assert_eq!(occurrence.source.range, occurrence.demux.source_range);
                    assert_eq!(
                        occurrence.source.dts_ticks,
                        Some(i128::from(occurrence.demux.dts.unwrap()))
                    );
                    assert!(occurrence.edit.is_none());
                    actual.push((occurrence.track_id, occurrence.source.ordinal));
                }
            }
        }
        assert!(ended, "bounded progress");
        assert_eq!(actual, expected);
        assert_eq!(cursor.validated_samples(), 12);
        drop(cursor);
        assert_eq!(budget.used(), baseline, "all slot/head storage released");
    }
    for ((_, _, table), original) in tables.iter().zip(raw) {
        assert_eq!(table.raw().bytes().as_ref(), original);
    }
}

#[test]
fn demux_cursor_clock_context_preserves_unsigned_source_and_wire_run_distinctions() {
    for (bytes, shift, source_offset, version) in [
        (
            include_bytes!("fixtures/native-followup/follow-clock-uniform-one.mov").as_slice(),
            0i64,
            -300i128,
            1u8,
        ),
        (
            include_bytes!("fixtures/native-followup/follow-clock-uniform-three.mov").as_slice(),
            -300,
            -300,
            1,
        ),
        (
            include_bytes!("fixtures/native-followup/follow-clock-v0-high-uniform-three.mov")
                .as_slice(),
            -2147483616,
            2147483680,
            0,
        ),
    ] {
        let budget = Budget::new(2 * 1024 * 1024).unwrap();
        let (tables, media) = parse(&budget, bytes);
        let sources = tracks(&tables);
        let mut cursor = PacketCursor::with_source(
            &budget,
            &sources,
            &media,
            PacketLimits::default(),
            PacketSource::Partial,
        )
        .unwrap();
        let mut generated = 0;
        let mut ended = false;
        for _ in 0..100_000 {
            match cursor
                .poll(&mut WorkBudget::new(1), &AtomicBool::new(false))
                .unwrap()
            {
                CursorStatus::Yield => {}
                CursorStatus::End => {
                    ended = true;
                    break;
                }
                CursorStatus::Ready => {
                    let occurrence = cursor.take_occurrence().unwrap();
                    let source_dts = i128::from(generated) * 1000;
                    assert_eq!(occurrence.source.dts_ticks, Some(source_dts));
                    assert_eq!(
                        occurrence.source.cts_ticks,
                        Some(source_dts + source_offset)
                    );
                    let offset = occurrence.source.composition_offset.unwrap();
                    assert_eq!(offset.version(), version);
                    assert_eq!(offset.ticks(), source_offset);
                    assert_eq!(
                        occurrence.demux.dts,
                        Some(i64::try_from(source_dts).unwrap() + shift)
                    );
                    generated += 1;
                }
            }
        }
        assert!(ended);
        assert_eq!(generated, 6);
    }
}

#[test]
fn the_composition_shift_ignores_the_last_two_ctts_rows() {
    // The decode shift of each file's recorded reference packets (native-followup/clock.txt).
    for (bytes, shift) in [
        (
            include_bytes!("fixtures/native-followup/follow-clock-uniform-two.mov").as_slice(),
            0i128,
        ),
        (
            include_bytes!("fixtures/native-followup/follow-clock-tail-minimum-three.mov")
                .as_slice(),
            0,
        ),
        (
            include_bytes!("fixtures/native-followup/follow-clock-tail-minimum-four.mov")
                .as_slice(),
            -300,
        ),
        (
            include_bytes!("fixtures/native-followup/follow-clock-later-minimum-four.mov")
                .as_slice(),
            -100,
        ),
        (
            include_bytes!("fixtures/native-followup/follow-clock-later-minimum-five.mov")
                .as_slice(),
            -700,
        ),
    ] {
        let budget = Budget::new(2 * 1024 * 1024).unwrap();
        let (tables, media) = parse(&budget, bytes);
        let sources = tracks(&tables);
        let mut cursor = PacketCursor::with_source(
            &budget,
            &sources,
            &media,
            PacketLimits::default(),
            PacketSource::Partial,
        )
        .unwrap();
        let mut packets = 0;
        for _ in 0..100_000 {
            match cursor
                .poll(&mut WorkBudget::new(1 << 16), &AtomicBool::new(false))
                .unwrap()
            {
                CursorStatus::Yield => {}
                CursorStatus::End => break,
                CursorStatus::Ready => {
                    let occurrence = cursor.take_occurrence().unwrap();
                    let source = occurrence.source.dts_ticks.unwrap();
                    assert_eq!(i128::from(occurrence.demux.dts.unwrap()), source + shift);
                    packets += 1;
                }
            }
        }
        assert_eq!(packets, 6);
    }
}

#[test]
fn demux_cursor_cancellation_and_budget_failure_release_all_owned_storage() {
    let budget = Budget::new(2 * 1024 * 1024).unwrap();
    let (tables, media) = parse(&budget, include_bytes!("fixtures/r-front-stco.mov"));
    let sources = tracks(&tables);
    let baseline = budget.used();
    let held = budget.reserve(budget.available()).unwrap();
    assert!(matches!(
        PacketCursor::with_source(
            &budget,
            &sources,
            &media,
            PacketLimits::default(),
            PacketSource::Partial
        ),
        Err(Error::Backpressure { .. })
    ));
    drop(held);
    assert_eq!(budget.used(), baseline);
    let mut cursor = PacketCursor::with_source(
        &budget,
        &sources,
        &media,
        PacketLimits::default(),
        PacketSource::Partial,
    )
    .unwrap();
    let cancel = AtomicBool::new(true);
    assert_eq!(
        cursor.poll(&mut WorkBudget::new(1), &cancel),
        Err(Error::Cancelled)
    );
    cancel.store(false, Ordering::Relaxed);
    assert_eq!(
        cursor.poll(&mut WorkBudget::new(1), &cancel),
        Err(Error::Cancelled)
    );
    assert!(matches!(cursor.take_occurrence(), Err(Error::Cancelled)));
    drop(cursor);
    assert_eq!(budget.used(), baseline);
}

#[test]
fn demux_cursor_bounds_and_source_occurrence_limits_fail_before_any_packet() {
    let budget = Budget::new(2 * 1024 * 1024).unwrap();
    let (tables, media) = parse(
        &budget,
        include_bytes!("fixtures/bad-chunk-offset-outside-source.mov"),
    );
    let sources = tracks(&tables);
    assert!(matches!(
        PacketCursor::with_source(
            &budget,
            &sources,
            &media,
            PacketLimits {
                max_source_samples: 1,
                ..PacketLimits::default()
            },
            PacketSource::Partial
        ),
        Err(Error::Policy("packet source sample count"))
    ));
    let mut cursor = PacketCursor::with_source(
        &budget,
        &sources,
        &media,
        PacketLimits {
            max_occurrences: 0,
            ..PacketLimits::default()
        },
        PacketSource::Partial,
    )
    .unwrap();
    let mut failed = false;
    for _ in 0..100_000 {
        match cursor.poll(&mut WorkBudget::new(1), &AtomicBool::new(false)) {
            Ok(CursorStatus::Yield) => {}
            Err(error @ Error::Invalid(_)) => {
                assert_eq!(
                    cursor.poll(&mut WorkBudget::new(1), &AtomicBool::new(false)),
                    Err(error)
                );
                assert!(matches!(cursor.take_occurrence(), Err(Error::Invalid(_))));
                failed = true;
                break;
            }
            other => panic!("outside-MDAT must precede native policy/packet output: {other:?}"),
        }
    }
    assert!(failed);
    drop(cursor);
    let (valid_tables, valid_media) = parse(&budget, include_bytes!("fixtures/r-front-stco.mov"));
    let valid_sources = tracks(&valid_tables);
    let mut cursor = PacketCursor::with_source(
        &budget,
        &valid_sources,
        &valid_media,
        PacketLimits {
            max_occurrences: 1,
            ..PacketLimits::default()
        },
        PacketSource::Partial,
    )
    .unwrap();
    let mut emitted = 0;
    let mut limited = false;
    for _ in 0..100_000 {
        match cursor.poll(&mut WorkBudget::new(1), &AtomicBool::new(false)) {
            Ok(CursorStatus::Yield) => {}
            Ok(CursorStatus::Ready) => {
                cursor.take_occurrence().unwrap();
                emitted += 1;
            }
            Err(Error::Policy("packet occurrence count")) => {
                limited = true;
                break;
            }
            other => panic!("occurrence limit must be explicit: {other:?}"),
        }
    }
    assert!(limited);
    assert_eq!(emitted, 1);
}

#[test]
fn demux_cursor_keeps_sparse_co64_source_addresses_above_four_gibibytes() {
    let budget = Budget::new(2 * 1024 * 1024).unwrap();
    let mut bytes = include_bytes!("fixtures/r-end-co64.mov").to_vec();
    let roots = common::roots(&budget, &bytes).unwrap();
    let movie = roots
        .iter()
        .find(|root| root.header().kind == *b"moov")
        .unwrap();
    let table = child(
        &child(
            &child(&child(movie, b"trak").unwrap(), b"mdia").unwrap(),
            b"minf",
        )
        .unwrap(),
        b"stbl",
    )
    .unwrap();
    let offsets = child(&table, b"co64").unwrap();
    let count = u32::from_be_bytes(offsets.payload()[4..8].try_into().unwrap());
    let start = usize::try_from(offsets.header().start).unwrap()
        + usize::from(offsets.header().header_size)
        + 8;
    let shift = 1u64 << 34;
    for row in 0..usize::try_from(count).unwrap() {
        let at = start + row * 8;
        let value = u64::from_be_bytes(bytes[at..at + 8].try_into().unwrap());
        bytes[at..at + 8].copy_from_slice(&(value + shift).to_be_bytes());
    }
    // Metadata-only sparse source model; no huge file allocation or payload I/O.
    let (tables, media) = parse(&budget, &bytes);
    let media: Vec<_> = media
        .into_iter()
        .map(|range| range.start + shift..range.end + shift)
        .collect();
    let sources = tracks(&tables);
    let mut cursor = PacketCursor::with_source(
        &budget,
        &sources,
        &media,
        PacketLimits::default(),
        PacketSource::Partial,
    )
    .unwrap();
    let mut samples = 0;
    let mut ended = false;
    for _ in 0..100_000 {
        match cursor
            .poll(&mut WorkBudget::new(1), &AtomicBool::new(false))
            .unwrap()
        {
            CursorStatus::Yield => {}
            CursorStatus::End => {
                ended = true;
                break;
            }
            CursorStatus::Ready => {
                let occurrence = cursor.take_occurrence().unwrap();
                assert!(occurrence.source.range.start >= shift);
                assert_eq!(occurrence.demux.source_range, occurrence.source.range);
                samples += 1;
            }
        }
    }
    assert!(ended);
    assert_eq!(samples, 6);
}

#[test]
fn a_track_selection_yields_only_its_tracks_and_must_fit_them() {
    let budget = Budget::new(2 * 1024 * 1024).unwrap();
    let (tables, media) = parse(&budget, include_bytes!("fixtures/r-multitrack.mov"));
    let sources = tracks(&tables);
    let open = |tracks| {
        PacketCursor::with_source(
            &budget,
            &sources,
            &media,
            PacketLimits::default(),
            PacketSource::Complete(CompleteSource {
                edits: None,
                tracks,
            }),
        )
    };
    let second = TrackSelection::new(2, |index| index == 1).unwrap();
    let start = [ResumePoint {
        track_id: 2,
        occurrence: 4,
    }];
    let mut cursor = open(second).unwrap().resume_at(&start).unwrap();
    let mut seen = Vec::new();
    loop {
        match cursor
            .poll(&mut WorkBudget::new(64), &AtomicBool::new(false))
            .unwrap()
        {
            CursorStatus::Yield => {}
            CursorStatus::Ready => {
                let packet = cursor.take_occurrence().unwrap();
                seen.push((packet.track_id, packet.source.ordinal));
            }
            CursorStatus::End => break,
        }
    }
    assert_eq!(seen, [(2, 5), (2, 6)]);
    assert!(matches!(
        open(second).unwrap().resume_at(&[ResumePoint {
            track_id: 1,
            occurrence: 0,
        }]),
        Err(Error::Invalid("unknown resume track"))
    ));
    // A selection made for three tracks leaves out one that these sources lack.
    let wider = TrackSelection::new(3, |index| index != 2).unwrap();
    assert!(matches!(
        open(wider),
        Err(Error::Invalid("track selection coverage"))
    ));
}
