use super::{
    AccessUnit, AudioEofPolicy, CodecId, Drive, Error, Event, MediaKind, PID, PROGRAM, PacketInfo,
    ReaderEvent, ReaderLimits, Time, TrackInfo, Transport, audio_eof_limits,
};
use triergon_mpegts::compat::dts::UnlabelledCore;
use triergon_mpegts::compat::pes::PcrPolicy;
use triergon_mpegts::reader::ObservationKind;
use triergon_mpegts::reader::SourceEventView;
use triergon_mpegts::stream::TraceEvent;

// EN 300 468 G.2, corresponding to a 48 kHz, 512-sample mono core.
const DESCRIPTOR: &[u8] = &[0x7b, 5, 0xd2, 0x87, 0x83, 0xfe, 0x00];
const BYTES: &[u8] = include_bytes!("../../../../../harness/fixtures/mpegts/dts-core-mono.dts");
const FRAME: usize = 512;

#[test]
fn caller_can_select_unlabelled_dts_core_without_changing_pmt_evidence() {
    let mut ts = Transport::new();
    ts.tables(&[(0x06, PID, &[])], 0);
    ts.pes(PID, 0xbd, &BYTES[..7], Some(90_000), None);
    ts.pes(PID, 0xbd, &BYTES[7..2 * FRAME], None, None);
    for selection in [
        None,
        Some(UnlabelledCore {
            program: PROGRAM + 1,
            pid: PID,
        }),
        Some(UnlabelledCore {
            program: PROGRAM,
            pid: PID + 1,
        }),
        Some(UnlabelledCore {
            program: PROGRAM,
            pid: PID,
        }),
    ] {
        let mut drive = Drive::new(
            &ts.bytes,
            ReaderLimits {
                unlabelled_dts_core: selection,
                ..audio_eof_limits()
            },
            7,
            1,
        );
        let mut count = 0;
        let mut unsupported = false;
        while let Some(event) = drive.next().unwrap() {
            match event {
                Event::Packet(packet) => {
                    assert!(matches!(packet.access_unit(), AccessUnit::Dts(_)));
                    let track = packet.track_info();
                    assert_eq!(track.codec(), CodecId::Dts);
                    assert_eq!(track.kind(), MediaKind::Audio);
                    assert_eq!(track.codec_tag(), &[0x06]);
                    assert!(track.stream().codec().is_none());
                    assert_eq!(packet.payload(), &BYTES[count * FRAME..(count + 1) * FRAME]);
                    assert_eq!(packet.duration(), Some(960));
                    if count == 0 {
                        assert_eq!(packet.pts(), Some(90_000));
                        assert_eq!(packet.sources().len(), 2);
                    }
                    count += 1;
                }
                Event::Other(ReaderEvent::Unsupported { .. }) => unsupported = true,
                _ => (),
            }
        }
        let selected = selection
            == Some(UnlabelledCore {
                program: PROGRAM,
                pid: PID,
            });
        assert_eq!(count, if selected { 2 } else { 0 });
        assert_eq!(unsupported, !selected);
    }
}

#[test]
fn unlabelled_dts_core_requires_private_stream_one() {
    let mut ts = Transport::new();
    ts.tables(&[(0x06, PID, &[])], 0);
    ts.pes(PID, 0xc0, &BYTES[..FRAME], Some(90_000), None);
    let mut drive = Drive::new(
        &ts.bytes,
        ReaderLimits {
            unlabelled_dts_core: Some(UnlabelledCore {
                program: PROGRAM,
                pid: PID,
            }),
            ..audio_eof_limits()
        },
        7,
        1,
    );
    loop {
        match drive.next() {
            Ok(Some(Event::Other(_))) => (),
            Err(Error::Invalid(_)) => break,
            _ => panic!("DTS must use private_stream_1"),
        }
    }
}

