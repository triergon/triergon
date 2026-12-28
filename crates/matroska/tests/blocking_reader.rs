//! The blocking reader over `Read` and `Read + Seek` sources: packets and their
//! clocks, header removal and compression, seeks and Cues, limits, truncation and
//! transport failures, short reads against whole-buffer reads, and the canonical
//! header refill reads.
#[path = "support/ebml.rs"]
mod ebml_kit;
use ebml_kit::{
    ABC, abc_laces, catalogue_file, cluster, content_encoding, element, mkv, protected_metadata,
    simple, track, uint,
};
use std::{
    cell::RefCell,
    io::{self, Cursor, Read},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use triergon_core::{Budget, Bytes, InputWindow, SourceCapabilities, SourceId, Step, WorkBudget};
use triergon_matroska::{
    BlockingReader, BlockingSource, DocType, Error, Event, Limits, Packet, Reader,
};

fn block(relative: i16, key: bool) -> Vec<u8> {
    simple(1, relative, if key { 0x80 } else { 0 }, &[1, 2, 3])
}
fn fixture(clusters: Vec<u8>, unknown_segment: bool) -> Vec<u8> {
    fixture_with_duration(clusters, unknown_segment, true)
}
fn fixture_with_duration(clusters: Vec<u8>, unknown_segment: bool, with_duration: bool) -> Vec<u8> {
    let header = element(0x1a45dfa3, &element(0x4282, b"matroska"));
    let mut track = [
        uint(0xd7, 1),
        uint(0x73c5, 1),
        uint(0x83, 1),
        element(0x86, b"V_MPEG4/ISO/AVC"),
    ]
    .concat();
    if with_duration {
        track.extend(uint(0x23e383, 1_000_000));
    }
    let body = [element(0x1654ae6b, &element(0xae, &track)), clusters].concat();
    if unknown_segment {
        [header, vec![0x18, 0x53, 0x80, 0x67, 0xff], body].concat()
    } else {
        [header, element(0x18538067, &body)].concat()
    }
}
fn collect(bytes: &[u8], limits: Limits) -> triergon_matroska::Result<Vec<Packet>> {
    let mut d = BlockingReader::open(BlockingSource::stream(Cursor::new(bytes)), limits)?;
    let mut out = Vec::new();
    while let Some(p) = d.next_packet(&AtomicBool::new(false))? {
        out.push(p);
    }
    Ok(out)
}

#[test]
fn negative_relative_time_and_unknown_decode_time_are_preserved() {
    let bytes = fixture(cluster(10, block(-14, true)), false);
    let packets = collect(&bytes, Limits::default()).unwrap();
    assert_eq!(packets[0].pts_ns, Some(-4_000_000));
    assert_eq!(packets[0].data.as_ref(), [1, 2, 3]);
}

#[test]
fn metadata_only_segment_opens_and_yields_no_packets() {
    let source = fixture(Vec::new(), false);
    let cancel = AtomicBool::new(false);
    let mut sequential = BlockingReader::open(
        BlockingSource::stream(Cursor::new(&source)),
        Limits::default(),
    )
    .unwrap();
    let mut seekable =
        BlockingReader::open(Cursor::new(&source).into(), Limits::default()).unwrap();
    assert_eq!(sequential.tracks().len(), 1);
    assert_eq!(seekable.tracks().len(), 1);
    assert!(sequential.next_packet(&cancel).unwrap().is_none());
    assert!(seekable.next_packet(&cancel).unwrap().is_none());
}

#[test]
fn empty_cues_still_count_toward_the_segment_limit() {
    let empty_cues = element(0x1c53bb6b, &[]);
    let media = cluster(0, block(0, true));
    let one_cues = fixture([empty_cues.clone(), media.clone()].concat(), false);
    assert_eq!(collect(&one_cues, Limits::default()).unwrap().len(), 1);

    let two_cues = fixture([empty_cues.clone(), empty_cues, media].concat(), false);
    assert!(matches!(
        collect(&two_cues, Limits::default()),
        Err(Error::Invalid("duplicate Cues"))
    ));
}

#[test]
fn repeated_tracks_use_the_copy_with_a_valid_crc() {
    let valid = protected_metadata(0x1654_ae6b, &track(1, 1, &[]), true);
    let invalid = protected_metadata(0x1654_ae6b, &track(2, 1, &[]), false);
    for pair in [
        [&invalid[..], &valid[..]],
        [&valid[..], &invalid[..]],
        [&valid[..], &valid[..]],
    ] {
        let source = mkv(&[pair[0], pair[1], &cluster(0, block(0, true))].concat());
        let reader = BlockingReader::open(
            BlockingSource::stream(Cursor::new(source)),
            Limits::default(),
        )
        .unwrap();
        assert_eq!(reader.tracks().len(), 1);
        assert_eq!(reader.tracks()[0].number, 1);
    }
}

#[test]
fn a_repeated_tracks_element_is_passed_over() {
    let entries = [track(1, 1, &[]), track(2, 2, &[])].concat();
    let plain = element(0x1654_ae6b, &entries);
    let verified = protected_metadata(0x1654_ae6b, &entries, true);
    let late = element(0x1654_ae6b, &[entries, track(3, 2, &[])].concat());
    for (first, second, tracks) in [
        (&plain, &plain, 2),
        (&plain, &verified, 2),
        (&verified, &plain, 2),
        (&plain, &late, 3),
    ] {
        let source = mkv(&[
            &first[..],
            second,
            &cluster(0, block(0, true)),
            second,
            &cluster(1, block(0, true)),
        ]
        .concat());
        let mut reader = BlockingReader::open(
            BlockingSource::stream(Cursor::new(source)),
            Limits::default(),
        )
        .unwrap();
        let cancel = AtomicBool::new(false);
        let first = reader.next_typed_packet(&cancel).unwrap().unwrap();
        let second = reader.next_typed_packet(&cancel).unwrap().unwrap();
        assert!(reader.next_typed_packet(&cancel).unwrap().is_none());
        assert_eq!(first.configuration.tracks().len(), tracks);
        assert_eq!(
            first.configuration.revision(),
            second.configuration.revision(),
            "a copy changes no configuration"
        );
    }
    // Another track under a known number is a conflict, whatever its size.
    for other in [track(1, 2, &[]), track(1, 1, &element(0x536e, b"name"))] {
        let source = mkv(&[
            plain.clone(),
            element(0x1654_ae6b, &other),
            cluster(0, block(0, true)),
        ]
        .concat());
        assert_eq!(
            collect(&source, Limits::default()).unwrap_err(),
            Error::Invalid("duplicate track number")
        );
    }
}

#[test]
fn a_block_of_four_gib_exceeds_the_block_limit_at_any_pointer_width() {
    // The Segment and the Cluster are of unknown size, so no parent refuses the Block.
    let source = [
        element(0x1a45_dfa3, &element(0x4282, b"matroska")),
        vec![0x18, 0x53, 0x80, 0x67, 0xff],
        element(0x1654_ae6b, &track(1, 1, &[])),
        vec![0x1f, 0x43, 0xb6, 0x75, 0xff],
        uint(0xe7, 0),
        vec![0xa3, 0x01, 0, 0, 1, 0, 0, 0, 0],
    ]
    .concat();
    let limits = Limits::default();
    let maximum = limits.block_bytes;
    let requested = usize::try_from(1_u64 << 32).unwrap_or(usize::MAX);
    assert_eq!(
        collect(&source, limits).unwrap_err(),
        Error::Limit { requested, maximum }
    );
}

#[test]
fn the_reader_names_the_document_type_of_its_source() {
    for (name, doc_type) in [
        (&b"matroska"[..], DocType::Matroska),
        (b"webm\0", DocType::WebM),
    ] {
        let source = [
            element(0x1a45_dfa3, &element(0x4282, name)),
            element(
                0x1853_8067,
                &[
                    element(0x1654_ae6b, &track(1, 1, &[])),
                    cluster(0, block(0, true)),
                ]
                .concat(),
            ),
        ]
        .concat();
        let reader = BlockingReader::open(
            BlockingSource::stream(Cursor::new(source)),
            Limits::default(),
        )
        .unwrap();
        assert_eq!(reader.doc_type(), Some(doc_type));
    }
}

#[test]
fn a_repeated_cluster_timestamp_keeps_the_first() {
    let tracks = element(0x1654_ae6b, &track(1, 1, &[]));
    let media = cluster(
        5,
        [block(0, true), uint(0xe7, 900), block(1, true)].concat(),
    );
    let position = |cues: usize| {
        let at = [
            uint(0xf7, 1),
            uint(0xf1, (tracks.len() + cues) as u64),
            uint(0x5378, 2),
        ];
        let point = [uint(0xb3, 6), element(0xb7, &at.concat())];
        element(0x1c53_bb6b, &element(0xbb, &point.concat()))
    };
    let cues = position(position(0).len());
    let source = mkv(&[tracks, cues, media].concat());
    let times: Vec<_> = collect(&source, Limits::default())
        .unwrap()
        .iter()
        .map(|packet| packet.pts_ns)
        .collect();
    assert_eq!(times, [Some(5_000_000), Some(6_000_000)]);
    let mut reader = BlockingReader::open(Cursor::new(source).into(), Limits::default()).unwrap();
    let receipt = reader
        .seek_previous(0, 6_000_000, &AtomicBool::new(false))
        .unwrap();
    assert!(receipt.used_index);
    assert_eq!(receipt.actual_ns, 6_000_000);
}

#[test]
fn a_seekhead_entry_past_the_segment_is_passed_over() {
    let tags = element(0x53ab, &[0x12, 0x54, 0xc3, 0x67]);
    let entry = element(0x4dbb, &[tags, uint(0x53ac, 1 << 20)].concat());
    let source = mkv(&[
        element(0x114d_9b74, &entry),
        element(0x1654_ae6b, &track(1, 1, &[])),
        cluster(0, block(0, true)),
    ]
    .concat());
    let mut reader = BlockingReader::open(Cursor::new(source).into(), Limits::default()).unwrap();
    assert!(reader.metadata_documents().is_empty());
    let cancel = AtomicBool::new(false);
    assert!(reader.next_packet(&cancel).unwrap().is_some());
    assert!(reader.next_packet(&cancel).unwrap().is_none());
}

#[test]
fn repeated_info_uses_the_copy_with_a_valid_crc() {
    let valid = protected_metadata(0x1549_a966, &uint(0x2a_d7b1, 2_000_000), true);
    let invalid = protected_metadata(0x1549_a966, &uint(0x2a_d7b1, 3_000_000), false);
    let tracks = element(0x1654_ae6b, &track(1, 1, &[]));
    for pair in [
        [&invalid[..], &valid[..]],
        [&valid[..], &invalid[..]],
        [&valid[..], &valid[..]],
    ] {
        let source = mkv(&[pair[0], pair[1], &tracks, &cluster(1, block(0, true))].concat());
        let mut reader =
            BlockingReader::open(Cursor::new(source).into(), Limits::default()).unwrap();
        assert_eq!(reader.metadata_documents().len(), 1);
        let packet = reader
            .next_packet(&AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(packet.pts_ns, Some(2_000_000));
    }
}

#[test]
fn a_seekhead_recovers_valid_info_before_the_first_packet() {
    let invalid = protected_metadata(0x1549_a966, &uint(0x2a_d7b1, 3_000_000), false);
    let valid = protected_metadata(0x1549_a966, &uint(0x2a_d7b1, 2_000_000), true);
    let tracks = element(0x1654_ae6b, &track(1, 1, &[]));
    let media = cluster(1, block(0, true));
    let seek_head = |position| {
        let target = [
            element(0x53ab, &[0x15, 0x49, 0xa9, 0x66]),
            uint(0x53ac, position),
        ];
        element(0x114d_9b74, &element(0x4dbb, &target.concat()))
    };
    let position = (seek_head(0).len() + invalid.len() + tracks.len() + media.len()) as u64;
    let source = mkv(&[seek_head(position), invalid, tracks, media, valid].concat());
    let mut reader = BlockingReader::open(Cursor::new(source).into(), Limits::default()).unwrap();
    assert_eq!(reader.metadata_documents().len(), 1);
    let packet = reader
        .next_packet(&AtomicBool::new(false))
        .unwrap()
        .unwrap();
    assert_eq!(packet.pts_ns, Some(2_000_000));
}

#[test]
fn repeated_cues_use_the_copy_with_a_valid_crc() {
    let tracks = element(0x1654_ae6b, &track(1, 1, &[]));
    let cues = |position, valid| {
        let track_position = element(0xb7, &[uint(0xf7, 1), uint(0xf1, position)].concat());
        let point = element(0xbb, &[uint(0xb3, 0), track_position].concat());
        protected_metadata(0x1c53_bb6b, &point, valid)
    };
    let position = (tracks.len() + 2 * cues(0, true).len()) as u64;
    let valid = cues(position, true);
    let invalid = cues(position + 1, false);
    for pair in [[&invalid[..], &valid[..]], [&valid[..], &invalid[..]]] {
        let source = mkv(&[&tracks[..], pair[0], pair[1], &cluster(0, block(0, true))].concat());
        let mut reader =
            BlockingReader::open(Cursor::new(source).into(), Limits::default()).unwrap();
        let receipt = reader.seek_previous(0, 0, &AtomicBool::new(false)).unwrap();
        assert!(receipt.used_index);
        assert_eq!(receipt.actual_ns, 0);
    }

    let media = cluster(0, block(0, true));
    let cluster_at = (tracks.len() + invalid.len()) as u64;
    let late = cues(cluster_at, true);
    let source = mkv(&[tracks, invalid, media, late].concat());
    let mut reader = BlockingReader::open(Cursor::new(source).into(), Limits::default()).unwrap();
    let cancel = AtomicBool::new(false);
    while reader.next_packet(&cancel).unwrap().is_some() {}
    assert!(reader.seek_previous(0, 0, &cancel).unwrap().used_index);
}

#[test]
fn a_failed_crc_can_fall_back_to_the_first_tracks_before_packets() {
    let first = protected_metadata(0x1654_ae6b, &track(1, 1, &[]), false);
    let second = protected_metadata(0x1654_ae6b, &track(2, 1, &[]), false);
    let media = cluster(0, block(0, true));
    for other in [&[][..], &second] {
        let source = mkv(&[&first[..], other, &media].concat());
        let packets = collect(&source, Limits::default()).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].track, 0);
    }
}

