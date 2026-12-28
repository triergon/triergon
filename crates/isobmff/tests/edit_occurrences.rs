use crate::common;
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Error, TimeBase, WorkBudget};
use triergon_isobmff::{
    CursorStatus, Limits, Next, Sample,
    boxes::BoxView,
    compat::mov::{
        edits::{EditCursor, EditLimits},
        packets::{DemuxTrack, PacketCursor, PacketLimits, PacketSource},
    },
    movie::{EditList, MovieHeader, TrackHeader},
    table::SampleTable,
};

struct Wanted {
    input: &'static [u8],
    samples: &'static [u64],
    dts: &'static [i64],
    durations: &'static [i64],
    flags: &'static [u32],
}
const PROBES: &[Wanted] = &[
    Wanted {
        input: include_bytes!("fixtures/edit-single-one.mov"),
        samples: &[1],
        dts: &[0],
        durations: &[1000],
        flags: &[1],
    },
    Wanted {
        input: include_bytes!("fixtures/edit-single-two.mov"),
        samples: &[1, 2, 3, 4],
        dts: &[0, 1000, 2000, 3000],
        durations: &[1000; 4],
        flags: &[1, 0, 4, 5],
    },
    Wanted {
        input: include_bytes!("fixtures/edit-single-trim.mov"),
        samples: &[1, 2, 3, 4],
        dts: &[-1000, 0, 1000, 2000],
        durations: &[1000; 4],
        flags: &[5, 0, 4, 5],
    },
    Wanted {
        input: include_bytes!("fixtures/edit-single-late.mov"),
        samples: &[4],
        dts: &[0],
        durations: &[1000],
        flags: &[1],
    },
    Wanted {
        input: include_bytes!("fixtures/edit-two-repeat-one.mov"),
        samples: &[1, 2, 3, 4, 1],
        dts: &[0, 1000, 2000, 3000, 2000],
        durations: &[1000; 5],
        flags: &[1, 0, 4, 5, 1],
    },
    Wanted {
        input: include_bytes!("fixtures/edit-two-repeat-two.mov"),
        samples: &[1, 2, 3, 4, 1, 2, 3, 4],
        dts: &[0, 1000, 2000, 3000, 2000, 3000, 4000, 5000],
        durations: &[1000, 1000, 1000, 1000, 1000, 1000, 1000, 0],
        flags: &[1, 0, 4, 5, 1, 0, 4, 5],
    },
    Wanted {
        input: include_bytes!("fixtures/edit-three-repeat-one.mov"),
        samples: &[1, 2, 3, 4, 4, 5, 6, 1],
        dts: &[0, 1000, 2000, 3000, 2000, 3000, 4000, 4000],
        durations: &[1000, 1000, 1000, 1000, 1000, 1000, 0, 1000],
        flags: &[1, 0, 4, 5, 1, 0, 4, 1],
    },
    Wanted {
        input: include_bytes!("fixtures/edit-three-repeat-two.mov"),
        samples: &[1, 2, 3, 4, 4, 5, 6, 1, 2, 3, 4],
        dts: &[
            0, 1000, 2000, 3000, 2000, 3000, 4000, 4000, 5000, 6000, 7000,
        ],
        durations: &[1000, 1000, 1000, 1000, 1000, 1000, 0, 1000, 1000, 1000, 0],
        flags: &[1, 0, 4, 5, 1, 0, 4, 1, 0, 4, 5],
    },
    Wanted {
        input: include_bytes!("fixtures/edit-three-repeat-three.mov"),
        samples: &[1, 2, 3, 4, 4, 5, 6, 1, 2, 3, 4],
        dts: &[
            0, 1000, 2000, 3000, 2000, 3000, 4000, 4000, 5000, 6000, 7000,
        ],
        durations: &[1000, 1000, 1000, 1000, 1000, 1000, 0, 1000, 1000, 1000, 0],
        flags: &[1, 0, 4, 5, 1, 0, 4, 1, 0, 0, 5],
    },
    Wanted {
        input: include_bytes!("fixtures/edit-three-repeat-late.mov"),
        samples: &[1, 2, 3, 4, 4, 5, 6, 4],
        dts: &[0, 1000, 2000, 3000, 2000, 3000, 4000, 4000],
        durations: &[1000, 1000, 1000, 1000, 1000, 1000, 0, 1000],
        flags: &[1, 0, 4, 5, 1, 0, 4, 1],
    },
    Wanted {
        input: include_bytes!("fixtures/edit-four-repeat-one.mov"),
        samples: &[1, 1, 1, 1],
        dts: &[0, 1000, 2000, 3000],
        durations: &[1000; 4],
        flags: &[1; 4],
    },
    Wanted {
        input: include_bytes!("fixtures/edit-leading-empty-one.mov"),
        samples: &[1],
        dts: &[500],
        durations: &[1000],
        flags: &[1],
    },
];

