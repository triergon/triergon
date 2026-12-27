//! Every reader over authored streams, for any window size, work and length knowledge.
mod common;
use common::*;
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::container::{
    CodecId, ContainerReader, Event, PacketInfo, SeekMethod, SeekPolicy, SeekRequest, TrackInfo,
};
use triergon_core::{Budget, Error, Step, Time, TimeBase, WorkBudget};
use triergon_elementary::{
    Ac3, Adts, BlockingReader, Flac, FlacBlockKind, Format, Kind, Limits, MpegAudio, Reader,
    ReaderEvent, SeekBasis, TagKind, probe,
};

/// The same packets whatever the window size and step work, for a known and for an
/// unknown source length (which may differ: FFmpeg withholds an MPEG audio end trim it
/// cannot check). Returns the known-length reading.
fn invariant<F: Format>(file: &[u8]) -> Reading {
    let known_length = read_file::<F>(file, 1 << 30, usize::MAX, true).unwrap();
    let unknown_length = read_file::<F>(file, 1 << 30, usize::MAX, false).unwrap();
    for (work, most, known) in [
        (1 << 30, 1, true),
        (64, 3, false),
        (5000, 7, true),
        (1 << 30, 4096, false),
        (100, 65536, true),
    ] {
        let reading = read_file::<F>(file, work, most, known).unwrap();
        let reference = if known {
            &known_length
        } else {
            &unknown_length
        };
        let first = reading
            .packets
            .iter()
            .zip(&reference.packets)
            .position(|(a, b)| a != b);
        assert_eq!(
            (
                reading.packets.len(),
                first.map(|i| (&reading.packets[i], &reference.packets[i]))
            ),
            (reference.packets.len(), None),
            "work {work}, window {most}, known {known}"
        );
        assert_eq!(reading.opened, 1);
    }
    known_length
}

fn mp3_stream(frames: u32) -> Vec<u8> {
    (0..frames).flat_map(|i| mp3_frame(i, i % 3 == 1)).collect()
}

#[test]
fn mpeg_audio_frames_follow_their_headers_after_tags() {
    let mut file = id3v2(30);
    file.extend(mp3_stream(20));
    file.extend(id3v1());
    let reading = invariant::<MpegAudio>(&file);
    assert_eq!(reading.packets.len(), 20);
    assert_eq!(reading.packets[0].offset, 40);
    for (i, p) in reading.packets.iter().enumerate() {
        assert_eq!((p.pts, p.duration), (i as i64 * 1152, 1152));
        assert!(p.complete && p.start_trim.is_none());
    }
    let end = reading
        .packets
        .last()
        .map(|p| p.offset as usize + p.len)
        .unwrap();
    assert_eq!(end, file.len() - 128, "ID3v1 is not audio");

    let pool = Budget::new(16 << 20).unwrap();
    let mut reader = open::<MpegAudio>(&pool, &file, true);
    read(&mut reader, &pool, &file, 1 << 20, 4096).unwrap();
    let kinds: Vec<_> = reader.tags().iter().map(|t| (t.kind, t.len)).collect();
    assert_eq!(kinds, [(TagKind::Id3v2, 40), (TagKind::Id3v1, 128)]);
    let track = reader.stream().unwrap();
    assert_eq!(
        (track.codec(), track.codec_tag()),
        (CodecId::MpegAudio, b"mp3".as_slice())
    );
    assert_eq!((track.sample_rate(), track.channels()), (44100, Some(2)));
    assert!(track.configuration().is_empty());
}

#[test]
fn a_tag_entry_is_retried_after_backpressure() {
    let tag = id3v2(1);
    let audio = mp3_stream(3);
    let file = [tag.as_slice(), audio.as_slice()].concat();
    let cancel = AtomicBool::new(false);
    for retained_metadata_bytes in [0, tag.len()] {
        let limits = Limits {
            retained_metadata_bytes,
            ..Limits::default()
        };
        let pool = Budget::new(4096).unwrap();
        let mut reader = Reader::<MpegAudio>::new(
            &pool,
            triergon_core::SourceId(1),
            capabilities(&file, true),
            limits,
            4096,
        )
        .unwrap();
        let request = reader.request();
        supply(&mut reader, &pool, &file, &request, 4096);
        let held = pool.reserve(pool.available()).unwrap();
        assert!(matches!(
            reader.step(&mut WorkBudget::new(4096), &cancel).unwrap(),
            Step::Backpressure(_)
        ));
        assert!(reader.tags().is_empty());
        drop(held);
        assert!(matches!(
            reader.step(&mut WorkBudget::new(4096), &cancel).unwrap(),
            Step::Ready(Event::Other(ReaderEvent::Opened))
        ));
        let [entry] = reader.tags() else {
            panic!("expected one tag")
        };
        assert_eq!((entry.offset, entry.len), (0, tag.len() as u64));
        assert_eq!(
            entry.bytes.as_deref(),
            (retained_metadata_bytes != 0).then_some(tag.as_slice())
        );
    }
}

#[test]
fn mpeg_audio_junk_joins_the_next_packet_and_a_short_tail_is_incomplete() {
    let frames: Vec<Vec<u8>> = (0..12).map(|i| mp3_frame(i, false)).collect();
    let mut file = noise(1, 700); // leading junk is dropped
    for (i, frame) in frames.iter().enumerate() {
        if i == 6 {
            file.extend(noise(2, 333).into_iter().map(|b| b & 0x7f));
        }
        file.extend(frame);
    }
    file.extend(&mp3_frame(99, false)[..100]);
    let reading = invariant::<MpegAudio>(&file);
    let lens: Vec<_> = reading.packets.iter().map(|p| p.len).collect();
    let mut expected = vec![417; 13];
    expected[6] += 333;
    expected[12] = 100;
    assert_eq!(lens, expected);
    assert!(!reading.packets[12].complete);
    assert_eq!(reading.packets[12].pts, 12 * 1152);
}