#[test]
fn seek_targets_at_one_offset_must_agree_even_after_a_header_only_visit() {
    let tracks = 0x1654_ae6b_u64;
    let tags = 0x1254_c367_u64;
    let initial = element(tracks, &track(1, 1, &[]));
    let media = cluster(0, block(0, true));
    let late = element(tracks, &track(2, 1, &[]));
    let document = element(
        tags,
        &element(0x7373, &element(0x67c8, &element(0x45a3, b"TITLE"))),
    );
    for repeated_id in [tracks, tags] {
        let index = |at: u64, document_at: u64| {
            let entry = |id: u64, offset| {
                element(
                    0x4dbb,
                    &[
                        element(0x53ab, &id.to_be_bytes()[4..]),
                        uint(0x53ac, offset),
                    ]
                    .concat(),
                )
            };
            element(
                0x114d_9b74,
                &[
                    entry(tracks, at),
                    entry(repeated_id, at),
                    entry(tags, document_at),
                ]
                .concat(),
            )
        };
        let at = (initial.len() + index(0, 0).len() + media.len()) as u64;
        let bytes = mkv(&[
            initial.as_slice(),
            &index(at, at + late.len() as u64),
            &media,
            &late,
            &document,
        ]
        .concat());
        let result = BlockingReader::open(Cursor::new(&bytes).into(), Limits::default());
        if repeated_id == tracks {
            assert_eq!(result.unwrap().metadata_documents().len(), 1);
        } else {
            assert_eq!(
                result.err(),
                Some(Error::Invalid("SeekID disagrees with visited target"))
            );
        }
    }
}

#[test]
fn retained_packet_view_survives_reads_and_reader_drop_without_header_bytes() {
    let bytes = fixture(
        cluster(0, [block(0, true), block(1, false)].concat()),
        false,
    );
    let mut reader = BlockingReader::open(
        BlockingSource::stream(Cursor::new(bytes)),
        Limits::default(),
    )
    .unwrap();
    let first = reader
        .next_packet(&AtomicBool::new(false))
        .unwrap()
        .unwrap();
    assert!(first.data.retained_capacity() >= first.data.len());
    assert_eq!(first.data.as_ref(), [1, 2, 3]);
    let second = reader
        .next_packet(&AtomicBool::new(false))
        .unwrap()
        .unwrap();
    assert_eq!(second.pts_ns, Some(1_000_000));
    drop(reader);
    assert_eq!(first.data.as_ref(), [1, 2, 3]);
}

fn header_removed(header: &[u8], scope: u64, private: &[u8]) -> Vec<u8> {
    let encoding = element(
        0x6d80,
        &element(
            0x6240,
            &[
                uint(0x5032, scope),
                element(0x5034, &[uint(0x4254, 3), element(0x4255, header)].concat()),
            ]
            .concat(),
        ),
    );
    let track = [
        uint(0xd7, 1),
        uint(0x73c5, 1),
        uint(0x83, 2),
        element(0x86, b"A_PCM/INT/LIT"),
        element(0x63a2, private),
        encoding,
    ]
    .concat();
    mkv(&[
        element(0x1654ae6b, &element(0xae, &track)),
        cluster(0, element(0xa3, &[0x81, 0, 0, 0x80])),
    ]
    .concat())
}

#[test]
fn header_removal_restores_zero_length_blocks_and_private_scope_independently() {
    let cancel = AtomicBool::new(false);
    for scope in [1, 2, 3] {
        let bytes = header_removed(b"ab", scope, b"cd");
        let mut demux = BlockingReader::open(
            BlockingSource::stream(Cursor::new(bytes)),
            Limits::default(),
        )
        .unwrap();
        assert_eq!(
            demux.tracks()[0].codec_private,
            if scope & 2 != 0 {
                b"abcd".to_vec()
            } else {
                b"cd".to_vec()
            }
        );
        let p = demux.next_packet(&cancel).unwrap().unwrap();
        assert_eq!(
            p.data.as_ref(),
            if scope & 1 != 0 { &b"ab"[..] } else { &b""[..] }
        );
    }
}