fn source(input: &[u8]) -> (SampleTable, EditList, TimeBase, TimeBase) {
    let budget = Budget::new(1024 * 1024).unwrap();
    let roots = common::roots(&budget, input).unwrap();
    let movie = roots.iter().find(|r| r.header().kind == *b"moov").unwrap();
    let movie_header = MovieHeader::parse(&common::child(movie, b"mvhd").unwrap()).unwrap();
    let track = common::child(movie, b"trak").unwrap();
    let media = common::child(&track, b"mdia").unwrap();
    let header = TrackHeader::parse(
        &common::child(&track, b"tkhd").unwrap(),
        &common::child(&media, b"mdhd").unwrap(),
        &common::child(&media, b"hdlr").unwrap(),
    )
    .unwrap();
    let table = common::table(
        common::child(&common::child(&media, b"minf").unwrap(), b"stbl").unwrap(),
        &budget,
        1,
    )
    .unwrap();
    let edits = EditList::parse(
        common::child(&common::child(&track, b"edts").unwrap(), b"elst").unwrap(),
        Limits::default(),
    )
    .unwrap();
    (
        table,
        edits,
        header.time_base().unwrap(),
        movie_header.time_base().unwrap(),
    )
}
fn unique_samples(table: &SampleTable) -> Vec<Sample> {
    let mut cursor = table.cursor();
    let mut result = Vec::new();
    loop {
        match cursor.poll(&mut WorkBudget::new(1)).unwrap() {
            Next::Item(sample) => result.push(sample),
            Next::Yield => {}
            Next::End => return result,
        }
    }
}
fn check(wanted: &Wanted, quantum: u64) {
    let (table, edits, media, movie) = source(wanted.input);
    let originals = unique_samples(&table);
    let raw_edits = edits.raw().bytes().as_ref().to_vec();
    let mut cursor = EditCursor::new(&table, &edits, media, movie, EditLimits::default()).unwrap();
    let mut ordinal = 0usize;
    loop {
        match cursor.poll(&mut WorkBudget::new(quantum)).unwrap() {
            CursorStatus::Yield => {}
            CursorStatus::End => break,
            CursorStatus::Ready => {
                let occurrence = cursor.take_occurrence().unwrap();
                assert_eq!(occurrence.sequence, ordinal as u64 + 1);
                assert_eq!(occurrence.source.ordinal, wanted.samples[ordinal]);
                assert_eq!(occurrence.demux.dts, Some(wanted.dts[ordinal]));
                assert_eq!(occurrence.demux.pts, Some(wanted.dts[ordinal]));
                assert_eq!(occurrence.demux.duration, wanted.durations[ordinal]);
                assert_eq!(occurrence.demux.flags, wanted.flags[ordinal]);
                assert_eq!(
                    occurrence.source,
                    originals[wanted.samples[ordinal] as usize - 1]
                );
                assert_eq!(occurrence.demux.source_range, occurrence.source.range);
                ordinal += 1;
            }
        }
    }
    assert_eq!(ordinal, wanted.samples.len());
    assert_eq!(unique_samples(&table), originals);
    assert_eq!(edits.raw().bytes().as_ref(), raw_edits);
}

#[test]
fn all_twelve_demux_probe_occurrences_preserve_unique_source_samples_at_both_work_schedules() {
    for wanted in PROBES {
        for quantum in [1, 4096] {
            check(wanted, quantum);
        }
    }
}