#[test]
fn opening_sync_cannot_start_beyond_its_byte_limit() {
    let mut file = vec![0; 32];
    file.extend(mp3_stream(3));
    for window in [4096, 13, 1] {
        for limit in [31, 32] {
            let pool = Budget::new(1 << 20).unwrap();
            let limits = Limits {
                sync_scan_bytes: limit,
                ..Limits::default()
            };
            let mut reader = Reader::<MpegAudio>::new(
                &pool,
                triergon_core::SourceId(1),
                capabilities(&file, true),
                limits,
                window,
            )
            .unwrap();
            let result = read(&mut reader, &pool, &file, 4096, window);
            if limit == 31 {
                assert!(
                    matches!(
                        result,
                        Err(Error::Policy("no frame sync within the scan limit"))
                    ),
                    "window {window}: {result:?}"
                );
            } else {
                assert_eq!(result.unwrap().packets[0].offset, 32);
            }
        }
    }
}

#[test]
fn a_lame_info_frame_is_not_audio_and_trims_like_ffmpeg() {
    let frames = 10;
    let audio = mp3_stream(frames);
    let mut file = mp3_info(frames, (audio.len() + 417) as u32, 576, 1260);
    file.extend(&audio);
    let reading = invariant::<MpegAudio>(&file);
    assert_eq!(reading.packets.len(), 10);
    assert_eq!(reading.packets[0].offset, 417);
    assert_eq!(reading.packets[0].start_trim, Some(576 + 529));
    assert_eq!(reading.packets[9].end_trim, Some(1260 - 529));
    assert!(
        reading.packets[1..9]
            .iter()
            .all(|p| p.end_trim.is_none() && p.start_trim.is_none())
    );

    let pool = Budget::new(16 << 20).unwrap();
    let mut reader = open::<MpegAudio>(&pool, &file, true);
    read(&mut reader, &pool, &file, 1 << 20, 4096).unwrap();
    assert_eq!(
        reader.stream().unwrap().duration(),
        Some(10 * 1152 - 576 - 1260)
    );
    let info = reader.format().info_frame().unwrap();
    assert!(info.consistent);

    // A source of unknown length, such as a pipe, keeps the start trim only.
    let piped = read_file::<MpegAudio>(&file, 1 << 30, 4096, false).unwrap();
    assert_eq!(piped.packets[0].start_trim, Some(1105));
    assert!(piped.packets.iter().all(|p| p.end_trim.is_none()));

    // So does a source far longer than the frame states.
    let mut longer = file.clone();
    longer.extend(noise(5, audio.len()).into_iter().map(|b| b & 0x7f));
    let reading = read_file::<MpegAudio>(&longer, 1 << 30, 4096, true).unwrap();
    assert_eq!(reading.packets[0].start_trim, Some(1105));
    assert!(reading.packets.iter().all(|p| p.end_trim.is_none()));
}

#[test]
fn a_flac_metadata_block_is_retried_after_backpressure() {
    let mut file = flac_head(3 * 4096, &[(0, 0)]);
    file.extend((0..3).flat_map(|i| flac_frame(i, 300)));
    let pool = Budget::new(4096).unwrap();
    let mut reader = open::<Flac>(&pool, &file, true);
    let request = reader.request();
    supply(&mut reader, &pool, &file, &request, 4096);
    let held = pool.reserve(pool.available()).unwrap();
    assert!(matches!(
        reader
            .step(&mut WorkBudget::new(4096), &AtomicBool::new(false))
            .unwrap(),
        Step::Backpressure(_)
    ));
    assert!(reader.format().metadata().is_empty());
    assert!(reader.format().stream_info().is_none());
    drop(held);
    assert_eq!(
        read(&mut reader, &pool, &file, 4096, 4096)
            .unwrap()
            .packets
            .len(),
        3
    );
    assert_eq!(
        reader.format().metadata()[0].kind,
        FlacBlockKind::StreamInfo
    );
    assert_eq!(reader.format().seek_points().len(), 1);
}

#[test]
fn flac_frames_end_at_the_next_header_their_crc_confirms() {
    let mut file = id3v2(10);
    let head = flac_head(10 * 4096, &[(0, 0)]);
    file.extend(&head);
    let start = file.len();
    let frames: Vec<Vec<u8>> = (0..10)
        .map(|i| flac_frame(i, 300 + 37 * i as usize))
        .collect();
    for frame in &frames {
        file.extend(frame);
    }
    let reading = invariant::<Flac>(&file);
    let mut offset = start as u64;
    for (i, (p, frame)) in reading.packets.iter().zip(&frames).enumerate() {
        assert_eq!((p.offset, p.len), (offset, frame.len()));
        assert_eq!((p.pts, p.duration), (i as i64 * 4096, 4096));
        offset += frame.len() as u64;
    }
    assert_eq!(reading.packets.len(), 10);

    let pool = Budget::new(16 << 20).unwrap();
    let mut reader = open::<Flac>(&pool, &file, true);
    read(&mut reader, &pool, &file, 1 << 20, 4096).unwrap();
    let track = reader.stream().unwrap();
    assert_eq!(track.codec(), CodecId::Flac);
    let config = track.configuration();
    assert_eq!(&config[..8], b"fLaC\x80\x00\x00\x22");
    assert_eq!(&config[8..], &head[8..42], "STREAMINFO as FFmpeg keeps it");
    assert_eq!(track.duration(), Some(10 * 4096));
    let kinds: Vec<_> = reader
        .format()
        .metadata()
        .iter()
        .map(|m| (m.kind, m.body.is_some()))
        .collect();
    assert_eq!(
        kinds,
        [
            (FlacBlockKind::StreamInfo, true),
            (FlacBlockKind::SeekTable, true),
            (FlacBlockKind::Padding, false)
        ]
    );
    assert_eq!(reader.format().seek_points().len(), 1);
}

#[test]
fn a_damaged_flac_frame_ends_at_the_header_that_numbers_on() {
    let frames: Vec<Vec<u8>> = (0..6).map(|i| flac_frame(i, 500)).collect();
    let mut file = flac_head(6 * 4096, &[]);
    for (i, frame) in frames.iter().enumerate() {
        let mut frame = frame.clone();
        if i == 2 {
            frame[200] ^= 0x10;
        }
        file.extend(frame);
    }
    let reading = invariant::<Flac>(&file);
    let lens: Vec<_> = reading.packets.iter().map(|p| p.len).collect();
    assert_eq!(lens, vec![frames[0].len(); 6]);
}