#[test]
fn restored_header_is_bounded_by_the_decoded_packet_limit() {
    let bytes = header_removed(&[0x55; 32], 1, &[]);
    let mut demux = BlockingReader::open(
        BlockingSource::stream(Cursor::new(bytes)),
        Limits {
            block_bytes: 8,
            ..Limits::default()
        },
    )
    .unwrap();
    assert!(matches!(
        demux.next_packet(&AtomicBool::new(false)),
        Err(Error::Limit {
            requested: 32,
            maximum: 8
        })
    ));
}

#[test]
fn cyclic_seek_heads_are_bounded_and_cannot_fabricate_missing_tracks() {
    for (seek_id, reason) in [
        (&[0x11, 0x4d, 0x9b, 0x74][..], "missing Tracks"),
        (&[0, 0x11, 0x4d, 0x9b, 0x74], "SeekID width"),
    ] {
        let entry = element(
            0x4dbb,
            &[element(0x53ab, seek_id), uint(0x53ac, 0)].concat(),
        );
        let body = [element(0x114d9b74, &entry), cluster(0, block(0, true))].concat();
        let document = mkv(&body);
        assert_eq!(
            BlockingReader::open(Cursor::new(document).into(), Limits::default()).unwrap_err(),
            Error::Invalid(reason),
        );
    }
}

#[test]
fn a_repeated_ebml_header_child_keeps_its_first_occurrence() {
    let header = element(
        0x1a45dfa3,
        &[
            element(0x4282, b"matroska"),
            element(0x4282, b"other"),
            uint(0x42f7, 1),
            uint(0x42f7, 9),
        ]
        .concat(),
    );
    let bytes = fixture(cluster(0, block(0, true)), false);
    let plain = element(0x1a45dfa3, &element(0x4282, b"matroska"));
    let bytes = [header, bytes[plain.len()..].to_vec()].concat();
    let packets = collect(&bytes, Limits::default()).unwrap();
    assert_eq!(packets.len(), 1);
}

#[test]
fn document_type_ends_at_the_first_nul() {
    let bytes = fixture(cluster(0, block(0, true)), false);
    let plain = element(0x1a45dfa3, &element(0x4282, b"matroska"));
    let open = |doctype: &[u8]| {
        let header = element(0x1a45dfa3, &element(0x4282, doctype));
        collect(
            &[header.as_slice(), &bytes[plain.len()..]].concat(),
            Limits::default(),
        )
    };
    for value in [b"matroska\0\xff".as_slice(), b"webm\0\xff"] {
        let packets = open(value).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].data.as_ref(), [1, 2, 3]);
    }
    for value in [b"webmx\0".as_slice(), b"\0matroska", b"matroskA\0"] {
        assert!(matches!(
            open(value),
            Err(Error::Unsupported("document type"))
        ));
    }
}

#[test]
fn header_restore_handles_each_lace_and_rejects_duplicate_encoding_orders() {
    let encode = |order: u64, header: &[u8]| {
        element(
            0x6240,
            &[
                uint(0x5031, order),
                element(0x5034, &[uint(0x4254, 3), element(0x4255, header)].concat()),
            ]
            .concat(),
        )
    };
    for duplicate in [false, true] {
        let settings = element(
            0x6d80,
            &[encode(0, b"a"), encode(if duplicate { 0 } else { 2 }, b"b")].concat(),
        );
        let track = [
            uint(0xd7, 1),
            uint(0x73c5, 1),
            uint(0x83, 2),
            element(0x86, b"A_PCM/INT/LIT"),
            settings,
        ]
        .concat();
        let laced = element(0xa3, &[0x81, 0, 0, 0x84, 1, b'x', b'y']);
        let document = mkv(&[
            element(0x1654ae6b, &element(0xae, &track)),
            cluster(0, laced),
        ]
        .concat());
        let result = collect(&document, Limits::default());
        if duplicate {
            assert!(matches!(
                result,
                Err(Error::Invalid("duplicate content encoding order"))
            ));
        } else {
            let packets = result.unwrap();
            assert_eq!(packets[0].data.as_ref(), b"abx");
            assert_eq!(packets[1].data.as_ref(), b"aby");
        }
    }
}

#[test]
fn later_lace_timestamps_remain_unknown_without_container_duration() {
    let laced = element(0xa3, &[0x81, 0, 0, 0x84, 1, 1, 2]);
    let bytes = fixture_with_duration(cluster(0, laced), false, false);
    let packets = collect(&bytes, Limits::default()).unwrap();
    assert_eq!(packets.len(), 2);
    assert_eq!(packets[0].pts_ns, Some(0));
    assert_eq!(packets[1].pts_ns, None);
}

#[test]
fn a_zero_block_duration_times_only_the_first_laced_frame_before_and_after_a_seek() {
    // A keyframe BlockGroup whose fixed-size lace holds two frames, BlockDuration 0.
    let group = element(
        0xa0,
        &[element(0xa1, &[0x81, 0, 0, 0x04, 1, 1, 2]), uint(0x9b, 0)].concat(),
    );
    let clusters = [cluster(0, block(0, true)), cluster(40, group)].concat();
    for with_default in [false, true] {
        let bytes = fixture_with_duration(clusters.clone(), false, with_default);
        let timed = |packets: &[Packet]| {
            packets
                .iter()
                .map(|p| (p.pts_ns, p.duration_ns))
                .collect::<Vec<_>>()
        };
        // DefaultDuration (1 ms here) places the second frame; the zero does not.
        let expected = [
            (Some(40_000_000), Some(0)),
            (with_default.then_some(41_000_000), Some(0)),
        ];
        let packets = collect(&bytes, Limits::default()).unwrap();
        assert_eq!(timed(&packets[1..]), expected, "default {with_default}");
        let mut d = BlockingReader::open(Cursor::new(bytes).into(), Limits::default()).unwrap();
        let cancel = AtomicBool::new(false);
        let receipt = d.seek_previous(0, 40_000_000, &cancel).unwrap();
        assert_eq!(receipt.actual_ns, 40_000_000);
        let mut after = Vec::new();
        while let Some(p) = d.next_packet(&cancel).unwrap() {
            after.push(p);
        }
        assert_eq!(timed(&after), expected, "default {with_default} after seek");
    }
}

#[test]
fn laced_keyframe_seek_receipt_describes_the_block_that_is_replayed() {
    let laced = element(0xa3, &[0x81, 0, 0, 0x84, 1, 1, 2]);
    let bytes = fixture(cluster(0, laced), false);
    let mut d = BlockingReader::open(Cursor::new(bytes).into(), Limits::default()).unwrap();
    let cancel = AtomicBool::new(false);
    let receipt = d.seek_previous(0, 1_000_000, &cancel).unwrap();
    assert_eq!(receipt.actual_ns, 0);
    assert_eq!(
        d.next_packet(&cancel).unwrap().unwrap().pts_ns,
        Some(receipt.actual_ns)
    );
}

#[test]
fn unknown_cluster_ends_at_a_sibling_cluster_and_at_physical_eof() {
    let unknown = [
        vec![0x1f, 0x43, 0xb6, 0x75, 0xff],
        uint(0xe7, 0),
        block(0, true),
    ]
    .concat();
    let bytes = fixture([unknown, cluster(10, block(0, true))].concat(), true);
    let packets = collect(&bytes, Limits::default()).unwrap();
    assert_eq!(packets.len(), 2);
    assert_eq!(packets[1].pts_ns, Some(10_000_000));
}

#[test]
fn every_truncated_finite_document_fails_without_becoming_clean_eof() {
    let bytes = fixture(cluster(0, block(0, true)), false);
    for cut in 0..bytes.len() {
        assert!(
            collect(&bytes[..cut], Limits::default()).is_err(),
            "cut={cut}"
        );
    }
    assert_eq!(collect(&bytes, Limits::default()).unwrap().len(), 1);
}

#[test]
fn resource_limits_reject_before_allocating_large_elements() {
    let bytes = fixture(cluster(0, block(0, true)), false);
    for (limits, expected_bytes) in [
        (
            Limits {
                metadata_bytes: 1,
                ..Limits::default()
            },
            11,
        ),
        (
            Limits {
                block_bytes: 1,
                ..Limits::default()
            },
            7,
        ),
    ] {
        assert_eq!(
            collect(&bytes, limits).unwrap_err(),
            Error::Limit {
                requested: expected_bytes,
                maximum: 1,
            }
        );
    }
    for (limits, expected) in [
        (
            Limits {
                elements: 2,
                ..Limits::default()
            },
            Error::Policy("element count"),
        ),
        (
            Limits {
                scan_bytes: 8,
                ..Limits::default()
            },
            Error::Limit {
                requested: 11,
                maximum: 3,
            },
        ),
    ] {
        assert_eq!(collect(&bytes, limits).unwrap_err(), expected);
    }
}