#[test]
fn original_four_edit_cases_are_separate_holdouts_including_exact_prime_clocks() {
    let definitions: &[Wanted] = &[
        Wanted {
            input: include_bytes!("fixtures/r-edits-empty-trim.mov"),
            samples: &[1, 2, 3, 4, 5, 6],
            dts: &[22976, 24000, 25024, 26048, 27072, 28096],
            durations: &[1024; 6],
            flags: &[5, 0, 0, 1, 0, 4],
        },
        Wanted {
            input: include_bytes!("fixtures/r-edits-repeat.mov"),
            samples: &[1, 2, 3, 4, 4, 5, 6, 1],
            dts: &[0, 1000, 2000, 3000, 2000, 3000, 4000, 4000],
            durations: &[1000, 1000, 1000, 1000, 1000, 1000, 0, 1000],
            flags: &[1, 0, 4, 5, 1, 0, 4, 1],
        },
        Wanted {
            input: include_bytes!("fixtures/r-elst-v1.mov"),
            samples: &[1, 2, 3, 4],
            dts: &[-1000, 0, 1000, 2000],
            durations: &[1000; 4],
            flags: &[5, 0, 4, 5],
        },
        Wanted {
            input: include_bytes!("fixtures/r-prime-clock-edit.mov"),
            samples: &[1, 2, 3, 4],
            dts: &[-1, 0, 333667, 333669],
            durations: &[1, 333667, 2, 333668],
            flags: &[5, 0, 4, 5],
        },
    ];
    for wanted in definitions {
        for quantum in [1, 4096] {
            check(wanted, quantum);
        }
    }
}

#[test]
fn ready_occurrence_waits_for_the_caller_without_advancing_or_spending_work() {
    let (table, edits, media, movie) = source(PROBES[1].input);
    let mut cursor = EditCursor::new(&table, &edits, media, movie, EditLimits::default()).unwrap();
    while cursor.poll(&mut WorkBudget::new(1)).unwrap() != CursorStatus::Ready {}
    assert_eq!(
        cursor.poll(&mut WorkBudget::new(0)).unwrap(),
        CursorStatus::Ready
    );
    assert_eq!(cursor.take_occurrence().unwrap().sequence, 1);
    assert!(cursor.take_occurrence().is_err());
}