#[test]
fn flac_resumes_after_a_damaged_footer_and_a_missing_successor_header() {
    let frames: Vec<Vec<u8>> = (0..7).map(|i| flac_frame(i, 500)).collect();
    let mut file = flac_head(7 * 4096, &[]);
    let start = file.len();
    for (i, frame) in frames.iter().enumerate() {
        let mut frame = frame.clone();
        if i == 2 {
            // An unrelated header with a valid CRC-8 in the damaged payload.
            let false_sync = flac_header(30, 12);
            frame[200..200 + false_sync.len()].copy_from_slice(&false_sync);
        }
        if i == 3 {
            frame[5] ^= 1; // Break the header CRC-8.
        }
        file.extend(frame);
    }
    let reading = invariant::<Flac>(&file);
    let positions: Vec<_> = reading
        .packets
        .iter()
        .map(|p| (p.offset, p.len, p.pts))
        .collect();
    let size = frames[0].len();
    let expected: Vec<_> = [0, 1, 4, 5, 6]
        .into_iter()
        .map(|i| ((start + i * size) as u64, size, i as i64 * 4096))
        .collect();
    assert_eq!(positions, expected);
}

#[test]
fn frames_of_a_stream_written_before_the_blocking_bit_are_timed_by_sample_number() {
    // STREAMINFO declares block sizes 256 to 4096 while every frame leaves the blocking
    // strategy bit clear: the coded numbers are sample numbers (RFC 9639 Appendix B.1).
    let sizes = [(12, 4096), (11, 2048), (12, 4096), (10, 1024)];
    let mut file = flac_head(11264, &[]);
    file[8..12].copy_from_slice(&[0x01, 0x00, 0x10, 0x00]);
    let mut first = 0;
    for (i, (code, samples)) in sizes.into_iter().enumerate() {
        file.extend(flac_frame_coded(first, code, 400 + i));
        first += samples;
    }
    let reading = invariant::<Flac>(&file);
    let times: Vec<_> = reading
        .packets
        .iter()
        .map(|p| (p.pts, p.duration))
        .collect();
    assert_eq!(
        times,
        [(0, 4096), (4096, 2048), (6144, 4096), (10240, 1024)]
    );
}

#[test]
fn adts_frames_drop_junk_and_keep_a_truncated_tail() {
    let mut file = id3v2(4);
    for i in 0..8 {
        if i == 4 {
            file.extend([0x12; 50]);
        }
        file.extend(adts_frame(i, 200 + i as usize));
    }
    file.extend(&adts_frame(9, 300)[..120]);
    let reading = invariant::<Adts>(&file);
    let lens: Vec<_> = reading.packets.iter().map(|p| p.len).collect();
    assert_eq!(lens, [200, 201, 202, 203, 204, 205, 206, 207, 120]);
    assert_eq!(reading.packets[4].offset, 14 + 200 + 201 + 202 + 203 + 50);
    assert_eq!(reading.packets[8].pts, 8 * 1024);
}

#[test]
fn protected_adts_needs_room_for_crc_and_positions_before_its_blocks() {
    for length in [10, 12] {
        let mut file = adts_frame(99, length);
        file[1] &= !1; // Protected header.
        file[6] |= 1; // Two raw blocks require 11 header bytes.
        file.extend((0..3).flat_map(|index| adts_frame(index, 32)));
        for window in [1, 13, 4096] {
            let reading = read_file::<Adts>(&file, 32, window, true).unwrap();
            let first = &reading.packets[0];
            if length == 10 {
                assert_eq!(
                    (reading.packets.len(), first.offset, first.duration),
                    (3, 10, 1024)
                );
            } else {
                assert_eq!(
                    (reading.packets.len(), first.offset, first.duration),
                    (4, 0, 2048)
                );
            }
        }
    }
}

#[test]
fn adts_announces_a_new_sequence_before_its_first_packet() {
    let mut file = Vec::new();
    for i in 0..4 {
        file.extend(adts_frame(i, 200));
    }
    for i in 4..8 {
        // Sampling frequency index 7 (22050 Hz) after index 4 (44100 Hz).
        let mut frame = adts_frame(i, 180);
        frame[2] = (frame[2] & !0x3c) | (7 << 2);
        file.extend(frame);
    }
    for (work, most) in [(1 << 30, usize::MAX), (64, 3)] {
        let pool = Budget::new(16 << 20).unwrap();
        let mut reader = open::<Adts>(&pool, &file, true);
        let cancel = AtomicBool::new(false);
        let mut lens = Vec::new();
        let mut rates = Vec::new();
        let mut next_start = Time::from_ticks(0, TimeBase::new(1, 44100).unwrap()).unwrap();
        loop {
            match reader.step(&mut WorkBudget::new(work), &cancel).unwrap() {
                Step::Ready(Event::Packet(packet)) => {
                    assert_eq!(packet.pts_time(), Some(next_start));
                    let duration = Time::from_ticks(
                        i128::from(packet.duration().unwrap()),
                        packet.time_base(),
                    )
                    .unwrap();
                    next_start = next_start.checked_add(duration).unwrap();
                    lens.push(packet.payload().len());
                }
                Step::Ready(Event::Other(_)) => {
                    rates.push((lens.len(), reader.stream().unwrap().sample_rate()));
                }
                Step::Ready(Event::Seek(_)) | Step::Yield => {}
                Step::NeedInput(request) => supply(&mut reader, &pool, &file, &request, most),
                Step::End(_) => break,
                Step::Backpressure(pressure) => panic!("{pressure:?}"),
            }
        }
        assert_eq!(lens, [200, 200, 200, 200, 180, 180, 180, 180]);
        assert_eq!(rates, [(0, 44100), (4, 22050)]);
        assert_eq!(
            next_start,
            Time::from_ticks(12 * 1024, TimeBase::new(1, 44100).unwrap()).unwrap()
        );
    }
}

#[test]
fn ac3_junk_joins_the_packet_before_it() {
    let mut file = Vec::new();
    for i in 0..6 {
        file.extend(ac3_frame(i));
        if i == 2 {
            file.extend([0x55; 77]);
        }
    }
    let reading = invariant::<Ac3>(&file);
    let lens: Vec<_> = reading.packets.iter().map(|p| p.len).collect();
    assert_eq!(lens, [512, 512, 512 + 77, 512, 512, 512]);
    assert_eq!(reading.packets[5].pts, 5 * 1536);

    let pool = Budget::new(16 << 20).unwrap();
    let mut reader = open::<Ac3>(&pool, &file, true);
    read(&mut reader, &pool, &file, 1 << 20, 4096).unwrap();
    let track = reader.stream().unwrap();
    assert_eq!(
        (track.codec(), track.codec_tag()),
        (CodecId::Ac3, b"ac-3".as_slice())
    );
    assert_eq!(track.sample_rate(), 48000);
}