#[test]
fn seek_after_eof_lands_on_previous_keyframe_and_restarts_packet_reads() {
    let bytes = fixture(
        cluster(
            0,
            [block(0, true), block(10, false), block(20, true)].concat(),
        ),
        false,
    );
    let mut d = BlockingReader::open(Cursor::new(bytes).into(), Limits::default()).unwrap();
    let cancel = AtomicBool::new(false);
    while d.next_packet(&cancel).unwrap().is_some() {}
    for (target, expected) in [(15_000_000, 0), (99_000_000, 20_000_000), (0, 0)] {
        assert_eq!(
            d.seek_previous(0, target, &cancel).unwrap().actual_ns,
            expected
        );
        let p = d.next_packet(&cancel).unwrap().unwrap();
        assert!(p.keyframe);
        assert_eq!(p.pts_ns, Some(expected));
    }
}

#[test]
fn a_sequential_reader_can_restart_in_its_pool_after_a_bad_block() {
    let malformed = simple(1, 1, 0x84, &[1, 1, 2, 3]);
    let source = fixture(cluster(0, [block(0, true), malformed].concat()), false);
    let mut reader = BlockingReader::open(
        BlockingSource::stream(Cursor::new(source)),
        Limits::default(),
    )
    .unwrap();
    let pool = reader.budget().clone();
    let cancel = AtomicBool::new(false);
    let retained = reader.next_typed_packet(&cancel).unwrap().unwrap();
    assert!(matches!(
        reader.next_typed_packet(&cancel),
        Err(Error::Invalid("fixed lace remainder"))
    ));

    let source = fixture(cluster(1, block(0, true)), false);
    let mut restarted = reader
        .restart_with(BlockingSource::stream(Cursor::new(source)))
        .unwrap();
    assert!(restarted.budget().same_pool(&pool));
    let packet = restarted.next_typed_packet(&cancel).unwrap().unwrap();
    assert_eq!(packet.packet.pts_ns, Some(1_000_000));
    assert_eq!(retained.packet.data.as_ref(), &[1, 2, 3]);
}

#[test]
fn blocking_seek_queues_configuration_before_the_landing_packet() {
    use triergon_core::Time;
    use triergon_core::container::{SeekPolicy, SeekRequest, TrackId};

    let bytes = include_bytes!("fixtures/cue-reference-next/group-state-prefix-later-rap.mkv");
    let mut reader = BlockingReader::open(Cursor::new(bytes).into(), Limits::default()).unwrap();
    let cancel = AtomicBool::new(false);
    while reader.next_typed_packet(&cancel).unwrap().is_some() {}
    let request = SeekRequest {
        track: TrackId(1),
        target: Time::new(2_000_000_001, 2_000_000_000).unwrap(),
        policy: SeekPolicy::PreviousRandomAccess,
    };
    let pool = reader.budget().clone();
    let held = pool.reserve(pool.available()).unwrap();
    assert!(matches!(
        reader.seek(request, &cancel),
        Err(Error::Backpressure(_))
    ));
    drop(held);
    let receipt = reader.seek(request, &cancel).unwrap();
    let target = Time::new(1, 1).unwrap();
    assert_eq!(receipt.requested, target);
    assert_eq!(receipt.landing, target);
    let mut generation = None;
    while let Some(event) = reader.next_event(&cancel).unwrap() {
        match event {
            Event::Configuration(configuration) => generation = Some(configuration.generation()),
            Event::Packet(packet) => {
                assert_eq!(packet.packet.pts_ns, Some(1_000_000_000));
                assert_eq!(Some(packet.configuration.generation()), generation);
                return;
            }
            _ => (),
        }
    }
    panic!("expected a packet after the seek configuration");
}

#[test]
fn cancel_and_failed_seek_cannot_leave_stale_pending_packets() {
    let bytes = fixture(cluster(0, block(0, true)), false);
    let mut d = BlockingReader::open(Cursor::new(bytes).into(), Limits::default()).unwrap();
    let cancel = AtomicBool::new(true);
    assert!(matches!(d.next_packet(&cancel), Err(Error::Cancelled)));
    cancel.store(false, Ordering::Relaxed);
    assert!(d.next_packet(&cancel).is_err());
    assert!(d.seek_previous(0, -1, &cancel).is_err());
    assert!(d.next_packet(&cancel).is_err());
    d.seek_previous(0, 0, &cancel).unwrap();
    assert!(d.next_packet(&cancel).unwrap().is_some());
}

struct Faulty {
    source: Cursor<Vec<u8>>,
    fail: Arc<AtomicBool>,
}
impl Read for Faulty {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.fail.load(Ordering::Relaxed) {
            Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "injected read fault",
            ))
        } else {
            self.source.read(out)
        }
    }
}
#[test]
fn transport_failure_is_not_eof() {
    // Larger than any read-ahead window, so packet reads after the fault need input.
    let clusters: Vec<u8> = (0..40_000)
        .flat_map(|time| cluster(time, block(0, true)))
        .collect();
    let fail = Arc::new(AtomicBool::new(false));
    let source = Faulty {
        source: Cursor::new(fixture(clusters, true)),
        fail: fail.clone(),
    };
    let mut d = BlockingReader::open(BlockingSource::stream(source), Limits::default()).unwrap();
    fail.store(true, Ordering::Relaxed);
    let cancel = AtomicBool::new(false);
    let error = loop {
        match d.next_packet(&cancel) {
            Ok(Some(_)) => continue,
            Ok(None) => panic!("transport failure reported as end of stream"),
            Err(error) => break error,
        }
    };
    assert!(matches!(error, Error::Io(io::ErrorKind::ConnectionReset)));
}

#[test]
fn bounded_deterministic_mutation_campaign_does_not_panic_or_hang() {
    let original = fixture(
        cluster(0, [block(0, true), block(20, false)].concat()),
        false,
    );
    for index in 0..original.len() {
        for value in [0, 0x7f, 0x80, 0xff] {
            let mut bytes = original.clone();
            bytes[index] = value;
            let limits = Limits {
                metadata_bytes: 4096,
                block_bytes: 4096,
                elements: 1000,
                scan_bytes: 8192,
                ..Limits::default()
            };
            let _ = collect(&bytes, limits);
        }
    }
}

#[test]
fn zlib_compressed_frames_and_private_restore_their_original_bytes() {
    // Independently authored RFC 1951 stored block containing "abc" and Adler-32.
    let compressed = [120, 1, 1, 3, 0, 252, 255, 97, 98, 99, 2, 77, 1, 39];
    let encoding = element(
        0x6d80,
        &element(
            0x6240,
            &[uint(0x5032, 3), element(0x5034, &uint(0x4254, 0))].concat(),
        ),
    );
    let track = [
        uint(0xd7, 1),
        uint(0x73c5, 1),
        uint(0x83, 2),
        element(0x86, b"A_PCM/INT/LIT"),
        element(0x63a2, &compressed),
        encoding,
    ]
    .concat();
    let bytes = mkv(&[
        element(0x1654ae6b, &element(0xae, &track)),
        cluster(
            0,
            element(0xa3, &[&[0x81, 0, 0, 0x80][..], &compressed].concat()),
        ),
    ]
    .concat());
    let mut reader = BlockingReader::open(
        BlockingSource::stream(Cursor::new(bytes)),
        Limits::default(),
    )
    .unwrap();
    assert_eq!(reader.tracks()[0].codec_private, b"abc");
    assert_eq!(
        reader
            .next_packet(&AtomicBool::new(false))
            .unwrap()
            .unwrap()
            .data
            .as_ref(),
        b"abc"
    );
}

fn indexed_fixture() -> Vec<u8> {
    indexed_fixture_with_sparse_tail(false)
}

fn indexed_fixture_with_sparse_tail(sparse: bool) -> Vec<u8> {
    let video = element(
        0xae,
        &[
            uint(0xd7, 1),
            uint(0x73c5, 1),
            uint(0x83, 1),
            element(0x86, b"V_MPEG4/ISO/AVC"),
        ]
        .concat(),
    );
    let audio = element(
        0xae,
        &[
            uint(0xd7, 2),
            uint(0x73c5, 2),
            uint(0x83, 2),
            uint(0x56bb, 3_000_000_000),
            element(0x86, b"A_PCM/INT/LIT"),
        ]
        .concat(),
    );
    let tracks = element(0x1654ae6b, &[video, audio].concat());
    let head = |position| {
        element(
            0x114d9b74,
            &element(
                0x4dbb,
                &[
                    element(0x53ab, &[0x1c, 0x53, 0xbb, 0x6b]),
                    uint(0x53ac, position),
                ]
                .concat(),
            ),
        )
    };
    let mut clusters = Vec::new();
    let mut cues = Vec::new();
    for time in [0, 2000, 4000, 6000, 8000] {
        let position = tracks.len() + head(0).len() + clusters.len();
        if !sparse || time <= 4000 {
            cues.extend(element(
                0xbb,
                &[
                    uint(0xb3, time),
                    element(0xb7, &[uint(0xf7, 1), uint(0xf1, position as u64)].concat()),
                ]
                .concat(),
            ));
        }
        let audio = element(0xa3, &[0x82, 0, 0, 0x80, 4, 5, 6]);
        let padding = if time == 0 {
            element(0xec, &vec![0; 262144])
        } else {
            Vec::new()
        };
        clusters.extend(cluster(time, [block(0, true), audio, padding].concat()));
    }
    let cue_position = tracks.len() + head(0).len() + clusters.len();
    let body = [
        tracks,
        head(cue_position as u64),
        clusters,
        element(0x1c53bb6b, &cues),
    ]
    .concat();
    mkv(&body)
}

