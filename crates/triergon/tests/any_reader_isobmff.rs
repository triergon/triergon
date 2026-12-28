//! ISO BMFF opens from its first bytes and reads through the neutral model.
#![cfg(feature = "isobmff")]
mod common;

use std::sync::atomic::AtomicBool;
use triergon::source::{ByteSource, SourceReader};
use triergon::{
    AnyOther, AnyPacket, AnyReader, Budget, CodecId, ContainerReader, Error, Event, MediaKind,
    PacketInfo, SeekPolicy, SeekRequest, SourceCapabilities, SourceFormat, SourceId, Step, Time,
    TrackId, WorkBudget, isobmff::ReaderEvent, open, open_seekable,
};

const FILE: &[u8] = include_bytes!("../../isobmff/tests/fixtures/encoded-config/creation-all.mp4");

fn capabilities() -> SourceCapabilities {
    SourceCapabilities {
        length: Some(FILE.len() as u64),
        random_access: true,
    }
}

/// Run to the end: the packets, whether the movie event arrived, any seek landing.
fn drain(reader: &mut SourceReader<AnyReader, ByteSource>) -> (Vec<AnyPacket>, bool, Option<Time>) {
    let cancel = AtomicBool::new(false);
    let (mut packets, mut movie, mut landing) = (Vec::new(), false, None);
    loop {
        match reader.step(&mut WorkBudget::new(4096), &cancel).unwrap() {
            Step::Ready(Event::Packet(packet)) => packets.push(packet),
            Step::Ready(Event::Seek(receipt)) => landing = Some(receipt.landing),
            Step::Ready(Event::Other(AnyOther::Isobmff(ReaderEvent::Movie))) => movie = true,
            Step::Ready(Event::Other(_)) | Step::Yield => {}
            Step::NeedInput(request) => panic!("unexpected pending input: {request:?}"),
            Step::Backpressure(pressure) => panic!("{pressure:?}"),
            Step::End(_) => return (packets, movie, landing),
        }
    }
}

#[test]
fn any_reader_reads_isobmff_through_the_neutral_model() {
    let pool = Budget::new(16 << 20).unwrap();
    let reader = AnyReader::of(SourceFormat::Isobmff, &pool, SourceId(1), capabilities()).unwrap();
    let mut reader = SourceReader::new(
        reader,
        common::byte_source(&pool, SourceId(1), FILE, usize::MAX),
    );
    let (packets, movie, _) = drain(&mut reader);
    let reader = reader.reader();
    assert!(movie);
    assert_eq!(reader.track_count(), 2);
    let (video, audio) = (reader.track(0).unwrap(), reader.track(1).unwrap());
    assert_eq!(video.kind(), MediaKind::Video);
    assert_eq!(video.codec(), CodecId::H264);
    assert_eq!(video.codec_tag(), b"avc1");
    assert_eq!(audio.kind(), MediaKind::Audio);
    assert_eq!(audio.codec(), CodecId::Aac);
    assert_eq!(audio.codec_tag(), b"mp4a");
    assert!(packets.iter().any(|p| p.track() == TrackId(1)));
    assert!(packets.iter().any(|p| p.track() == TrackId(2)));
    let first = packets.iter().find(|p| p.track() == TrackId(1)).unwrap();
    let AnyPacket::Isobmff(native) = first else {
        panic!("an ISO BMFF packet");
    };
    assert_eq!(first.payload(), &FILE[range(native.sample().range.clone())]);
    assert!(first.dts().is_some());
}

fn range(range: std::ops::Range<u64>) -> std::ops::Range<usize> {
    range.start as usize..range.end as usize
}

#[test]
fn any_reader_seeks_isobmff() {
    let pool = Budget::new(16 << 20).unwrap();
    let reader = AnyReader::open(&FILE[..16], &pool, SourceId(1), capabilities()).unwrap();
    let mut reader = SourceReader::new(
        reader,
        common::byte_source(&pool, SourceId(1), FILE, usize::MAX),
    );
    let (packets, _, _) = drain(&mut reader);
    let track = TrackId(1);
    let first = packets.iter().find(|p| p.track() == track).unwrap();
    let target = first.pts_time().unwrap();
    reader
        .begin_seek(SeekRequest {
            track,
            target,
            policy: SeekPolicy::PreviousRandomAccess,
        })
        .unwrap();
    let (replayed, _, landing) = drain(&mut reader);
    assert_eq!(landing, Some(target));
    let video = |list: &[AnyPacket]| list.iter().filter(|p| p.track() == track).count();
    assert_eq!(video(&replayed), video(&packets));
}

#[test]
fn blocking_seek_returns_the_receipt_before_delivery_resumes() {
    let pool = Budget::new(16 << 20).unwrap();
    let mut reader = open_seekable(std::io::Cursor::new(FILE), &pool).unwrap();
    let first = reader.next_packet().unwrap().unwrap();
    let track = first.track();
    let target = first.pts_time().unwrap();
    let request = SeekRequest {
        track,
        target,
        policy: SeekPolicy::PlaybackPreroll,
    };
    let cancelled = AtomicBool::new(true);
    assert!(matches!(
        reader.seek_or_cancel(request, &cancelled),
        Err(Error::Cancelled)
    ));
    let receipt = reader.seek(request).unwrap();
    assert_eq!(receipt.requested, target);
    assert_eq!(receipt.landing, target);
    assert_eq!(receipt.discard_until, target);
    let mut next = std::iter::from_fn(|| reader.next_packet().transpose());
    let replayed = next
        .find_map(|packet| {
            let packet = packet.unwrap();
            (packet.track() == track).then_some(packet)
        })
        .unwrap();
    assert_eq!(replayed.payload(), first.payload());
    assert!(matches!(
        reader.next_packet_or_cancel(&cancelled),
        Err(Error::Cancelled)
    ));
}

#[test]
fn a_sequential_isobmff_source_delivers_the_packets_of_a_seekable_one() {
    // The movie box first: one file with its samples in one `mdat`, one in fragments.
    for file in [
        &include_bytes!("../../isobmff/tests/fixtures/r-multitrack.mov")[..],
        &include_bytes!("../../isobmff/tests/fixtures/f-multitrack.mp4")[..],
    ] {
        let pool = Budget::new(16 << 20).unwrap();
        let mut seekable = open_seekable(std::io::Cursor::new(file), &pool).unwrap();
        let mut pipe = open(file, &pool).unwrap();
        assert_eq!(
            pipe.reader().capabilities(),
            SourceCapabilities {
                length: None,
                random_access: false,
            }
        );
        let mut packets = 0;
        while let Some(expected) = seekable.next_packet().unwrap() {
            let packet = pipe.next_packet().unwrap().unwrap();
            assert_eq!(packet.track(), expected.track());
            assert_eq!(packet.pts(), expected.pts());
            assert_eq!(packet.dts(), expected.dts());
            assert_eq!(packet.payload(), expected.payload());
            packets += 1;
        }
        assert!(pipe.next_packet().unwrap().is_none());
        assert_eq!(packets, 12);
    }
}

#[test]
fn media_before_the_movie_is_refused_on_a_sequential_source() {
    // `FILE` holds `mdat` before `moov`: only a source that can go back reads it.
    let pool = Budget::new(16 << 20).unwrap();
    let mut seekable = open_seekable(std::io::Cursor::new(FILE), &pool).unwrap();
    assert!(seekable.next_packet().unwrap().is_some());
    let mut pipe = open(FILE, &pool).unwrap();
    assert_eq!(
        pipe.next_packet().unwrap_err(),
        Error::Unsupported("progressive MP4 needs front metadata")
    );
}