fn seek<F: Format>(
    file: &[u8],
    seconds: (i128, u128),
    policy: SeekPolicy,
) -> (Reading, triergon_elementary::SeekDetail) {
    let pool = Budget::new(64 << 20).unwrap();
    let mut reader = open::<F>(&pool, file, true);
    let cancel = AtomicBool::new(false);
    while reader.stream().is_none() {
        match reader.step(&mut WorkBudget::new(1 << 20), &cancel).unwrap() {
            Step::NeedInput(request) => supply(&mut reader, &pool, file, &request, 4096),
            Step::End(_) => panic!("no stream"),
            _ => {}
        }
    }
    let request = reader
        .request_seek(SeekRequest {
            track: triergon_elementary::TRACK,
            target: Time::new(seconds.0, seconds.1).unwrap(),
            policy,
        })
        .unwrap();
    supply(&mut reader, &pool, file, &request, 4096);
    let reading = read(&mut reader, &pool, file, 1 << 20, 4096).unwrap();
    (reading, reader.last_seek().unwrap())
}

#[test]
fn a_flac_seek_ignores_a_point_whose_offset_overflows() {
    let mut file = flac_head(3 * 4096, &[(0, u64::MAX)]);
    file.extend((0..3).flat_map(|i| flac_frame(i, 300)));
    let (reading, detail) = seek::<Flac>(&file, (0, 1), SeekPolicy::PreviousRandomAccess);
    assert_eq!(detail.receipt.method, SeekMethod::BoundedScan);
    assert_eq!(reading.packets[0].pts, 0);
}

#[test]
fn a_flac_seek_lands_on_the_frame_holding_the_target() {
    let frames: Vec<Vec<u8>> = (0..400)
        .map(|i| flac_frame(i, 900 + (i as usize * 7) % 300))
        .collect();
    let offsets: Vec<u64> = frames
        .iter()
        .scan(0u64, |at, f| {
            let here = *at;
            *at += f.len() as u64;
            Some(here)
        })
        .collect();
    for table in [
        vec![],
        vec![
            (0, 0),
            (100 * 4096, offsets[100]),
            (300 * 4096, offsets[300]),
        ],
    ] {
        let mut file = flac_head(400 * 4096, &table);
        file.extend(frames.concat());
        // 10 s at 44.1 kHz is sample 441000, inside frame 107.
        let (reading, detail) = seek::<Flac>(&file, (10, 1), SeekPolicy::PreviousRandomAccess);
        assert_eq!(reading.receipts.len(), 1);
        assert_eq!(reading.packets[0].pts, 107 * 4096);
        assert_eq!(
            reading.receipts[0].landing,
            Time::new(107 * 4096, 44100).unwrap()
        );
        assert_eq!(detail.basis, SeekBasis::Exact);
        let method = if table.is_empty() {
            SeekMethod::BoundedScan
        } else {
            SeekMethod::Index
        };
        assert_eq!(detail.receipt.method, method);
        assert_eq!(reading.packets.len(), 400 - 107);
    }
}

#[test]
fn a_flac_seek_reads_from_earlier_when_a_point_misstates_its_sample() {
    let frames: Vec<Vec<u8>> = (0..400).map(|i| flac_frame(i, 1000)).collect();
    let offset = |frame: usize| frames[..frame].iter().map(Vec::len).sum::<usize>() as u64;
    let audio = offset(400);
    // Sample 441000 lies in frame 107. The last point at or before it names a frame
    // after it, or bytes that hold no whole frame.
    for (lying, method) in [
        (vec![(100 * 4096, offset(200))], SeekMethod::BoundedScan),
        (
            vec![
                (50 * 4096, offset(50)),
                (90 * 4096, offset(250)),
                (100 * 4096, offset(200)),
            ],
            SeekMethod::Index,
        ),
        (vec![(100 * 4096, audio - 20)], SeekMethod::BoundedScan),
    ] {
        let mut file = flac_head(400 * 4096, &lying);
        file.extend(frames.concat());
        let (reading, detail) = seek::<Flac>(&file, (10, 1), SeekPolicy::PreviousRandomAccess);
        assert_eq!(reading.packets[0].pts, 107 * 4096, "{lying:?}");
        assert_eq!(reading.packets.len(), 400 - 107);
        assert_eq!(detail.basis, SeekBasis::Exact);
        assert_eq!(detail.receipt.method, method, "{lying:?}");
        assert_eq!(
            detail.receipt.landing,
            Time::new(107 * 4096, 44100).unwrap()
        );
    }
}

#[test]
fn a_flac_tail_without_room_for_a_frame_is_incomplete() {
    let whole: Vec<u8> = (0..3).flat_map(|i| flac_frame(i, 300)).collect();
    let header = flac_header(3, 12);
    // A frame needs a subframe byte and its CRC-16 after the header.
    for (extra, complete) in [(0, false), (2, false), (3, true)] {
        let mut file = flac_head(4 * 4096, &[]);
        file.extend_from_slice(&whole);
        file.extend_from_slice(&header);
        file.extend(vec![0; extra]);
        let reading = invariant::<Flac>(&file);
        assert_eq!(reading.packets.len(), 4);
        assert_eq!(reading.packets[3].complete, complete, "{extra} bytes");
    }
}

#[test]
fn an_mpeg_audio_seek_ignores_an_information_frame_the_length_contradicts() {
    // The information frame describes the first 20 of 200 frames.
    let audio = mp3_stream(200);
    let mut file = mp3_info(20, 21 * 417, 576, 1260);
    file.extend(&audio);
    let (reading, detail) = seek::<MpegAudio>(&file, (2, 1), SeekPolicy::PreviousRandomAccess);
    // The bit rate leads into a frame, so the reader counts frames to the target.
    assert_eq!(detail.basis, SeekBasis::Exact);
    assert_eq!(reading.packets[0].pts, 88200 / 1152 * 1152);
}

