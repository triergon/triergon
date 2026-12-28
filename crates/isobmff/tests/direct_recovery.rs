use crate::common;
use common::{child, roots};
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
use triergon_core::{Budget, Error, WorkBudget};
use triergon_isobmff::{
    BuildStatus, CursorStatus, Limits, Next,
    boxes::BoxView,
    compat::mov::{
        packets::PacketLimits,
        recovery::{
            DescriptionContext, DescriptionRecoveryBuilder, DescriptionRecoveryTable,
            DirectAssociation, DirectContext, DirectRead, RecoveryTrackHeader, RunRecoveryBuilder,
            RunRecoveryTable,
        },
        seek::IndexLimits,
    },
};
const BAD_DESC: &[u8] = include_bytes!("fixtures/bad-stsc-description-zero.mov");
const BAD_OFFSET: &[u8] = include_bytes!("fixtures/bad-chunk-offset-outside-source.mov");
fn parts(bytes: &[u8], pool: &Budget) -> (BoxView, RecoveryTrackHeader, Vec<Range<u64>>) {
    let top = roots(pool, bytes).unwrap();
    let moov = top.iter().find(|v| v.header().kind == *b"moov").unwrap();
    let track = child(moov, b"trak").unwrap();
    let mdia = child(&track, b"mdia").unwrap();
    let header = RecoveryTrackHeader::parse(
        &child(&track, b"tkhd").unwrap(),
        &child(&mdia, b"mdhd").unwrap(),
        &child(&mdia, b"hdlr").unwrap(),
    )
    .unwrap();
    (
        child(&child(&mdia, b"minf").unwrap(), b"stbl").unwrap(),
        header,
        top.iter()
            .filter(|v| v.header().kind == *b"mdat")
            .map(|v| v.header().payload_range().unwrap())
            .collect(),
    )
}
fn build(raw: BoxView, p: &Budget) -> Result<RunRecoveryTable, Error> {
    let mut b = RunRecoveryBuilder::new_direct(raw, p.clone(), Limits::default())?;
    for _ in 0..100_000 {
        if b.poll(&mut WorkBudget::new(1), &AtomicBool::new(false))? == BuildStatus::Ready {
            return b.finish();
        }
    }
    panic!("bounded table builder did not progress");
}
/// The table that carries FFmpeg's index of a file direct recovery reads packets from.
fn indexed(raw: BoxView, p: &Budget) -> DescriptionRecoveryTable {
    let mut b = DescriptionRecoveryBuilder::new(raw, p.clone(), Limits::default()).unwrap();
    for _ in 0..100_000 {
        if b.poll(&mut WorkBudget::new(1), &AtomicBool::new(false))
            .unwrap()
            == BuildStatus::Ready
        {
            return b.finish().unwrap();
        }
    }
    panic!("bounded table builder did not progress");
}
fn index_context(physical_length: u64) -> DescriptionContext {
    DescriptionContext {
        physical_length,
        #[cfg(feature = "reference-trace")]
        custom_read_maximum: 65536,
    }
}
fn positions(bytes: &[u8]) -> Vec<(u64, u64, i64)> {
    let p = Budget::new(1 << 20).unwrap();
    let (raw, h, m) = parts(bytes, &p);
    let t = build(raw, &p).unwrap();
    let mut c = t
        .direct_packet_cursor(
            &p,
            &h,
            &m,
            PacketLimits::default(),
            DirectContext {
                physical_length: bytes.len() as u64,
                read_position: m[0].start,
            },
        )
        .unwrap();
    let mut rows = Vec::new();
    loop {
        match c
            .poll(&mut WorkBudget::new(1), &AtomicBool::new(false))
            .unwrap()
        {
            CursorStatus::Yield => {}
            CursorStatus::End => break,
            CursorStatus::Ready => {
                let r = c.take_occurrence().unwrap();
                rows.push((
                    r.demux.source_range.start,
                    r.demux.source_range.end - r.demux.source_range.start,
                    r.demux.dts.unwrap(),
                ));
            }
        }
    }
    rows
}
#[test]
fn strict_and_run_description_zero_rejections_are_unchanged() {
    let p = Budget::new(1 << 20).unwrap();
    let (raw, _, _) = parts(BAD_DESC, &p);
    assert_eq!(
        common::table(raw.clone(), &p, 1).unwrap_err(),
        Error::Invalid("stsc order/count/description")
    );
    let mut b = RunRecoveryBuilder::new(raw, p, Limits::default()).unwrap();
    assert_eq!(
        b.poll(&mut WorkBudget::new(4096), &AtomicBool::new(false)),
        Err(Error::Invalid("stsc order/count/description"))
    );
}
#[test]
fn raw_description_counts_ranges_and_configuration_are_not_repaired() {
    let p = Budget::new(1 << 20).unwrap();
    let (raw, h, m) = parts(BAD_DESC, &p);
    let original = raw.bytes().clone();
    let t = build(raw, &p).unwrap();
    let d = t.initial_description_diagnostic().unwrap();
    assert_eq!(
        (
            d.raw_description,
            d.declared_first_chunk_samples,
            d.observed_first_chunk_samples
        ),
        (0, 2, 1)
    );
    assert_eq!(
        &BAD_DESC[d.field_start as usize..d.field_end as usize],
        &[0; 4]
    );
    assert_eq!(t.raw().bytes().as_ref(), original.as_ref());
    let mut source = t.source_prefix_cursor();
    let mut raw_rows = Vec::new();
    loop {
        match source.poll(&mut WorkBudget::new(1)).unwrap() {
            Next::Yield => {}
            Next::End => break,
            Next::Item(s) => raw_rows.push(s),
        }
    }
    assert_eq!(raw_rows.len(), 6);
    assert_eq!(raw_rows[1].description_index, 0);
    assert_eq!(raw_rows[1].range, 687..699);
    assert_eq!(raw_rows[1].dts_ticks, Some(1000));
    let mut c = t
        .direct_packet_cursor(
            &p,
            &h,
            &m,
            PacketLimits::default(),
            DirectContext {
                physical_length: 747,
                read_position: 675,
            },
        )
        .unwrap();
    let mut n = 0;
    loop {
        match c
            .poll(&mut WorkBudget::new(1), &AtomicBool::new(false))
            .unwrap()
        {
            CursorStatus::Yield => {}
            CursorStatus::End => break,
            CursorStatus::Ready => {
                let r = c.take_occurrence().unwrap();
                assert_eq!(r.association, DirectAssociation::RawSizeAndClockOrdinalOnly);
                assert_eq!(r.declaration, raw_rows[n]);
                if n == 1 {
                    assert_eq!(r.demux.source_range, 699..711);
                    assert_eq!(r.declaration.range, 687..699);
                }
                n += 1;
            }
        }
    }
    assert_eq!(n, 5);
}
#[test]
fn source_declared_six_demux_observed_five_whole_positions() {
    assert_eq!(
        positions(BAD_DESC),
        vec![
            (675, 12, 0),
            (699, 12, 1000),
            (711, 12, 2000),
            (723, 12, 3000),
            (735, 12, 4000)
        ]
    );
}
#[test]
fn following_row_count_controls_not_singleton_or_whole_chunk_drop() {
    for (b, want) in [
        (
            include_bytes!("fixtures/direct-recovery/counts-2,2,2.mov").as_slice(),
            vec![675, 687, 699, 711, 723, 735],
        ),
        (
            include_bytes!("fixtures/direct-recovery/counts-3,1,2.mov"),
            vec![675, 711, 723, 735],
        ),
        (
            include_bytes!("fixtures/direct-recovery/counts-1,3,2.mov"),
            vec![675, 687, 699, 687, 699, 711],
        ),
        (
            include_bytes!("fixtures/direct-recovery/counts-3,2,1.mov"),
            vec![675, 687, 711, 723, 735],
        ),
        (
            include_bytes!("fixtures/direct-recovery/counts-2,3,1.mov"),
            vec![675, 687, 699, 699, 711, 723],
        ),
        (
            include_bytes!("fixtures/direct-recovery/counts-4,1,1.mov"),
            vec![675, 723, 735],
        ),
    ] {
        assert_eq!(positions(b).iter().map(|r| r.0).collect::<Vec<_>>(), want);
    }
}
#[test]
fn variable_size_prefix_is_demux_ordinal_not_source_payload_association() {
    assert_eq!(
        positions(include_bytes!(
            "fixtures/direct-recovery/desc-zero-variable-sizes.mov"
        )),
        vec![
            (675, 5, 0),
            (699, 19, 1000),
            (706, 7, 2000),
            (713, 11, 3000),
            (724, 13, 4000)
        ]
    );
}
#[test]
fn vfr_clock_prefix_is_read_from_raw_runs() {
    assert_eq!(
        positions(include_bytes!("fixtures/direct-recovery/desc-zero-vfr.mov")),
        vec![
            (715, 12, 0),
            (739, 12, 333),
            (751, 12, 1000),
            (763, 12, 2001),
            (775, 12, 2002)
        ]
    );
}
#[test]
fn noninitial_multiple_or_other_invalid_descriptions_remain_errors() {
    let p = Budget::new(1 << 20).unwrap();
    for b in [
        include_bytes!("fixtures/direct-recovery/desc-1,0,1.mov").as_slice(),
        include_bytes!("fixtures/direct-recovery/desc-0,0,0.mov"),
        include_bytes!("fixtures/direct-recovery/desc-0,1,0.mov"),
        include_bytes!("fixtures/direct-recovery/desc-2,1,1.mov"),
        include_bytes!("fixtures/direct-recovery/desc-4294967295,1,1.mov"),
    ] {
        let (r, _, _) = parts(b, &p);
        assert!(build(r, &p).is_err());
    }
}
#[test]
fn second_fault_zero_next_count_and_source_coverage_not_recovered() {
    let p = Budget::new(1 << 20).unwrap();
    for offset in [12usize, 24] {
        let mut b = BAD_DESC.to_vec();
        let at = b.windows(4).position(|v| v == b"stsc").unwrap() + 4 + offset;
        b[at..at + 4].copy_from_slice(&0u32.to_be_bytes());
        let (r, _, _) = parts(&b, &p);
        assert!(build(r, &p).is_err());
    }
}
#[test]
fn outside_source_is_invalid_source_but_observed_forward_eof() {
    let p = Budget::new(1 << 20).unwrap();
    let (r, h, m) = parts(BAD_OFFSET, &p);
    let t = build(r, &p).unwrap();
    let mut c = t
        .direct_packet_cursor(
            &p,
            &h,
            &m,
            PacketLimits::default(),
            DirectContext {
                physical_length: 747,
                read_position: 675,
            },
        )
        .unwrap();
    loop {
        if c.poll(&mut WorkBudget::new(1), &AtomicBool::new(false))
            .unwrap()
            == CursorStatus::Ready
        {
            break;
        }
    }
    let r = c.take_occurrence().unwrap();
    assert_eq!(r.declaration.range, 4843..4855);
    assert_eq!(r.demux.source_range, r.declaration.range);
    assert_eq!(r.read, DirectRead::ObservedForwardEof);
    assert!(r.range_error.is_some());
    assert!(r.declaration.require_within(m[0].clone()).is_err());
}
#[test]
fn invalid_index_positions_are_not_clipped_sorted_or_removed() {
    let p = Budget::new(1 << 20).unwrap();
    let (r, h, m) = parts(BAD_OFFSET, &p);
    let t = indexed(r, &p);
    let mut c = t
        .description_index_cursor(&p, &h, &m, IndexLimits::default(), index_context(747))
        .unwrap();
    let mut out = Vec::new();
    loop {
        match c
            .poll(&mut WorkBudget::new(1), &AtomicBool::new(false))
            .unwrap()
        {
            CursorStatus::Yield => {}
            CursorStatus::End => break,
            CursorStatus::Ready => {
                let e = c.take_event().unwrap();
                let entry = e.demux_entry.unwrap();
                out.push((
                    entry.position,
                    entry.size,
                    entry.timestamp,
                    e.source_event.range_error.is_some(),
                ));
            }
        }
    }
    assert_eq!(
        out,
        vec![
            (4843, 12, 0, true),
            (4855, 12, 1000, true),
            (699, 12, 2000, false),
            (711, 12, 3000, false),
            (723, 12, 4000, false),
            (735, 12, 5000, false)
        ]
    );
}
#[test]
fn far_seek_never_invents_clean_eof() {
    let b = include_bytes!("fixtures/direct-recovery/offset-4294967295.mov");
    let p = Budget::new(1 << 20).unwrap();
    let (r, h, m) = parts(b, &p);
    let t = build(r, &p).unwrap();
    let mut c = t
        .direct_packet_cursor(
            &p,
            &h,
            &m,
            PacketLimits::default(),
            DirectContext {
                physical_length: 747,
                read_position: 675,
            },
        )
        .unwrap();
    loop {
        if c.poll(&mut WorkBudget::new(1), &AtomicBool::new(false))
            .unwrap()
            == CursorStatus::Ready
        {
            break;
        }
    }
    assert_eq!(
        c.take_occurrence().unwrap().read,
        DirectRead::ObservedSeekFailure
    );
}
/// The read of the first packet of `bytes`, whose first chunk starts past the end of the
/// file, when the demuxer's input stands at `read_position`.
fn first_read(bytes: &[u8], read_position: u64) -> DirectRead {
    let p = Budget::new(1 << 20).unwrap();
    let (r, h, m) = parts(bytes, &p);
    let t = build(r, &p).unwrap();
    let mut c = t
        .direct_packet_cursor(
            &p,
            &h,
            &m,
            PacketLimits::default(),
            DirectContext {
                physical_length: bytes.len() as u64,
                read_position,
            },
        )
        .unwrap();
    while c
        .poll(&mut WorkBudget::new(1), &AtomicBool::new(false))
        .unwrap()
        != CursorStatus::Ready
    {}
    c.take_occurrence().unwrap().read
}
#[test]
fn a_packet_past_the_end_is_read_forward_within_the_buffer_of_the_read_position() {
    // The fixtures are 747 bytes long and their media data starts at 675; the name gives
    // the first chunk's offset. From the media start the forward read reaches 675 + 32768.
    let at = |name: &str| {
        std::fs::read(format!(
            "{}/tests/fixtures/direct-recovery/edge-{name}.mov",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    };
    for (name, from_media_start, from_file_end) in [
        (
            "33443",
            DirectRead::ObservedForwardEof,
            DirectRead::ObservedForwardEof,
        ),
        (
            "33444",
            DirectRead::ObservedSeekFailure,
            DirectRead::ObservedForwardEof,
        ),
        (
            "33515",
            DirectRead::ObservedSeekFailure,
            DirectRead::ObservedForwardEof,
        ),
        (
            "33516",
            DirectRead::ObservedSeekFailure,
            DirectRead::ObservedSeekFailure,
        ),
    ] {
        let bytes = at(name);
        assert_eq!(bytes.len(), 747);
        assert_eq!(first_read(&bytes, 675), from_media_start, "{name}");
        assert_eq!(first_read(&bytes, 747), from_file_end, "{name}");
    }
}
#[test]
fn zero_work_yields_cancel_is_sticky_even_ready() {
    let p = Budget::new(1 << 20).unwrap();
    let (r, h, m) = parts(BAD_DESC, &p);
    let t = build(r, &p).unwrap();
    let mut c = t
        .direct_packet_cursor(
            &p,
            &h,
            &m,
            PacketLimits::default(),
            DirectContext {
                physical_length: 747,
                read_position: 675,
            },
        )
        .unwrap();
    let cancel = AtomicBool::new(false);
    assert_eq!(
        c.poll(&mut WorkBudget::new(0), &cancel).unwrap(),
        CursorStatus::Yield
    );
    assert_eq!(
        c.poll(&mut WorkBudget::new(1), &cancel).unwrap(),
        CursorStatus::Ready
    );
    cancel.store(true, Ordering::Relaxed);
    assert_eq!(
        c.poll(&mut WorkBudget::new(0), &cancel),
        Err(Error::Cancelled)
    );
    cancel.store(false, Ordering::Relaxed);
    assert_eq!(
        c.poll(&mut WorkBudget::new(1), &cancel),
        Err(Error::Cancelled)
    );
}
#[test]
fn source_limits_and_index_limits_are_not_waived() {
    let p = Budget::new(1 << 20).unwrap();
    let (r, h, m) = parts(BAD_DESC, &p);
    let t = build(r.clone(), &p).unwrap();
    let ctx = DirectContext {
        physical_length: 747,
        read_position: 675,
    };
    assert!(matches!(
        t.direct_packet_cursor(
            &p,
            &h,
            &m,
            PacketLimits {
                max_source_samples: 5,
                ..PacketLimits::default()
            },
            ctx
        ),
        Err(Error::Policy("packet source sample count"))
    ));
    let indexed = indexed(r, &p);
    let mut c = indexed
        .description_index_cursor(
            &p,
            &h,
            &m,
            IndexLimits {
                max_entries: 1,
                ..IndexLimits::default()
            },
            index_context(747),
        )
        .unwrap();
    loop {
        if c.poll(&mut WorkBudget::new(1), &AtomicBool::new(false))
            .unwrap()
            == CursorStatus::Ready
        {
            c.take_event().unwrap();
            break;
        }
    }
    let e = loop {
        match c.poll(&mut WorkBudget::new(1), &AtomicBool::new(false)) {
            Ok(CursorStatus::Yield) => {}
            Err(e) => break e,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(e, Error::Policy("MOV index entry count"));
    assert_eq!(
        c.poll(&mut WorkBudget::new(1), &AtomicBool::new(false)),
        Err(e)
    );
}
#[test]
fn direct_iteration_does_not_allocate_and_raw_backing_survives_close() {
    let p = Budget::new(1 << 20).unwrap();
    let initial = p.used();
    {
        let (r, h, m) = parts(BAD_DESC, &p);
        let t = build(r, &p).unwrap();
        let raw = t.raw().clone();
        let before = p.used();
        let mut c = t
            .direct_packet_cursor(
                &p,
                &h,
                &m,
                PacketLimits::default(),
                DirectContext {
                    physical_length: 747,
                    read_position: 675,
                },
            )
            .unwrap();
        loop {
            match c
                .poll(&mut WorkBudget::new(1), &AtomicBool::new(false))
                .unwrap()
            {
                CursorStatus::Yield => {}
                CursorStatus::End => break,
                CursorStatus::Ready => {
                    c.take_occurrence().unwrap();
                }
            }
        }
        assert_eq!(p.used(), before);
        drop(c);
        drop(t);
        assert!(raw.bytes().belongs_to(&p));
    }
    assert_eq!(p.used(), initial);
}

#[test]
fn direct_description_cannot_enter_the_run_cursor_surface() {
    let p = Budget::new(1 << 20).unwrap();
    let (raw, h, m) = parts(BAD_DESC, &p);
    let t = build(raw, &p).unwrap();
    let before = p.used();
    assert!(matches!(
        t.packet_cursor(&p, &h, &m, PacketLimits::default()),
        Err(Error::Unsupported(
            "initial-description recovery requires the direct packet cursor"
        ))
    ));
    assert_eq!(p.used(), before);
}