#[test]
fn cues_seek_skips_distant_data_with_a_small_scan_budget() {
    let bytes = indexed_fixture();
    let mut reader = BlockingReader::open(
        Cursor::new(bytes).into(),
        Limits {
            scan_bytes: 32768,
            ..Limits::default()
        },
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    let receipt = reader.seek_previous(0, 7_500_000_000, &cancel).unwrap();
    assert_eq!(receipt.actual_ns, 6_000_000_000);
    assert!(receipt.scanned_bytes < 32768);
    assert_eq!(
        reader.next_packet(&cancel).unwrap().unwrap().pts_ns,
        Some(6_000_000_000)
    );
}

#[test]
fn seek_scan_does_not_bypass_the_budget_for_an_unknown_leaf() {
    let mut bytes = indexed_fixture();
    let void = bytes
        .windows(4)
        .position(|range| range == [0xec, 0x24, 0, 0])
        .unwrap();
    bytes[void] = 0xed;
    let mut reader = BlockingReader::open(
        Cursor::new(bytes).into(),
        Limits {
            scan_bytes: 32768,
            ..Limits::default()
        },
    )
    .unwrap();
    let error = reader
        .seek_previous(0, 7_500_000_000, &AtomicBool::new(false))
        .unwrap_err();
    assert!(matches!(error, Error::Limit { requested: 262144, maximum } if maximum < 32768));
}

#[test]
fn playback_seek_retains_all_track_preroll_and_resets_after_eof_and_cancel() {
    let mut reader =
        BlockingReader::open(Cursor::new(indexed_fixture()).into(), Limits::default()).unwrap();
    let cancel = AtomicBool::new(false);
    while reader.next_packet(&cancel).unwrap().is_some() {}
    for target in [7_500_000_000, 2_500_000_000, 9_000_000_000, 0] {
        let receipt = reader.seek_for_playback(0, target, &cancel).unwrap();
        assert_eq!(receipt.discard_until_ns, target);
        assert_eq!(receipt.preroll_ns, 3_000_000_000);
        assert!(receipt.used_index);
        let first = reader.next_packet(&cancel).unwrap().unwrap();
        assert!(first.keyframe);
        assert!(first.pts_ns.unwrap() <= target);
        assert!(first.pts_ns.unwrap() <= target.saturating_sub(3_000_000_000).max(0));
        let audio = reader.next_packet(&cancel).unwrap().unwrap();
        assert_eq!(audio.track, 1);
        assert_eq!(audio.pts_ns, first.pts_ns);
    }
    cancel.store(true, Ordering::Relaxed);
    assert!(matches!(
        reader.seek_for_playback(0, 7_000_000_000, &cancel),
        Err(Error::Cancelled)
    ));
    cancel.store(false, Ordering::Relaxed);
    assert!(matches!(
        reader.next_packet(&cancel),
        Err(Error::Invalid(_))
    ));
    reader.seek_for_playback(0, 7_000_000_000, &cancel).unwrap();
    assert_eq!(
        reader.next_packet(&cancel).unwrap().unwrap().pts_ns,
        Some(4_000_000_000)
    );
}

#[test]
fn a_forged_cue_target_falls_back_to_a_scan_and_index_limits_are_rejected() {
    let mut bytes = indexed_fixture();
    let cue = bytes.windows(4).position(|b| b == [0x1c, 0x53, 0xbb, 0x6b]);
    assert!(cue.is_some());
    let mut reader = BlockingReader::open(
        Cursor::new(bytes.clone()).into(),
        Limits {
            index_entries: 1,
            ..Limits::default()
        },
    )
    .unwrap();
    assert!(matches!(
        reader.seek_previous(0, 7_500_000_000, &AtomicBool::new(false)),
        Err(Error::Policy(_))
    ));
    // Corrupt the final CueClusterPosition to point at Segment metadata.
    let at = bytes.windows(2).rposition(|b| b == [0xf1, 0x88]).unwrap();
    bytes[at + 2..at + 10].fill(0);
    let mut reader = BlockingReader::open(Cursor::new(bytes).into(), Limits::default()).unwrap();
    let cancel = AtomicBool::new(false);
    let receipt = reader
        .seek_for_playback(0, 20_000_000_000, &cancel)
        .unwrap();
    assert!(!receipt.used_index);
    assert_eq!(receipt.actual_ns, 8_000_000_000);
    assert_eq!(
        reader.next_packet(&cancel).unwrap().unwrap().pts_ns,
        Some(8_000_000_000)
    );
}

#[test]
fn a_stale_cue_position_falls_back_to_a_scan_within_the_same_allowance() {
    let cancel = AtomicBool::new(false);
    let intact = indexed_fixture();
    let at = intact.windows(2).rposition(|b| b == [0xf1, 0x88]).unwrap() + 2;
    let position = u64::from_be_bytes(intact[at..at + 8].try_into().unwrap());
    // Inside the Cluster, inside its predecessor, and past the Segment's end.
    for stale in [position + 1, position - 3, intact.len() as u64 + 100] {
        let mut bytes = intact.clone();
        bytes[at..at + 8].copy_from_slice(&stale.to_be_bytes());
        let mut reader =
            BlockingReader::open(Cursor::new(bytes.clone()).into(), Limits::default()).unwrap();
        for playback in [false, true] {
            let receipt = if playback {
                reader.seek_for_playback(0, 20_000_000_000, &cancel)
            } else {
                reader.seek_previous(0, 9_000_000_000, &cancel)
            }
            .unwrap();
            assert!(!receipt.used_index, "{stale}");
            assert_eq!(receipt.actual_ns, 8_000_000_000, "{stale}");
            // The whole Segment is scanned, the first Cluster's padding included.
            assert!(receipt.scanned_bytes > 262_144);
            let packet = reader.next_packet(&cancel).unwrap().unwrap();
            assert_eq!(packet.pts_ns, Some(8_000_000_000));
        }
        // An intact Cue of the same index still lands without a scan.
        let receipt = reader.seek_previous(0, 2_500_000_000, &cancel).unwrap();
        assert!(receipt.used_index);
        assert_eq!(receipt.actual_ns, 2_000_000_000);
        let mut bounded = BlockingReader::open(
            Cursor::new(bytes).into(),
            Limits {
                scan_bytes: 32768,
                ..Limits::default()
            },
        )
        .unwrap();
        assert!(matches!(
            bounded.seek_previous(0, 9_000_000_000, &cancel),
            Err(Error::Limit { .. })
        ));
    }
}

#[test]
fn extreme_future_cue_does_not_prevent_a_seek_to_the_first_block() {
    let tracks = element(
        0x1654ae6b,
        &element(
            0xae,
            &[
                uint(0xd7, 1),
                uint(0x73c5, 1),
                uint(0x83, 1),
                element(0x86, b"V_MPEG4/ISO/AVC"),
            ]
            .concat(),
        ),
    );
    let cues = element(
        0x1c53bb6b,
        &element(
            0xbb,
            &[
                uint(0xb3, u64::MAX),
                element(0xb7, &[uint(0xf7, 1), uint(0xf1, 0)].concat()),
            ]
            .concat(),
        ),
    );
    let body = [
        element(0x1549a966, &uint(0x2ad7b1, u64::MAX)),
        tracks,
        cues,
        cluster(0, block(0, true)),
    ]
    .concat();
    let bytes = mkv(&body);
    let mut reader = BlockingReader::open(Cursor::new(bytes).into(), Limits::default()).unwrap();
    let cancel = AtomicBool::new(false);
    let receipt = reader.seek_previous(0, 0, &cancel).unwrap();
    assert_eq!(receipt.actual_ns, 0);
    assert!(reader.next_packet(&cancel).unwrap().unwrap().keyframe);
}

#[test]
fn compressed_private_data_is_charged_to_the_shared_metadata_budget() {
    let compressed = [
        120, 156, 75, 76, 28, 5, 163, 128, 250, 0, 0, 238, 186, 227, 89,
    ];
    let encoding = element(
        0x6d80,
        &element(
            0x6240,
            &[uint(0x5032, 2), element(0x5034, &uint(0x4254, 0))].concat(),
        ),
    );
    let mut tracks = Vec::new();
    for number in 1..=4 {
        tracks.extend(element(
            0xae,
            &[
                uint(0xd7, number),
                uint(0x73c5, number),
                uint(0x83, 2),
                element(0x86, b"A_PCM/INT/LIT"),
                element(0x63a2, &compressed),
                encoding.clone(),
            ]
            .concat(),
        ));
    }
    let bytes = mkv(&[element(0x1654ae6b, &tracks), cluster(0, block(0, true))].concat());
    assert_eq!(
        BlockingReader::open(
            BlockingSource::stream(Cursor::new(bytes)),
            Limits {
                metadata_bytes: 1024,
                ..Limits::default()
            }
        )
        .unwrap_err(),
        Error::Limit {
            requested: 1,
            maximum: 0,
        }
    );
}

#[test]
fn private_data_with_a_restored_header_is_charged_to_the_shared_metadata_budget() {
    let track = |number: u64| {
        let algorithm = [uint(0x4254, 3), element(0x4255, &[7; 100])].concat();
        let encoding = [uint(0x5032, 2), element(0x5034, &algorithm)].concat();
        track(
            number,
            2,
            &[
                element(0x63a2, &[9; 100]),
                element(0x6d80, &element(0x6240, &encoding)),
            ]
            .concat(),
        )
    };
    let tracks = element(0x1654_ae6b, &[track(1), track(2)].concat());
    let open = |spare: usize| {
        let bytes = mkv(&[&tracks[..], &cluster(0, block(0, true))].concat());
        let limits = Limits {
            metadata_bytes: tracks.len() + spare,
            ..Limits::default()
        };
        BlockingReader::open(BlockingSource::stream(Cursor::new(bytes)), limits)
    };
    assert_eq!(open(420).unwrap().tracks()[1].codec_private.len(), 200);
    assert!(matches!(open(300), Err(Error::Limit { .. })));
}

#[test]
fn failed_index_load_cannot_become_a_silent_missing_index_on_retry() {
    let mut bytes = indexed_fixture();
    let at = bytes.windows(2).rposition(|b| b == [0xf1, 0x88]).unwrap();
    bytes[at + 2..at + 10].fill(255);
    let mut reader = BlockingReader::open(Cursor::new(bytes).into(), Limits::default()).unwrap();
    let cancel = AtomicBool::new(false);
    assert!(reader.seek_previous(0, 7_500_000_000, &cancel).is_err());
    assert!(reader.seek_previous(0, 7_500_000_000, &cancel).is_err());
}

#[test]
fn sparse_cues_seek_past_end_reaches_the_last_actual_random_access_block() {
    let mut reader = BlockingReader::open(
        Cursor::new(indexed_fixture_with_sparse_tail(true)).into(),
        Limits::default(),
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    for _ in 0..2 {
        let receipt = reader
            .seek_for_playback(0, 15_000_000_000, &cancel)
            .unwrap();
        assert_eq!(receipt.actual_ns, 8_000_000_000);
        assert!(receipt.used_index);
        assert_eq!(
            reader.next_packet(&cancel).unwrap().unwrap().pts_ns,
            Some(8_000_000_000)
        );
        while reader.next_packet(&cancel).unwrap().is_some() {}
    }
}

#[test]
fn laced_decompression_shares_one_decoded_block_budget() {
    let compressed = [
        120, 156, 75, 76, 28, 5, 163, 128, 250, 0, 0, 238, 186, 227, 89,
    ];
    let encoding = element(0x6d80, &element(0x6240, &element(0x5034, &uint(0x4254, 0))));
    let track = [
        uint(0xd7, 1),
        uint(0x73c5, 1),
        uint(0x83, 2),
        element(0x86, b"A_PCM/INT/LIT"),
        encoding,
    ]
    .concat();
    let block = element(
        0xa3,
        &[&[0x81, 0, 0, 0x84, 1][..], &compressed, &compressed].concat(),
    );
    let bytes = mkv(&[
        element(0x1654ae6b, &element(0xae, &track)),
        cluster(0, block),
    ]
    .concat());
    assert_eq!(
        collect(
            &bytes,
            Limits {
                block_bytes: 1024,
                ..Limits::default()
            }
        )
        .unwrap_err(),
        Error::Limit {
            requested: 1,
            maximum: 0,
        }
    );
}

#[test]
fn beginning_replay_is_a_source_position_fact_not_a_zero_timestamp_guess() {
    let bytes = fixture(
        [
            cluster(10_000, block(0, true)),
            cluster(20_000, block(0, true)),
        ]
        .concat(),
        false,
    );
    let mut d = BlockingReader::open(Cursor::new(bytes).into(), Limits::default()).unwrap();
    let cancel = AtomicBool::new(false);
    let later = d.seek_for_playback(0, 20_500_000_000, &cancel).unwrap();
    assert_eq!(later.actual_ns, 20_000_000_000);
    assert!(!later.replays_from_start);
    let beginning = d.seek_for_playback(0, 10_500_000_000, &cancel).unwrap();
    assert_eq!(beginning.actual_ns, 10_000_000_000);
    assert!(beginning.replays_from_start);
    assert!(
        !d.seek_previous(0, 10_500_000_000, &cancel)
            .unwrap()
            .replays_from_start
    );
}

fn colour_track_fixture(colour: &[u8]) -> Vec<u8> {
    let track = [
        uint(0xd7, 1),
        uint(0x73c5, 1),
        uint(0x83, 1),
        element(0x86, b"V_MPEG4/ISO/AVC"),
        element(
            0xe0,
            &[uint(0xb0, 128), uint(0xba, 72), element(0x55b0, colour)].concat(),
        ),
    ]
    .concat();
    mkv(&[
        element(0x1654ae6b, &element(0xae, &track)),
        cluster(0, block(0, true)),
    ]
    .concat())
}

#[test]
fn colour_metadata_obeys_byte_and_track_budgets_and_retains_source_after_drop() {
    let colour = [
        uint(0x55b1, 9),
        uint(0x55b2, 10),
        element(0x55d0, &element(0x55d1, &0.68_f32.to_be_bytes())),
    ]
    .concat();
    let bytes = colour_track_fixture(&colour);
    let d = BlockingReader::open(
        BlockingSource::stream(Cursor::new(&bytes)),
        Limits::default(),
    )
    .unwrap();
    let t = d.tracks()[0].clone();
    drop(d);
    let c = t.colour.unwrap();
    assert_eq!(c.bits_per_channel, 10);
    assert_eq!(c.matrix_coefficients, 9);
    assert_eq!(
        c.mastering.unwrap().chromaticity[0],
        Some(f64::from(0.68_f32))
    );
    assert!(
        t.source_metadata
            .windows(colour.len())
            .any(|part| part == colour)
    );
    let open = |limits| BlockingReader::open(BlockingSource::stream(Cursor::new(&bytes)), limits);
    assert_eq!(
        open(Limits {
            metadata_bytes: 8,
            ..Limits::default()
        })
        .unwrap_err(),
        Error::Limit {
            requested: 11,
            maximum: 8,
        }
    );
    assert!(matches!(
        open(Limits {
            tracks: 0,
            ..Limits::default()
        }),
        Err(Error::Policy(_))
    ));
}

#[test]
fn colour_values_are_reported_as_written_repeats_keep_the_first_and_bad_widths_fail() {
    let open = |colour: &[u8]| {
        BlockingReader::open(
            BlockingSource::stream(Cursor::new(colour_track_fixture(colour))),
            Limits::default(),
        )
    };
    let nan = element(0x55d0, &element(0x55d1, &f64::NAN.to_be_bytes()));
    let mastering = open(&nan).unwrap().tracks()[0].colour.unwrap().mastering;
    assert!(mastering.unwrap().chromaticity[0].is_some_and(f64::is_nan));
    let repeated = [uint(0x55b1, 9), uint(0x55b1, 1)].concat();
    let colour = open(&repeated).unwrap().tracks()[0].colour.unwrap();
    assert_eq!(colour.matrix_coefficients, 9);
    let three_byte_float = element(0x55d0, &element(0x55d1, &[0; 3]));
    assert!(matches!(open(&three_byte_float), Err(Error::Invalid(_))));
}

#[test]
fn disabled_track_lacing_and_duplicate_track_uid_are_rejected() {
    let mut track = [
        uint(0xd7, 1),
        uint(0x73c5, 1),
        uint(0x83, 2),
        element(0x86, b"A_PCM/INT/LIT"),
        uint(0x9c, 0),
    ]
    .concat();
    let header = element(0x1a45dfa3, &element(0x4282, b"matroska"));
    let lace = element(0xa3, &[0x81, 0, 0, 0x84, 1, 1, 2, 3, 4]);
    let bytes = [
        header.clone(),
        element(
            0x18538067,
            &[
                element(0x1654ae6b, &element(0xae, &track)),
                cluster(0, lace),
            ]
            .concat(),
        ),
    ]
    .concat();
    assert!(matches!(
        collect(&bytes, Limits::default()),
        Err(Error::Invalid("lacing forbidden by track"))
    ));
    let mut other = track.clone();
    other.splice(0..uint(0xd7, 1).len(), uint(0xd7, 2));
    track = [element(0xae, &track), element(0xae, &other)].concat();
    let bytes = [
        header,
        element(
            0x18538067,
            &[element(0x1654ae6b, &track), cluster(0, block(0, true))].concat(),
        ),
    ]
    .concat();
    assert!(matches!(
        BlockingReader::open(
            BlockingSource::stream(Cursor::new(bytes)),
            Limits::default()
        ),
        Err(Error::Invalid("duplicate track UID"))
    ));
}

#[test]
fn ietf_source_language_precedes_legacy_independently_of_storage_order() {
    let header = element(0x1a45dfa3, &element(0x4282, b"matroska"));
    let legacy = element(0x22b59c, b"fre");
    let ietf = element(0x22b59d, b"fr-CA");
    for languages in [
        [legacy.clone(), ietf.clone()].concat(),
        [ietf.clone(), legacy.clone()].concat(),
    ] {
        let track = [
            uint(0xd7, 1),
            uint(0x73c5, 1),
            uint(0x83, 1),
            element(0x86, b"V_MPEG4/ISO/AVC"),
            languages,
        ]
        .concat();
        let bytes = [
            header.clone(),
            element(
                0x18538067,
                &[
                    element(0x1654ae6b, &element(0xae, &track)),
                    cluster(0, block(0, true)),
                ]
                .concat(),
            ),
        ]
        .concat();
        let d = BlockingReader::open(
            BlockingSource::stream(Cursor::new(bytes)),
            Limits::default(),
        )
        .unwrap();
        let t = &d.tracks()[0];
        assert_eq!(t.language, "fre");
        assert_eq!(t.language_bcp47.as_deref(), Some("fr-CA"));
        assert_eq!(t.effective_language(), "fr-CA");
    }
}

#[test]
fn late_catalogue_metadata_and_attachments_survive_eof_repeated_seeks_and_faults() {
    use std::io::{Seek, SeekFrom};
    struct SeekFault {
        inner: Cursor<Vec<u8>>,
        fail: Arc<AtomicBool>,
    }
    impl Read for SeekFault {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            self.inner.read(b)
        }
    }
    impl Seek for SeekFault {
        fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
            if self.fail.load(Ordering::Relaxed) {
                Err(io::Error::other("injected catalogue seek fault"))
            } else {
                self.inner.seek(p)
            }
        }
    }
    let bytes = include_bytes!("fixtures/metadata-late.mkv").to_vec();
    let fail = Arc::new(AtomicBool::new(false));
    let reader = SeekFault {
        inner: Cursor::new(bytes),
        fail: Arc::clone(&fail),
    };
    let mut d = BlockingReader::open(reader.into(), Limits::default()).unwrap();
    let docs = d.metadata_documents().len();
    assert_eq!(docs, 4);
    let retained = d.metadata_retained_bytes();
    let owned: Vec<_> = d
        .metadata_documents()
        .iter()
        .flat_map(triergon_matroska::metadata::SharedDocument::attachments)
        .collect();
    assert_eq!(owned.len(), 1);
    while d.next_packet(&AtomicBool::new(false)).unwrap().is_some() {}
    assert_eq!(d.metadata_documents().len(), docs);
    assert_eq!(d.metadata_retained_bytes(), retained);
    for target in [0, 80_000_000, 40_000_000, 0] {
        d.seek_for_playback(0, target, &AtomicBool::new(false))
            .unwrap();
        while d.next_packet(&AtomicBool::new(false)).unwrap().is_some() {}
        assert_eq!(d.metadata_documents().len(), docs);
        assert_eq!(d.metadata_retained_bytes(), retained);
    }
    fail.store(true, Ordering::Relaxed);
    assert!(matches!(
        d.seek_for_playback(0, 0, &AtomicBool::new(false)),
        Err(Error::Io(_))
    ));
    assert!(matches!(
        d.next_packet(&AtomicBool::new(false)),
        Err(Error::Invalid(_))
    ));
    fail.store(false, Ordering::Relaxed);
    d.seek_for_playback(0, 0, &AtomicBool::new(false)).unwrap();
    assert!(d.next_packet(&AtomicBool::new(false)).unwrap().is_some());
    assert_eq!(d.metadata_documents().len(), docs);
    drop(d);
    assert_eq!(owned[0].data().unwrap(), b"font-data");
}