#[test]
fn compatibility_retains_reserved_pcr_bits_and_rejects_an_invalid_extension() {
    let mut ts = Transport::new();
    ts.tables(&[(0x06, PID, DESCRIPTOR)], 0);
    let offset = ts.bytes.len();
    ts.pcr(80_000, false);
    ts.bytes[offset + 10] &= !0x7e;
    ts.pes(PID, 0xbd, &BYTES[..FRAME], Some(90_000), None);
    let mut invalid = ts.bytes.clone();
    invalid[offset + 10] |= 1;
    invalid[offset + 11] = 44;

    for (bytes, policy, accepted) in [
        (ts.bytes.as_slice(), PcrPolicy::Strict, false),
        (ts.bytes.as_slice(), PcrPolicy::IgnoreReservedBits, true),
        (invalid.as_slice(), PcrPolicy::IgnoreReservedBits, false),
    ] {
        let mut reader = Drive::new(
            bytes,
            ReaderLimits {
                pcr_policy: policy,
                ..audio_eof_limits()
            },
            7,
            1,
        );
        let mut seen_clock = false;
        let mut seen_fault = false;
        let mut seen_frame = false;
        while let Some(event) = reader.next().unwrap() {
            match event {
                Event::Other(ReaderEvent::Transport(packet))
                    if packet.source_offset == offset as u64 =>
                {
                    let field = packet.adaptation.unwrap();
                    assert_eq!(field.pcr_reserved_bits(), Some(0));
                    let clock = field.pcr.unwrap();
                    assert_eq!((clock.base, clock.extension), (80_000, 0));
                    seen_clock = true;
                }
                Event::Other(ReaderEvent::Source(source)) => {
                    if let SourceEventView::Other(TraceEvent::Diagnostic(fault)) = source.event() {
                        assert_eq!(fault.error, Error::Invalid("PCR reserved bits/extension"));
                        seen_fault = true;
                        break;
                    }
                }
                Event::Packet(packet) => {
                    assert_eq!(packet.payload(), &BYTES[..FRAME]);
                    seen_frame = true;
                }
                _ => (),
            }
        }
        assert_eq!(seen_fault, !accepted);
        assert_eq!(seen_clock, accepted);
        assert_eq!(seen_frame, accepted);
    }
}

#[test]
fn frames_core_across_pes_and_preserves_source_clocks() {
    let mut ts = Transport::new();
    ts.tables(&[(0x06, PID, DESCRIPTOR)], 0);
    ts.pes(PID, 0xbd, &BYTES[..7], Some(90_000), None);
    ts.pes(PID, 0xbd, &BYTES[7..3 * FRAME], Some(90_960), Some(90_100));
    let mut drive = Drive::new(&ts.bytes, audio_eof_limits(), 7, 1);
    let mut count = 0;
    while let Some(event) = drive.next().unwrap() {
        let Event::Packet(packet) = event else {
            assert!(!matches!(
                event,
                Event::Other(ReaderEvent::Unsupported { .. })
            ));
            continue;
        };
        let AccessUnit::Dts(frame) = packet.access_unit() else {
            panic!("expected a DTS core frame");
        };
        let start = count * FRAME;
        let end = start + FRAME;
        assert_eq!(packet.track_info().codec(), CodecId::Dts);
        assert_eq!(packet.track_info().kind(), MediaKind::Audio);
        assert_eq!(frame.elementary_range(), start as u64..end as u64);
        assert_eq!(packet.payload(), &BYTES[start..end]);
        assert_eq!(frame.sample_span(), Time::new(512, 48_000).unwrap());
        assert_eq!(packet.duration(), Some(960));
        match count {
            0 => {
                assert_eq!((packet.pts(), packet.dts()), (Some(90_000), None));
                assert_eq!(packet.sources().len(), 2);
                assert_eq!(packet.sources()[0].payload_range, 0..7);
                assert_eq!(packet.sources()[1].payload_range, 0..FRAME - 7);
            }
            1 => assert_eq!((packet.pts(), packet.dts()), (Some(90_960), Some(90_100))),
            _ => assert_eq!((packet.pts(), packet.dts()), (None, None)),
        }
        count += 1;
    }
    assert_eq!(count, 3);
}