#[test]
fn a_plain_edited_seek_advances_with_one_unit_grants() {
    use triergon_isobmff::{
        BuildStatus,
        compat::mov::seek::{SeekJob, SeekLimits},
    };

    let file = PROBES[1].input;
    let (table, edits, media_base, movie_base) = source(file);
    let pool = Budget::new(65536).unwrap();
    let extent = common::roots(&pool, file)
        .unwrap()
        .iter()
        .find(|root| root.header().kind == *b"mdat")
        .unwrap()
        .header()
        .payload_range()
        .unwrap();
    let track = DemuxTrack {
        track_id: 1,
        table: &table,
        fragments: &[],
        media_base,
        edits: Some((&edits, movie_base)),
    };
    let mut seek = SeekJob::new_complete_source(
        &pool,
        track,
        std::slice::from_ref(&extent),
        3000,
        SeekLimits::default(),
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    assert!(
        (0..512).any(|_| {
            seek.poll(&mut WorkBudget::new(1), &cancel).unwrap() == BuildStatus::Ready
        }),
        "one-unit edited seek did not finish"
    );
    let plan = seek.finish().unwrap();
    let selected = &plan.landing().selected;
    assert_eq!((selected.ordinal, selected.timestamp), (3, 3000));
    assert_eq!(selected.occurrence.source.ordinal, 4);
}

#[test]
fn rewinding_checked_edits_reuses_the_reserved_cursor() {
    let probe = &PROBES[1];
    let (table, edits, media_base, movie_base) = source(probe.input);
    let pool = Budget::new(65536).unwrap();
    let media: Vec<_> = common::roots(&pool, probe.input)
        .unwrap()
        .iter()
        .filter(|root| root.header().kind == *b"mdat")
        .map(|root| root.header().payload_range().unwrap())
        .collect();
    let tracks = [DemuxTrack {
        track_id: 1,
        table: &table,
        fragments: &[],
        media_base,
        edits: Some((&edits, movie_base)),
    }];
    for only_required_storage in [false, true] {
        let mut cursor = PacketCursor::with_source(
            &pool,
            &tracks,
            &media,
            PacketLimits::default(),
            PacketSource::COMPLETE,
        )
        .unwrap();
        let cancel = AtomicBool::new(false);
        let _reserve_for_open = only_required_storage.then(|| {
            pool.reserve(pool.available() - size_of::<EditCursor<'_>>())
                .unwrap()
        });
        cursor.enable_range_seek_checkpoints();
        cursor.check_projections_before_replay().unwrap();
        let mut work = WorkBudget::new(4096);
        assert_eq!(cursor.poll(&mut work, &cancel), Ok(CursorStatus::End));

        let _reservation = pool.reserve(pool.available()).unwrap();
        cursor.rewind_at_end().unwrap();
        for (&ordinal, &dts) in probe.samples.iter().zip(probe.dts) {
            assert_eq!(cursor.poll(&mut work, &cancel), Ok(CursorStatus::Ready));
            let packet = cursor.take_occurrence().unwrap();
            assert_eq!(
                (packet.source.ordinal, packet.demux.dts),
                (ordinal, Some(dts))
            );
        }
        assert_eq!(cursor.poll(&mut work, &cancel), Ok(CursorStatus::End));
        assert_eq!(pool.available(), 0);
    }
}

#[test]
fn occurrence_and_cumulative_source_scan_limits_are_explicit() {
    for limits in [
        EditLimits {
            max_occurrences: 1,
            max_scanned_samples: 1000,
        },
        EditLimits {
            max_occurrences: 1000,
            max_scanned_samples: 1,
        },
    ] {
        let (table, edits, media, movie) = source(PROBES[5].input);
        let mut cursor = EditCursor::new(&table, &edits, media, movie, limits).unwrap();
        loop {
            match cursor.poll(&mut WorkBudget::new(1)) {
                Ok(CursorStatus::Yield) => {}
                Ok(CursorStatus::Ready) => {
                    cursor.take_occurrence().unwrap();
                }
                Err(Error::Policy("edit occurrence count" | "edit source sample count")) => break,
                value => panic!("unexpected limit result: {value:?}"),
            }
        }
    }
}

fn authored_edits(count: u32, duration: u32, rate: i16) -> EditList {
    let budget = Budget::new(4096).unwrap();
    let mut raw = (16 + count * 12).to_be_bytes().to_vec();
    raw.extend_from_slice(b"elst");
    raw.extend_from_slice(&0u32.to_be_bytes());
    raw.extend_from_slice(&count.to_be_bytes());
    for _ in 0..count {
        raw.extend_from_slice(&duration.to_be_bytes());
        raw.extend_from_slice(&0i32.to_be_bytes());
        raw.extend_from_slice(&rate.to_be_bytes());
        raw.extend_from_slice(&0i16.to_be_bytes());
    }
    EditList::parse(
        BoxView::new(common::bytes(&budget, &raw), 0).unwrap(),
        Limits::default(),
    )
    .unwrap()
}

#[test]
fn non_unit_rates_stay_unsupported_and_required_fractional_demux_edits_preserve_source() {
    let (table, _, media, movie) = source(PROBES[0].input);
    let rate = authored_edits(1, 1000, 2);
    let mut cursor = EditCursor::new(&table, &rate, media, movie, EditLimits::default()).unwrap();
    assert!(matches!(
        cursor.poll(&mut WorkBudget::new(4096)),
        Err(Error::Unsupported(_))
    ));
    assert_eq!(rate.entry(0).unwrap().rate_integer, 2);
    let fractional = authored_edits(7, 1, 1);
    let original = unique_samples(&table);
    let mut cursor = EditCursor::new(
        &table,
        &fractional,
        media,
        TimeBase::new(1, 3).unwrap(),
        EditLimits::default(),
    )
    .unwrap();
    let mut count = 0usize;
    let expected = [0, 333, 666, 999, 1332, 1665, 1998];
    loop {
        match cursor.poll(&mut WorkBudget::new(1)) {
            Ok(CursorStatus::Ready) => {
                let occurrence = cursor.take_occurrence().unwrap();
                assert_eq!(occurrence.source, original[0]);
                assert_eq!(occurrence.demux.dts, Some(expected[count]));
                assert_eq!(occurrence.demux.pts, Some(expected[count]));
                assert_eq!(
                    occurrence.demux.duration,
                    if count < 6 { 1000 } else { 333 }
                );
                count += 1;
            }
            Ok(CursorStatus::Yield) => {}
            Ok(CursorStatus::End) => break,
            result => panic!("unreviewed terminal result: {result:?}"),
        }
    }
    assert_eq!(count, 7);
    assert_eq!(unique_samples(&table), original);
}