fn packets_equal(a: &Packet, b: &Packet) {
    assert_eq!(
        (
            a.track,
            a.pts_ns,
            a.duration_ns,
            a.keyframe,
            a.discard_padding_ns
        ),
        (
            b.track,
            b.pts_ns,
            b.duration_ns,
            b.keyframe,
            b.discard_padding_ns
        )
    );
    assert_eq!(a.data.as_ref(), b.data.as_ref());
    let a = a.timing.source().unwrap();
    let b = b.timing.source().unwrap();
    assert_eq!(
        a.pts.map(|t| (t.numerator(), t.denominator())),
        b.pts.map(|t| (t.numerator(), t.denominator()))
    );
}
#[test]
fn sequential_short_reads_restore_private_and_laced_packets_without_a_second_parser() {
    let extra = [
        element(0x63a2, &ABC),
        element(0x536e, "épisode".as_bytes()),
        element(0x22b59d, b"fr-CA"),
        element(
            0x6d80,
            &[content_encoding(1, 0, &[]), content_encoding(0, 3, b"P")].concat(),
        ),
    ]
    .concat();
    let block = abc_laces(false);
    let raw = mkv(&[
        element(0x1654ae6b, &track(1, 1, &extra)),
        element(0x1f43b675, &[uint(0xe7, 2), element(0xa3, &block)].concat()),
    ]
    .concat());
    struct Short(Cursor<Vec<u8>>);
    impl Read for Short {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let len = out.len().min(1);
            self.0.read(&mut out[..len])
        }
    }
    let mut old = BlockingReader::open(
        BlockingSource::stream(Cursor::new(raw.clone())),
        Limits::default(),
    )
    .unwrap();
    let mut new = BlockingReader::open(
        BlockingSource::stream(Short(Cursor::new(raw))),
        Limits::default(),
    )
    .unwrap();
    let a = &old.tracks()[0];
    let b = &new.tracks()[0];
    assert_eq!(a.source_metadata.as_ref(), b.source_metadata.as_ref());
    assert_eq!(a.codec_private.as_ref(), b.codec_private.as_ref());
    assert_eq!(b.codec_private.as_ref(), b"Pabc");
    assert_eq!(a.name.as_str(), b.name.as_str());
    assert_eq!(a.effective_language(), b.effective_language());
    let cancel = AtomicBool::new(false);
    loop {
        match (
            old.next_packet(&cancel).unwrap(),
            new.next_packet(&cancel).unwrap(),
        ) {
            (Some(a), Some(b)) => packets_equal(&a, &b),
            (None, None) => break,
            _ => panic!("packet count differs"),
        }
    }
}