#[test]
fn an_mpeg_audio_seek_says_what_its_landing_rests_on() {
    let audio = mp3_stream(200);
    let (reading, detail) = seek::<MpegAudio>(&audio, (2, 1), SeekPolicy::PlaybackPreroll);
    assert_eq!(detail.basis, SeekBasis::Bitrate);
    let first = &reading.packets[0];
    assert_eq!(first.pts % 1152, 0);
    // Aimed three frames early (preroll and one frame of estimate error).
    assert!(
        (88200 - 4 * 1152..=88200).contains(&first.pts),
        "{}",
        first.pts
    );
    assert_eq!(detail.receipt.discard_until, Time::new(2, 1).unwrap());

    let mut file = mp3_info(200, (audio.len() + 417) as u32, 576, 1260);
    file.extend(&audio);
    let (reading, detail) = seek::<MpegAudio>(&file, (2, 1), SeekPolicy::PreviousRandomAccess);
    assert_eq!(detail.basis, SeekBasis::Toc);
    assert!((reading.packets[0].pts - 88200).abs() <= 2 * 1152);
}

#[test]
fn a_bitrate_seek_across_junk_lands_on_the_packet_the_junk_starts() {
    // 128 kbit/s at 44.1 kHz: frame k starts at byte k * 18432000 / 44100, padded as an
    // encoder pads; 500 bytes of junk sit where frame 50 would start.
    let start = |k: u32| u64::from(k) * 18_432_000 / 44_100;
    let frame = |k: u32| mp3_frame(k, start(k + 1) - start(k) == 418);
    let mut file: Vec<u8> = (0..50).flat_map(frame).collect();
    file.extend(vec![0x55; 500]);
    file.extend((50..100).flat_map(frame));
    let linear = read_file::<MpegAudio>(&file, 1 << 30, usize::MAX, true).unwrap();
    assert_eq!(linear.packets[50].offset, start(50));
    let requested = Time::new(1_319_183, 1_000_000).unwrap();
    let (reading, detail) = seek::<MpegAudio>(
        &file,
        (1_319_183, 1_000_000),
        SeekPolicy::PreviousRandomAccess,
    );
    // The estimate past the junk would land on frame 51; the packet the junk starts holds
    // frame 50, which the estimate at the jump names.
    assert_eq!(detail.basis, SeekBasis::Bitrate);
    assert_eq!(detail.receipt.landing, Time::new(50 * 1152, 44100).unwrap());
    assert!(detail.receipt.landing <= requested);
    assert_eq!(reading.packets, linear.packets[50..]);
}

#[test]
fn a_bitrate_seek_inside_a_frame_lands_on_a_complete_packet() {
    let jump = 50 * 18_432_000 / 44_100;
    for (padded, short, into_frame) in [(46, 0, 1), (47, 4, 208)] {
        let mut file = Vec::new();
        for index in 0..80 {
            let pad = index < padded || index == 50;
            let mut frame = mp3_frame(index, pad);
            if (1..=short).contains(&index) {
                frame[2] = (frame[2] & 0x0f) | 0x80; // 112 kbit/s
                frame.truncate(365 + usize::from(pad));
            }
            file.extend(frame);
        }
        let linear = read_file::<MpegAudio>(&file, 1 << 30, usize::MAX, true).unwrap();
        assert_eq!(jump - linear.packets[50].offset, into_frame);
        let (reading, detail) = seek::<MpegAudio>(
            &file,
            (1_319_183, 1_000_000),
            SeekPolicy::PreviousRandomAccess,
        );
        assert_eq!(detail.basis, SeekBasis::Exact);
        assert_eq!(detail.receipt.method, SeekMethod::Restart);
        assert_eq!(detail.receipt.landing, Time::new(50 * 1152, 44100).unwrap());
        assert_eq!(reading.packets, linear.packets[50..]);
    }
}

#[test]
fn a_seek_to_zero_starts_after_the_mpeg_information_frame() {
    let audio = mp3_stream(20);
    let mut source = mp3_info(20, (audio.len() + 417) as u32, 576, 1260);
    let first_audio = source.len();
    source.extend(audio);
    let (reading, detail) = seek::<MpegAudio>(&source, (0, 1), SeekPolicy::PreviousRandomAccess);
    assert_eq!(reading.packets[0].offset, first_audio as u64);
    assert_eq!(reading.packets[0].pts, 0);
    assert_eq!(reading.packets[0].start_trim, Some(1105));
    assert_eq!(detail.basis, SeekBasis::Exact);
    assert!(detail.receipt.replays_from_start);
}

#[test]
fn an_adts_seek_counts_frames_from_the_start() {
    let file: Vec<u8> = (0..100)
        .flat_map(|i| adts_frame(i, 150 + i as usize % 40))
        .collect();
    let (reading, detail) = seek::<Adts>(&file, (1, 1), SeekPolicy::PlaybackPreroll);
    // Sample 44100 lies in frame 43; one frame of preroll comes before it.
    assert_eq!(reading.packets[0].pts, 42 * 1024);
    assert_eq!(detail.receipt.method, SeekMethod::Restart);
    assert_eq!(detail.basis, SeekBasis::Exact);
    assert!(!detail.receipt.replays_from_start);
}

#[test]
fn malformed_input_is_an_error_or_a_short_stream_never_a_panic() {
    let mut cases: Vec<Vec<u8>> = vec![
        Vec::new(),
        noise(3, 5000),
        vec![0xff; 3000],
        b"fLaC".to_vec(),
    ];
    let flac: Vec<u8> = [
        flac_head(0, &[(0, 0)]),
        flac_frame(0, 300),
        flac_frame(1, 300),
    ]
    .concat();
    let mp3 = mp3_stream(5);
    for cut in (0..flac.len()).step_by(37) {
        cases.push(flac[..cut].to_vec());
    }
    for cut in (0..mp3.len()).step_by(41) {
        cases.push(mp3[..cut].to_vec());
    }
    for (i, case) in cases.iter().enumerate() {
        let mut flipped = case.clone();
        if let Some(byte) = flipped.get_mut(i % case.len().max(1)) {
            *byte ^= 0x5a;
        }
        for file in [case, &flipped] {
            let _ = read_file::<Flac>(file, 97, 13, i % 2 == 0);
            let _ = read_file::<MpegAudio>(file, 97, 13, i % 2 == 0);
            let _ = read_file::<Adts>(file, 97, 13, i % 2 == 0);
            let _ = read_file::<Ac3>(file, 97, 13, i % 2 == 0);
        }
    }
}