#[test]
fn requires_dvb_signalling_and_a_complete_core_frame() {
    for (descriptors, limits) in [
        (DESCRIPTOR, ReaderLimits::default()),
        (&[0x7b, 4, 0, 0, 0, 0], audio_eof_limits()),
    ] {
        let mut ts = Transport::new();
        ts.tables(&[(0x06, PID, descriptors)], 0);
        ts.pes(PID, 0xbd, &BYTES[..FRAME], Some(90_000), None);
        let mut drive = Drive::new(&ts.bytes, limits, 188, 4096);
        let mut unsupported = false;
        while let Some(event) = drive.next().unwrap() {
            assert!(!matches!(event, Event::Packet(_)));
            unsupported |= matches!(event, Event::Other(ReaderEvent::Unsupported { .. }));
        }
        assert!(unsupported);
    }
    let mut ts = Transport::new();
    ts.tables(&[(0x06, PID, DESCRIPTOR)], 0);
    ts.pes(PID, 0xbd, &BYTES[..FRAME - 1], Some(90_000), None);
    let mut drive = Drive::new(&ts.bytes, audio_eof_limits(), 188, 4096);
    loop {
        match drive.next() {
            Ok(Some(Event::Other(_))) => (),
            Err(Error::Truncated) => break,
            _ => panic!("an incomplete core frame must return a truncation error"),
        }
    }
}

#[test]
fn hd_descriptor_does_not_enable_the_core_only_lane() {
    // EN 300 468 V1.18.1 G.3: DTS-HD descriptor, core present, one
    // mono/48-kHz/16-bit asset, construction 1, fixed 384 kbit/s.
    let hd = &[0x7f, 8, 0x0e, 0x87, 5, 1, 0x63, 0x08, 0x06, 0x03];
    let mut ts = Transport::new();
    ts.tables(&[(0x06, PID, hd)], 0);
    ts.pes(PID, 0xbd, &BYTES[..FRAME], Some(90_000), None);
    let mut drive = Drive::new(&ts.bytes, audio_eof_limits(), 7, 1);
    let mut unsupported = false;
    while let Some(event) = drive.next().unwrap() {
        assert!(!matches!(event, Event::Packet(_)));
        unsupported |= matches!(event, Event::Other(ReaderEvent::Unsupported { .. }));
    }
    assert!(unsupported);
}

#[test]
fn core_signalling_does_not_discard_an_extension_frame() {
    let mut extension = [0; FRAME];
    extension[..9].copy_from_slice(&[0x64, 0x58, 0x20, 0x25, 0xa5, 0x03, 0xe0, 0x3f, 0xe0]);
    let mut ts = Transport::new();
    ts.tables(&[(0x06, PID, DESCRIPTOR)], 0);
    ts.pes(PID, 0xbd, &BYTES[..FRAME], Some(90_000), None);
    ts.pes(PID, 0xbd, &extension, None, None);
    let mut drive = Drive::new(&ts.bytes, audio_eof_limits(), 7, 1);
    let mut frames = 0;
    loop {
        match drive.next() {
            Ok(Some(Event::Packet(packet))) => {
                assert_eq!(packet.payload(), &BYTES[..FRAME]);
                assert_eq!((packet.pts(), packet.dts()), (Some(90_000), None));
                frames += 1;
            }
            Ok(Some(_)) => (),
            Err(Error::Unsupported("DTS extension-substream input")) => break,
            _ => panic!("core-only framing must refuse an extension substream"),
        }
    }
    assert_eq!(frames, 1);
}

fn dts_hd_extension() -> [u8; 16] {
    // A short size prefix for extension 0. The declared 12-byte header is
    // followed by four opaque asset bytes.
    let mut extension = [0; 16];
    extension[..9].copy_from_slice(&[0x64, 0x58, 0x20, 0x25, 0xa5, 0x01, 0x60, 0x01, 0xe0]);
    seal_extension(&mut extension);
    extension[12..].copy_from_slice(&[0xab, 0xcd, 0x12, 0x34]);
    extension
}