#[test]
fn seekable_adapter_resolves_late_chapters_and_replays_preroll_packets() {
    let target = |id: u32, position| {
        element(
            0x4dbb,
            &[element(0x53ab, &id.to_be_bytes()), uint(0x53ac, position)].concat(),
        )
    };
    let make_head = |cues, chapters| {
        element(
            0x114d9b74,
            &[target(0x1c53bb6b, cues), target(0x1043a770, chapters)].concat(),
        )
    };
    let placeholder = make_head(0, 0);
    let tracks = element(
        0x1654ae6b,
        &[track(1, 1, &[]), track(2, 2, &uint(0x56bb, 32_000_000))].concat(),
    );
    let first = element(
        0x1f43b675,
        &[
            uint(0xe7, 5),
            element(0xa3, &[0x82, 0, 0, 0x80, b'A']),
            element(0xa3, &[0x81, 0, 0, 0x80, b'V']),
        ]
        .concat(),
    );
    let second = element(
        0x1f43b675,
        &[uint(0xe7, 100), element(0xa3, &[0x81, 0, 0, 0x80, b'E'])].concat(),
    );
    let cue = |ticks, position| {
        element(
            0xbb,
            &[
                uint(0xb3, ticks),
                element(0xb7, &[uint(0xf7, 1), uint(0xf1, position)].concat()),
            ]
            .concat(),
        )
    };
    let first_position = placeholder.len() + tracks.len();
    let cues = element(
        0x1c53bb6b,
        &[
            cue(5, first_position as u64),
            cue(100, (first_position + first.len()) as u64),
        ]
        .concat(),
    );
    let chapters = element(
        0x1043a770,
        &element(
            0x45b9,
            &element(
                0xb6,
                &[
                    uint(0x73c4, 1),
                    uint(0x91, 0),
                    element(0x80, &element(0x85, "épisode".as_bytes())),
                ]
                .concat(),
            ),
        ),
    );
    let cues_position = first_position + first.len() + second.len();
    let head = make_head(cues_position as u64, (cues_position + cues.len()) as u64);
    assert_eq!(head.len(), placeholder.len());
    let raw = mkv(&[head, tracks, first, second, cues, chapters].concat());
    let mut reader = BlockingReader::open(Cursor::new(raw).into(), Limits::default()).unwrap();
    {
        let mut documents = reader.opaque_metadata();
        let (id, bytes) = documents.next().unwrap();
        assert_eq!(id, 0x1043a770);
        assert!(
            bytes
                .windows("épisode".len())
                .any(|name| name == "épisode".as_bytes())
        );
        assert!(documents.next().is_none());
    }
    let cancel = AtomicBool::new(false);
    let receipt = reader.seek_for_playback(0, 90_000_000, &cancel).unwrap();
    assert_eq!(
        (
            receipt.requested_ns,
            receipt.actual_ns,
            receipt.discard_until_ns,
            receipt.preroll_ns,
        ),
        (90_000_000, 5_000_000, 90_000_000, 32_000_000)
    );
    assert!(receipt.used_index && receipt.replays_from_start);
    for (track, pts, data) in [
        (1, 5_000_000, b"A"),
        (0, 5_000_000, b"V"),
        (0, 100_000_000, b"E"),
    ] {
        let packet = reader.next_packet(&cancel).unwrap().unwrap();
        assert_eq!(
            (packet.track, packet.pts_ns, packet.data.as_ref()),
            (track, Some(pts), data.as_slice())
        );
    }
    assert!(reader.next_packet(&cancel).unwrap().is_none());
}