#[test]
fn a_source_without_frames_is_an_error() {
    let error = read_file::<MpegAudio>(&noise(9, 2000), 1 << 20, 4096, true).unwrap_err();
    assert_eq!(error, Error::Invalid("no frame in the source"));
}

#[test]
fn a_small_pool_is_a_typed_error() {
    let file: Vec<u8> = [
        flac_head(0, &[]),
        flac_frame(0, 20000),
        flac_frame(1, 20000),
    ]
    .concat();
    let pool = Budget::new(8 << 10).unwrap();
    let mut reader = open::<Flac>(&pool, &file, false);
    let error = read(&mut reader, &pool, &file, 1 << 20, 1024).unwrap_err();
    assert!(matches!(error, Error::Limit { .. }), "{error:?}");
}

#[test]
fn cancellation_is_sticky_until_reset() {
    let file = mp3_stream(4);
    let pool = Budget::new(16 << 20).unwrap();
    let mut reader = open::<MpegAudio>(&pool, &file, true);
    let cancel = AtomicBool::new(true);
    assert_eq!(
        reader
            .step(&mut WorkBudget::new(1 << 20), &cancel)
            .unwrap_err(),
        Error::Cancelled
    );
    cancel.store(false, Ordering::Relaxed);
    assert_eq!(
        reader
            .step(&mut WorkBudget::new(1 << 20), &cancel)
            .unwrap_err(),
        Error::Cancelled
    );
    reader.reset().unwrap();
    assert_eq!(
        read(&mut reader, &pool, &file, 1 << 20, 4096)
            .unwrap()
            .packets
            .len(),
        4
    );
}

#[test]
fn seeking_cannot_clear_a_reader_error() {
    let file = mp3_stream(4);
    let pool = Budget::new(16 << 20).unwrap();
    let mut reader = open::<MpegAudio>(&pool, &file, true);
    let unreadable = vec![0; file.len()];
    let error = read(&mut reader, &pool, &unreadable, 1 << 20, 4096).unwrap_err();
    assert_eq!(error, Error::Invalid("no frame in the source"));
    assert_eq!(
        reader
            .request_seek(SeekRequest {
                track: triergon_elementary::TRACK,
                target: Time::new(0, 1).unwrap(),
                policy: SeekPolicy::PreviousRandomAccess,
            })
            .unwrap_err(),
        error
    );
    let cancel = AtomicBool::new(false);
    assert_eq!(
        reader.step(&mut WorkBudget::new(1), &cancel).unwrap_err(),
        error
    );
    reader.reset().unwrap();
    assert_eq!(
        read(&mut reader, &pool, &file, 1 << 20, 4096)
            .unwrap()
            .packets
            .len(),
        4
    );
}

#[test]
fn sequential_open_reads_packets_and_refuses_seeking() {
    let file = mp3_stream(4);
    let mut reader =
        BlockingReader::<MpegAudio, _>::open(file.as_slice(), Limits::default()).unwrap();
    let cancel = AtomicBool::new(false);
    assert_eq!(
        reader
            .seek(
                SeekRequest {
                    track: triergon_elementary::TRACK,
                    target: Time::new(0, 1).unwrap(),
                    policy: SeekPolicy::PreviousRandomAccess,
                },
                &cancel,
            )
            .unwrap_err(),
        Error::Unsupported("seeking a sequential source")
    );
    assert!(reader.next_packet(&cancel).unwrap().is_some());
}