fn seal_extension(extension: &mut [u8; 16]) {
    let mut crc = u16::MAX;
    for &byte in &extension[5..10] {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    extension[10..12].copy_from_slice(&crc.to_be_bytes());
}

#[test]
fn aligned_dts_hd_keeps_the_complete_unit_and_original_core() {
    let hd = &[
        0x7f, 14, 0x0e, 0xc0, 5, 1, 0x60, 0x08, 0, 0, 5, 1, 0x60, 0x48, 0, 0,
    ];
    for corrupt in [false, true] {
        let mut extension = dts_hd_extension();
        if corrupt {
            extension[9] ^= 1;
        }
        let payload = [&BYTES[..FRAME], &extension].concat();
        let mut ts = Transport::new();
        ts.tables(&[(0x06, PID, hd)], 0);
        let pes_at = ts.bytes.len() + 4;
        ts.pes(PID, 0xbd, &payload, Some(90_000), Some(89_900));
        assert!(ts.bytes[pes_at..].starts_with(&[0, 0, 1, 0xbd]));
        ts.bytes[pes_at + 6] |= 4;
        for (chunk, grant) in [(7, 1), (4096, 8192)] {
            let mut drive = Drive::new(&ts.bytes, audio_eof_limits(), chunk, grant);
            loop {
                match drive.next() {
                    Ok(Some(Event::Packet(packet))) => {
                        assert!(!corrupt);
                        let AccessUnit::Dts(frame) = packet.access_unit() else {
                            panic!("expected a DTS-HD access unit");
                        };
                        assert_eq!(packet.track_info().codec(), CodecId::Dts);
                        assert_eq!(packet.payload(), payload);
                        assert_eq!(frame.core_bytes(), &BYTES[..FRAME]);
                        assert_eq!(packet.pts(), Some(90_000));
                        assert_eq!(packet.dts(), Some(89_900));
                        assert_eq!(packet.duration(), Some(960));
                        assert_eq!(packet.sources()[0].payload_range, 0..payload.len());
                        break;
                    }
                    Ok(Some(Event::Other(_))) => (),
                    Err(Error::Invalid("DTS-HD extension header CRC")) if corrupt => break,
                    other => panic!("unexpected DTS-HD result {other:?}"),
                }
            }
        }
    }
}

#[test]
fn extension_only_dts_hd_splits_one_pes_and_uses_static_timing() {
    let descriptor = &[0x7f, 8, 0x0e, 0x40, 5, 1, 0x60, 0x48, 0, 0];
    let inherited = dts_hd_extension();
    let mut static_fields = inherited;
    static_fields[8] |= 0x18; // Static fields with a 48 kHz reference clock.
    seal_extension(&mut static_fields);
    let mut ts = Transport::new();
    ts.tables(&[(0x06, PID, descriptor)], 0);
    for (payload, pts) in [
        ([static_fields, inherited].concat(), 90_000),
        (inherited.to_vec(), 91_920),
    ] {
        let start = ts.bytes.len();
        ts.pes(PID, 0xbd, &payload, Some(pts), None);
        let at = ts.bytes[start..start + 188]
            .windows(4)
            .position(|prefix| prefix == [0, 0, 1, 0xbd])
            .expect("test PES start");
        ts.bytes[start + at + 6] |= 4;
    }
    for (chunk, grant) in [(7, 1), (4096, 8192)] {
        let mut drive = Drive::new(&ts.bytes, audio_eof_limits(), chunk, grant);
        let mut index = 0;
        while let Some(event) = drive.next().unwrap() {
            let Event::Packet(packet) = event else {
                continue;
            };
            let AccessUnit::DtsExtension(frame) = packet.access_unit() else {
                panic!("expected an extension-only DTS-HD access unit");
            };
            assert_eq!(packet.track_info().codec(), CodecId::Dts);
            assert_eq!(packet.pts(), [Some(90_000), None, Some(91_920)][index]);
            assert_eq!(packet.duration(), Some(960));
            assert_eq!(
                packet.payload(),
                [static_fields, inherited, inherited][index]
            );
            assert_eq!(
                frame.elementary_range(),
                index as u64 * 16..index as u64 * 16 + 16
            );
            assert_eq!(
                packet.sources()[0].payload_range,
                if index == 1 { 16..32 } else { 0..16 }
            );
            index += 1;
        }
        assert_eq!(index, 3);
    }
}

#[test]
fn short_dts_hd_extension_keeps_truncation_and_original_bytes() {
    let hd = &[
        0x7f, 14, 0x0e, 0xc0, 5, 1, 0x60, 0x08, 0, 0, 5, 1, 0x60, 0x48, 0, 0,
    ];
    let extension = dts_hd_extension();
    let payload = [&BYTES[..FRAME], &extension[..15]].concat();
    let mut ts = Transport::new();
    ts.tables(&[(0x06, PID, hd)], 0);
    let pes_at = ts.bytes.len() + 4;
    ts.pes(PID, 0xbd, &payload, Some(90_000), Some(89_900));
    ts.bytes[pes_at + 6] |= 4;
    for report in [false, true] {
        let settings = ReaderLimits {
            audio_eof_policy: if report {
                AudioEofPolicy::ReportIncomplete
            } else {
                AudioEofPolicy::RejectIncomplete
            },
            ..audio_eof_limits()
        };
        let mut drive = Drive::new(&ts.bytes, settings, 7, 1);
        let mut fragment = false;
        loop {
            match drive.next() {
                Ok(Some(Event::Other(ReaderEvent::FramedObservation {
                    kind: ObservationKind::IncompleteAudio,
                    source: packet,
                }))) => {
                    assert!(report && !fragment);
                    assert_eq!(packet.payload(), payload);
                    assert_eq!(packet.pts(), Some(90_000));
                    assert_eq!(packet.sources()[0].payload_range, 0..payload.len());
                    fragment = true;
                }
                Ok(Some(Event::Other(_))) => (),
                Ok(None) if report && fragment => break,
                Err(Error::Truncated) if !report => break,
                result => panic!("unexpected short extension result {result:?}"),
            }
        }
    }
}

fn probe_limits() -> ReaderLimits {
    ReaderLimits {
        probe_unlabelled_dts_core: true,
        ..ReaderLimits::default()
    }
}

#[test]
fn automatic_core_probe_requires_two_envelopes_and_keeps_source_facts() {
    for (chunk, work) in [(7, 1), (4096, 8192)] {
        let mut ts = Transport::new();
        ts.tables(&[(0x06, PID, &[])], 0);
        ts.pes(PID, 0xbd, &BYTES[..2 * FRAME], Some(90_000), Some(89_000));
        let mut drive = Drive::new(&ts.bytes, probe_limits(), chunk, work);
        let mut count = 0;
        let mut source_pes = false;
        while let Some(event) = drive.next().unwrap() {
            match event {
                Event::Other(ReaderEvent::Source(source)) => {
                    if let SourceEventView::Pes(pes) = source.event() {
                        assert_eq!(pes.header.pts_raw33, Some(90_000));
                        assert_eq!(pes.header.dts_raw33, Some(89_000));
                        assert_eq!(pes.payload_len, 2 * FRAME);
                        source_pes = true;
                    }
                }
                Event::Packet(packet) => {
                    assert!(source_pes);
                    assert_eq!(packet.payload(), &BYTES[count * FRAME..(count + 1) * FRAME]);
                    assert_eq!(packet.track_info().codec(), CodecId::Dts);
                    assert_eq!(drive.reader.tracks()[0].codec(), CodecId::Dts);
                    assert!(packet.track_info().stream().codec().is_none());
                    assert!(packet.track_info().stream().descriptor_bytes.is_empty());
                    assert_eq!(packet.track_info().codec_tag(), &[0x06]);
                    assert_eq!(packet.pts(), (count == 0).then_some(90_000));
                    assert_eq!(packet.dts(), (count == 0).then_some(89_000));
                    count += 1;
                }
                Event::Other(ReaderEvent::Unsupported { .. }) => {
                    panic!("the first PES proves DTS before publishing an unsupported track")
                }
                _ => (),
            }
        }
        assert_eq!(count, 2);
    }
}

#[test]
fn automatic_core_probe_refuses_false_positives_and_ambiguous_routes() {
    let valid = &BYTES[..2 * FRAME];
    let mut damaged = valid.to_vec();
    damaged[FRAME] ^= 1;
    let mut prefixed = vec![0];
    prefixed.extend_from_slice(valid);
    for (payload, descriptors, stream_id, ambiguous) in [
        (&valid[..4], &[][..], 0xbd, false),
        (&valid[..FRAME], &[], 0xbd, false),
        (&valid[..2 * FRAME - 1], &[], 0xbd, false),
        (damaged.as_slice(), &[], 0xbd, false),
        (prefixed.as_slice(), &[], 0xbd, false),
        (valid, &[], 0xc0, false),
        (valid, &[0x05, 4, b'A', b'C', b'-', b'3'], 0xbd, false),
        (valid, &[], 0xbd, true),
    ] {
        let mut ts = Transport::new();
        let mut streams = vec![(0x06, PID, descriptors)];
        if ambiguous {
            streams.push((0x06, PID + 1, &[]));
        }
        ts.tables(&streams, 0);
        ts.pes(PID, stream_id, payload, Some(90_000), None);
        // A later valid PES cannot rescue a failed initial probe.
        ts.pes(PID, 0xbd, valid, None, None);
        let mut drive = Drive::new(&ts.bytes, probe_limits(), 7, 1);
        let mut source_pes = 0;
        let mut failed_probe = false;
        while let Some(event) = drive.next().unwrap() {
            match event {
                Event::Packet(_) => panic!("an unsupported stream has no access units"),
                Event::Other(ReaderEvent::Source(source))
                    if matches!(source.event(), SourceEventView::Pes(_)) =>
                {
                    source_pes += 1;
                }
                Event::Other(ReaderEvent::Unsupported {
                    error: Error::Unsupported("MPEG-TS private PES does not prove DTS core"),
                    ..
                }) => {
                    assert_eq!(source_pes, 1);
                    assert!(!failed_probe);
                    failed_probe = true;
                }
                _ => (),
            }
        }
        assert_eq!(failed_probe, descriptors.is_empty() && !ambiguous);
    }
}

#[test]
fn automatic_core_probe_does_not_keep_identity_after_a_map_change() {
    let mut ts = Transport::new();
    ts.tables(&[(0x06, PID, &[])], 0);
    ts.pes(PID, 0xbd, &BYTES[..2 * FRAME], Some(90_000), None);
    ts.tables(&[(0x06, PID, &[0x05, 4, b'A', b'C', b'-', b'3'])], 1);
    ts.pes(PID, 0xbd, &BYTES[..2 * FRAME], Some(91_920), None);
    let mut drive = Drive::new(&ts.bytes, probe_limits(), 7, 1);
    let mut count = 0;
    while let Some(event) = drive.next().unwrap() {
        if matches!(event, Event::Packet(_)) {
            count += 1;
        }
    }
    assert_eq!(count, 2);
}

#[test]
#[ignore = "requires SHA-pinned FATE dts/dts.ts via TRIERGON_DTS_TS"]
fn automatic_core_probe_fate_matches_explicit_selection() {
    let path = std::env::var("TRIERGON_DTS_TS").expect("TRIERGON_DTS_TS");
    assert_eq!(
        crate::sha256::file_hex(std::path::Path::new(&path)).unwrap(),
        "749561299cf838d55f52d5697f78c273a6c381c5e6c8300f859dfe23252ae2c2"
    );
    let bytes = std::fs::read(path).unwrap();
    let mut traces = Vec::new();
    for automatic in [false, true] {
        let mut drive = Drive::new(
            &bytes,
            ReaderLimits {
                program: Some(1),
                probe_unlabelled_dts_core: automatic,
                unlabelled_dts_core: (!automatic).then_some(UnlabelledCore {
                    program: 1,
                    pid: PID,
                }),
                pcr_policy: PcrPolicy::IgnoreReservedBits,
                ..ReaderLimits::default()
            },
            4096,
            8192,
        );
        let mut trace = Vec::new();
        while let Some(event) = drive.next().unwrap() {
            if let Event::Packet(packet) = event {
                trace.push((
                    packet.payload().to_vec(),
                    packet.pts(),
                    packet.dts(),
                    packet.duration(),
                ));
            }
        }
        assert_eq!(trace.len(), 253);
        traces.push(trace);
    }
    assert_eq!(traces[0], traces[1]);
}

#[test]
fn automatic_probe_keeps_explicit_selection_valid_for_split_initial_frames() {
    let mut ts = Transport::new();
    ts.tables(&[(0x06, PID, &[])], 0);
    ts.pes(PID, 0xbd, &BYTES[..7], Some(90_000), None);
    ts.pes(PID, 0xbd, &BYTES[7..2 * FRAME], None, None);
    let mut drive = Drive::new(
        &ts.bytes,
        ReaderLimits {
            unlabelled_dts_core: Some(UnlabelledCore {
                program: PROGRAM,
                pid: PID,
            }),
            ..probe_limits()
        },
        7,
        1,
    );
    let mut count = 0;
    while let Some(event) = drive.next().unwrap() {
        if matches!(event, Event::Packet(_)) {
            count += 1;
        }
    }
    assert_eq!(count, 2);
}