#[test]
fn retaining_only_an_existing_static_codec_id_does_not_retain_the_tracks_allocation() {
    use triergon_core::Budget;
    let entry = element(
        0xae,
        &[
            uint(0xd7, 1),
            uint(0x73c5, 1),
            uint(0x83, 2),
            element(0x86, b"A_AAC"),
        ]
        .concat(),
    );
    let raw = mkv(&[element(0x1654ae6b, &entry), element(0x1f43b675, &[])].concat());
    let pool = Budget::new(128 * 1024).unwrap();
    let baseline = pool.used();
    let reader = BlockingReader::open_in(
        BlockingSource::stream(Cursor::new(raw)),
        Limits::default(),
        &pool,
    )
    .unwrap();
    let codec = reader.tracks()[0].codec.clone();
    drop(reader);
    assert_eq!(codec.as_str(), "A_AAC");
    assert_eq!(
        pool.used(),
        baseline,
        "the qualified source interns this exact codec literal"
    );
}

fn three_blocks() -> Vec<u8> {
    let tracks = element(
        0x1654ae6b,
        &element(
            0xae,
            &[
                element(0xd7, &[1]),
                element(0x73c5, &[1]),
                element(0x83, &[1]),
                element(0x86, b"V_AUTHORED/OPAQUE"),
            ]
            .concat(),
        ),
    );
    let mut body = element(0xe7, &[0]);
    for tick in 0..3 {
        body.extend(element(0xa3, &[0x81, 0, tick, 0x80, b'x', b'y']));
    }
    mkv(&[tracks, element(0x1f43b675, &body)].concat())
}

type Calls = Rc<RefCell<Vec<(u64, usize)>>>;

struct Recorded {
    cursor: Cursor<Vec<u8>>,
    calls: Calls,
}

impl Read for Recorded {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.calls
            .borrow_mut()
            .push((self.cursor.position(), output.len()));
        self.cursor.read(output)
    }
}

#[test]
fn header_refill_default_matches_canonical_io_packets_and_output_capacity() {
    let raw = three_blocks();
    let canonical_pool = Budget::new(4 * 1024 * 1024).unwrap();
    let mut canonical = Reader::new(
        &canonical_pool,
        SourceId(2106),
        SourceCapabilities {
            length: None,
            random_access: false,
        },
        Limits::default(),
        8192,
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    let (mut expected_calls, mut canonical_packets) = (Vec::new(), Vec::new());
    let mut finished = false;
    for _ in 0..100_000 {
        match canonical.step(&mut WorkBudget::new(8192), &cancel).unwrap() {
            Step::NeedInput(request) => {
                let maximum = request.maximum.min(8192);
                expected_calls.push((request.offset, maximum.max(1)));
                let at = request.offset as usize;
                if at == raw.len() {
                    canonical.finish(request.source, request.token).unwrap();
                } else {
                    let end = (at + maximum).min(raw.len());
                    assert!(end > at);
                    let bytes = Bytes::copy_from_slice(&canonical_pool, &raw[at..end]).unwrap();
                    canonical
                        .provide(
                            &InputWindow::new(request.source, request.token, request.offset, bytes)
                                .unwrap(),
                        )
                        .unwrap();
                }
            }
            Step::Ready(Event::Packet(packet)) => canonical_packets.push(packet),
            Step::Ready(_) | Step::Yield => (),
            Step::End(_) => {
                finished = true;
                break;
            }
            other @ Step::Backpressure(_) => {
                panic!("canonical complete source: {other:?}")
            }
        }
    }
    assert!(finished);
    let calls = Rc::new(RefCell::new(Vec::new()));
    let mut blocking = BlockingReader::open(
        BlockingSource::stream(Recorded {
            cursor: Cursor::new(raw),
            calls: calls.clone(),
        }),
        Limits::default(),
    )
    .unwrap();
    let mut packets = Vec::new();
    while let Some(packet) = blocking.next_typed_packet(&cancel).unwrap() {
        packets.push(packet);
    }
    assert_eq!(packets.len(), 3);
    assert_eq!(canonical_packets.len(), 3);
    for (at, (a, b)) in packets.iter().zip(&canonical_packets).enumerate() {
        assert_eq!(a.packet.data.as_ref(), b.packet.data.as_ref());
        assert_eq!(a.packet.data.as_ref(), b"xy");
        assert_eq!(a.packet.pts_ns, Some(at as i64 * 1_000_000));
        assert_eq!(
            (a.packet.pts_ns, a.packet.duration_ns, a.packet.keyframe),
            (b.packet.pts_ns, b.packet.duration_ns, b.packet.keyframe)
        );
        assert_eq!(
            a.packet.data.retained_capacity(),
            b.packet.data.retained_capacity()
        );
        assert!(
            a.packet.data.retained_capacity() <= 6,
            "tiny output must not retain hidden 1KiB input capacity"
        );
        assert_eq!(a.configuration.revision(), b.configuration.revision());
    }
    assert_eq!(
        *calls.borrow(),
        expected_calls,
        "blocking Read never widens a canonical engine hint"
    );
    assert_eq!(calls.borrow()[0].1, 4096);
    assert!(calls.borrow().iter().all(|(_, size)| *size <= 4096));
    let pool = blocking.budget().clone();
    let live = pool.used();
    drop(blocking);
    assert!(pool.used() <= live);
    assert_eq!(packets[0].packet.data.as_ref(), b"xy");
    drop(packets);
    assert_eq!(pool.used(), Budget::control_storage_bytes());
}

#[test]
fn ordinary_default_header_refill_is_real_io_and_complete_output() {
    let tracks = element(
        0x1654ae6b,
        &element(
            0xae,
            &[
                element(0xd7, &[1]),
                element(0x73c5, &[1]),
                element(0x83, &[1]),
                element(0x86, b"V_AUTHORED/OPAQUE"),
            ]
            .concat(),
        ),
    );
    let raw = mkv(&[
        tracks,
        element(
            0x1f43b675,
            &[
                element(0xe7, &[0]),
                element(0xa3, &[0x81, 0, 0, 0x80, b'x', b'y']),
            ]
            .concat(),
        ),
    ]
    .concat());
    struct Recorded {
        inner: Cursor<Vec<u8>>,
        calls: Rc<RefCell<Vec<usize>>>,
    }
    impl Read for Recorded {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            self.calls.borrow_mut().push(output.len());
            self.inner.read(output)
        }
    }
    let calls = Rc::new(RefCell::new(Vec::new()));
    let mut reader = BlockingReader::open(
        BlockingSource::stream(Recorded {
            inner: Cursor::new(raw),
            calls: calls.clone(),
        }),
        Limits::default(),
    )
    .unwrap();
    let packet = reader
        .next_packet(&AtomicBool::new(false))
        .unwrap()
        .unwrap();
    assert_eq!(packet.data.as_ref(), b"xy");
    assert!(packet.data.retained_capacity() <= 6);
    assert!(
        reader
            .next_packet(&AtomicBool::new(false))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        calls.borrow()[0],
        4096,
        "actual default supply must use the explicit bounded header policy"
    );
}

#[test]
fn performance_blocking_supply_preserves_canonical_exact_read_requests() {
    let raw = catalogue_file();
    let pool = Budget::new(4 * 1024 * 1024).unwrap();
    let mut canonical = Reader::new(
        &pool,
        SourceId(701),
        SourceCapabilities {
            length: None,
            random_access: false,
        },
        Limits::default(),
        8192,
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    let mut expected = Vec::new();
    let mut canonical_packets = 0;
    let mut finished = false;
    for _ in 0..100_000 {
        match canonical.step(&mut WorkBudget::new(8192), &cancel).unwrap() {
            Step::NeedInput(request) => {
                let maximum = request.maximum.min(8192);
                expected.push((request.offset, maximum.max(1)));
                let at = request.offset as usize;
                if at == raw.len() {
                    canonical.finish(request.source, request.token).unwrap();
                } else {
                    let end = (at + maximum).min(raw.len());
                    let bytes = Bytes::copy_from_slice(&pool, &raw[at..end]).unwrap();
                    canonical
                        .provide(
                            &InputWindow::new(request.source, request.token, request.offset, bytes)
                                .unwrap(),
                        )
                        .unwrap();
                }
            }
            Step::Ready(Event::Packet(_)) => canonical_packets += 1,
            Step::Ready(_) | Step::Yield => (),
            Step::End(_) => {
                finished = true;
                break;
            }
            other @ Step::Backpressure(_) => panic!("canonical supply: {other:?}"),
        }
    }
    assert!(finished);
    let reads = Rc::new(RefCell::new(Vec::new()));
    let source = Recorded {
        cursor: Cursor::new(raw),
        calls: reads.clone(),
    };
    let mut blocking =
        BlockingReader::open(BlockingSource::stream(source), Limits::default()).unwrap();
    let mut packets = 0;
    while blocking.next_packet(&cancel).unwrap().is_some() {
        packets += 1;
    }
    assert_eq!(packets, canonical_packets);
    assert_eq!(
        *reads.borrow(),
        expected,
        "do not widen hints/read buffers or move I/O across a source boundary"
    );
}