#[test]
fn cancellation_before_a_blocking_seek_leaves_the_source_unopened() {
    let mut reader = BlockingReader::<MpegAudio, _>::open_seekable(
        std::io::Cursor::new(mp3_stream(4)),
        Limits::default(),
    )
    .unwrap();
    let request = SeekRequest {
        track: triergon_elementary::TRACK,
        target: Time::new(0, 1).unwrap(),
        policy: SeekPolicy::PreviousRandomAccess,
    };
    assert_eq!(
        reader.seek(request, &AtomicBool::new(true)).unwrap_err(),
        Error::Cancelled
    );
    assert!(reader.tracks().is_empty());
    assert!(
        reader
            .next_packet(&AtomicBool::new(false))
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_blocking_seek_keeps_the_opened_event_for_the_next_event_call() {
    let file = mp3_stream(4);
    let mut reader = BlockingReader::<MpegAudio, _>::open_seekable(
        std::io::Cursor::new(file),
        Limits::default(),
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    assert!(reader.tracks().is_empty());
    let receipt = reader
        .seek(
            SeekRequest {
                track: triergon_elementary::TRACK,
                target: Time::new(0, 1).unwrap(),
                policy: SeekPolicy::PreviousRandomAccess,
            },
            &cancel,
        )
        .unwrap();
    assert!(receipt.replays_from_start);
    assert_eq!(reader.tracks().len(), 1);
    assert!(matches!(
        reader.next_event(&cancel).unwrap(),
        Some(Event::Other(ReaderEvent::Opened))
    ));
    assert!(matches!(
        reader.next_event(&cancel).unwrap(),
        Some(Event::Packet(_))
    ));
}

#[test]
fn an_unretained_trailing_tag_with_unknown_length_is_skipped_to_the_end() {
    let mut file = mp3_stream(4);
    let offset = file.len() as u64;
    file.extend_from_slice(b"APETAGEX");
    file.extend([0; 256]);
    let pool = Budget::new(4096).unwrap();
    let limits = Limits {
        retained_metadata_bytes: 0,
        ..Limits::default()
    };
    let mut reader = Reader::<MpegAudio>::new(
        &pool,
        triergon_core::SourceId(1),
        capabilities(&file, false),
        limits,
        64,
    )
    .unwrap();
    assert_eq!(
        read(&mut reader, &pool, &file, 4096, 64)
            .unwrap()
            .packets
            .len(),
        4
    );
    assert_eq!(reader.tags()[0].kind, TagKind::Ape);
    assert_eq!(reader.tags()[0].offset, offset);
    assert_eq!(reader.tags()[0].len, file.len() as u64 - offset);
    assert!(reader.tags()[0].bytes.is_none());
}

#[test]
fn an_end_without_a_seek_receipt_is_truncated() {
    let mut file = mp3_stream(4);
    file.extend_from_slice(b"TAG");
    file.extend([0; 125]);
    let mut reader = BlockingReader::<MpegAudio, _>::open_seekable(
        std::io::Cursor::new(file),
        Limits::default(),
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    let error = reader
        .seek(
            SeekRequest {
                track: triergon_elementary::TRACK,
                target: Time::new(60, 1).unwrap(),
                policy: SeekPolicy::PreviousRandomAccess,
            },
            &cancel,
        )
        .unwrap_err();
    assert_eq!(error, Error::Truncated);
    assert!(matches!(
        reader.next_event(&cancel).unwrap(),
        Some(Event::Other(ReaderEvent::Opened))
    ));
}

#[test]
fn the_blocking_reader_reads_and_seeks() {
    let file: Vec<u8> = (0..60).flat_map(ac3_frame).collect();
    let mut reader =
        BlockingReader::<Ac3, _>::open_seekable(std::io::Cursor::new(file), Limits::default())
            .unwrap();
    let cancel = AtomicBool::new(false);
    let mut count = 0;
    while reader.next_packet(&cancel).unwrap().is_some() {
        count += 1;
    }
    assert_eq!(count, 60);
    let receipt = reader
        .seek(
            SeekRequest {
                track: triergon_elementary::TRACK,
                target: Time::new(1, 2).unwrap(),
                policy: SeekPolicy::PreviousRandomAccess,
            },
            &cancel,
        )
        .unwrap();
    // Sample 24000 is in frame 15 of 1536 samples.
    assert_eq!(receipt.landing, Time::new(15 * 1536, 48000).unwrap());
    let next = reader.next_packet(&cancel).unwrap().unwrap();
    assert_eq!(next.pts(), Some(15 * 1536));
    assert_eq!(next.dts(), None);
}

#[test]
fn adts_and_ac3_after_other_bytes_are_recognised_by_three_frames() {
    let adts: Vec<u8> = (0..3).flat_map(|i| adts_frame(i, 300)).collect();
    let ac3: Vec<u8> = (0..3).flat_map(ac3_frame).collect();
    let eac3: Vec<u8> = (0..3).flat_map(|i| eac3_frame(i, false)).collect();
    for (frames, len, kind) in [
        (adts, 300, Kind::Adts),
        (ac3, 512, Kind::Ac3),
        (eac3, 256, Kind::Ac3),
    ] {
        for junk in [1, 7, 32, 1024] {
            let mut file = vec![0x5a; junk];
            file.extend(&frames);
            assert_eq!(probe(&file), Some(kind), "{kind:?} after {junk} bytes");
            assert_eq!(probe(&file[..junk + 2 * len]), None, "two {kind:?} frames");
        }
    }
    // The readers read what the probe recognises.
    let mut file = vec![0x5a; 7];
    file.extend((0..3).flat_map(|i| adts_frame(i, 300)));
    assert_eq!(invariant::<Adts>(&file).packets.len(), 3);
}

#[test]
fn readers_are_concrete_container_readers() {
    fn tracks<R: ContainerReader>(reader: &R) -> usize {
        reader.track_count()
    }
    let pool = Budget::new(1 << 20).unwrap();
    let reader = Reader::<Adts>::new(
        &pool,
        triergon_core::SourceId(1),
        capabilities(&[], false),
        Limits::default(),
        64 << 10,
    )
    .unwrap();
    assert_eq!(tracks(&reader), 0);
}

#[test]
fn an_eac3_access_unit_holds_its_dependent_substream() {
    let file: Vec<u8> = (0..5)
        .flat_map(|i| [eac3_frame(2 * i, false), eac3_frame(2 * i + 1, true)].concat())
        .collect();
    let reading = invariant::<Ac3>(&file);
    let units: Vec<_> = reading
        .packets
        .iter()
        .map(|p| (p.offset, p.len, p.pts))
        .collect();
    let expected: Vec<_> = (0..5).map(|i| (i * 512, 512, i as i64 * 1536)).collect();
    assert_eq!(units, expected);
    let pool = Budget::new(1 << 20).unwrap();
    let mut reader = open::<Ac3>(&pool, &file, true);
    read(&mut reader, &pool, &file, 1 << 20, 4096).unwrap();
    let track = reader.stream().unwrap();
    assert_eq!(
        (track.codec(), track.codec_tag()),
        (CodecId::Eac3, b"ec-3".as_slice())
    );
}

#[test]
fn native_flac_refuses_a_forbidden_block_and_a_second_streaminfo() {
    for (header, body, expected) in [
        (
            [0xff, 0, 0, 0],
            &[][..],
            "forbidden FLAC metadata block type",
        ),
        (
            [0x80, 0, 0, 34],
            &streaminfo(4096)[..],
            "duplicate FLAC STREAMINFO",
        ),
    ] {
        let mut file = b"fLaC\0\0\0\x22".to_vec();
        file.extend(streaminfo(4096));
        file.extend(header);
        file.extend_from_slice(body);
        file.extend((0..3).flat_map(|i| flac_frame(i, 300)));
        assert_eq!(
            read_file::<Flac>(&file, 100, 1, false).unwrap_err(),
            Error::Invalid(expected),
        );
    }
}

#[test]
fn flac_opening_accepts_the_maximum_frame_limit() {
    let file: Vec<_> = (0..3).flat_map(|i| flac_frame(i, 300)).collect();
    let pool = Budget::new(1 << 20).unwrap();
    let limits = Limits {
        frame_bytes: usize::MAX,
        ..Limits::default()
    };
    let mut reader = Reader::<Flac>::new(
        &pool,
        triergon_core::SourceId(1),
        capabilities(&file, false),
        limits,
        4096,
    )
    .unwrap();
    let reading = read(&mut reader, &pool, &file, 4096, 100).unwrap();
    assert_eq!(reading.packets.len(), 3);
}

#[test]
fn a_native_flac_stream_needs_exact_streaminfo_length() {
    let mut extended = streaminfo(4096).to_vec();
    extended.push(0);
    for (body, expected) in [
        (&[][..], Error::Truncated),
        (
            &extended[..],
            Error::Invalid("FLAC STREAMINFO block length"),
        ),
    ] {
        let mut file = b"fLaC\x80\0\0".to_vec();
        file.push(body.len() as u8);
        file.extend_from_slice(body);
        file.extend((0..3).flat_map(|i| flac_frame(i, 300)));
        assert_eq!(
            read_file::<Flac>(&file, 100, 1, false).unwrap_err(),
            expected
        );
    }
}

#[test]
fn flac_without_its_marker_starts_at_the_first_confirmed_frame() {
    let frames: Vec<Vec<u8>> = (0..5).map(|i| flac_frame(40 + i, 400)).collect();
    let mut file = id3v2(20);
    file.extend(noise(4, 900));
    let start = file.len() as u64;
    file.extend(frames.concat());
    let reading = invariant::<Flac>(&file);
    assert_eq!(reading.packets.len(), 5);
    assert_eq!(
        reading.packets[0].offset, start,
        "the bytes before it are not a packet"
    );
    assert_eq!(reading.packets[0].pts, 40 * 4096);
    let pool = Budget::new(16 << 20).unwrap();
    let mut reader = open::<Flac>(&pool, &file, true);
    read(&mut reader, &pool, &file, 1 << 20, 4096).unwrap();
    let track = reader.stream().unwrap();
    assert_eq!((track.sample_rate(), track.channels()), (44100, Some(1)));
    assert!(track.configuration().is_empty());
    assert!(reader.format().stream_info().is_none());
}

#[test]
fn the_flac_configuration_carries_the_vorbis_comment_for_its_channel_mask() {
    let comment =
        b"\x00\x00\x00\x00\x01\x00\x00\x00\x26\x00\x00\x00WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x3F";
    let mut file = b"fLaC\x00\x00\x00\x22".to_vec();
    file.extend(streaminfo(4096));
    file.extend([0x04, 0, 0, comment.len() as u8]);
    file.extend(comment);
    file.extend([0x81, 0, 0, 10]);
    file.extend([0; 10]);
    file.extend(flac_frame(0, 300));
    let pool = Budget::new(16 << 20).unwrap();
    let mut reader = open::<Flac>(&pool, &file, true);
    read(&mut reader, &pool, &file, 1 << 20, 4096).unwrap();
    let config = reader.stream().unwrap().configuration();
    let mut expected = b"fLaC\x00\x00\x00\x22".to_vec();
    expected.extend(streaminfo(4096));
    expected.extend([0x84, 0, 0, comment.len() as u8]);
    expected.extend(comment);
    assert_eq!(
        config, expected,
        "STREAMINFO and VORBIS_COMMENT, PADDING left out"
    );
}

#[test]
fn a_flac_stream_whose_first_block_is_not_streaminfo_is_refused() {
    let mut file = b"fLaC\x04\x00\x00\x08".to_vec();
    file.extend([0; 8]);
    file.extend([0x80, 0, 0, 0x22]);
    file.extend(streaminfo(4096));
    file.extend(flac_frame(0, 300));
    let error = read_file::<Flac>(&file, 1 << 20, 4096, true).unwrap_err();
    assert_eq!(
        error,
        Error::Invalid("FLAC first metadata block is not STREAMINFO")
    );
}

#[test]
fn request_names_the_current_input_after_a_short_window() {
    let input = mp3_stream(3);
    let pool = Budget::new(1 << 20).unwrap();
    let cancel = AtomicBool::new(false);
    let mut reader = open::<MpegAudio>(&pool, &input, true);
    for offset in 0..2 {
        let Step::NeedInput(needed) = reader.step(&mut WorkBudget::new(100), &cancel).unwrap()
        else {
            panic!("expected a byte request");
        };
        let request = reader.request();
        assert_eq!(
            (
                request.source,
                &request.token,
                request.offset,
                request.maximum
            ),
            (needed.source, &needed.token, offset, needed.maximum)
        );
        supply(&mut reader, &pool, &input, &request, 1);
    }
}

#[test]
fn first_frame_headers_and_lame_tag_remain_available_after_opening() {
    let mut mp3 = mp3_info(3, 417 * 4, 576, 700);
    mp3.extend(mp3_stream(3));
    let cancel = AtomicBool::new(false);
    let mut mpeg =
        BlockingReader::<MpegAudio, _>::open_seekable(std::io::Cursor::new(mp3), Limits::default())
            .unwrap();
    assert!(mpeg.next_packet(&cancel).unwrap().is_some());
    let facts = mpeg.reader().format();
    let header = facts.header().unwrap();
    assert_eq!(
        (header.sample_rate, header.bitrate_kbps, header.channels()),
        (44100, 128, 2)
    );
    let lame = facts.lame().unwrap();
    assert_eq!((lame.encoder_delay, lame.encoder_padding), (576, 700));

    let aac: Vec<_> = (0..3).flat_map(|n| adts_frame(n, 32)).collect();
    let mut adts =
        BlockingReader::<Adts, _>::open_seekable(std::io::Cursor::new(aac), Limits::default())
            .unwrap();
    assert!(adts.next_packet(&cancel).unwrap().is_some());
    assert_eq!(adts.reader().format().header().unwrap().frame_length(), 32);

    let ac3: Vec<_> = (0..3).flat_map(ac3_frame).collect();
    let mut a52 =
        BlockingReader::<Ac3, _>::open_seekable(std::io::Cursor::new(ac3), Limits::default())
            .unwrap();
    assert!(a52.next_packet(&cancel).unwrap().is_some());
    assert_eq!(a52.reader().format().header().unwrap().blocks, 6);
}

#[test]
fn reset_forgets_the_last_seek() {
    let file = mp3_stream(100);
    let pool = Budget::new(64 << 20).unwrap();
    let mut reader = open::<MpegAudio>(&pool, &file, true);
    read(&mut reader, &pool, &file, 1 << 20, 4096).unwrap();
    let request = reader
        .request_seek(SeekRequest {
            track: triergon_elementary::TRACK,
            target: Time::new(1, 1).unwrap(),
            policy: SeekPolicy::PreviousRandomAccess,
        })
        .unwrap();
    supply(&mut reader, &pool, &file, &request, 4096);
    read(&mut reader, &pool, &file, 1 << 20, 4096).unwrap();
    assert!(reader.last_seek().is_some());
    reader.reset().unwrap();
    assert!(reader.last_seek().is_none());
}
