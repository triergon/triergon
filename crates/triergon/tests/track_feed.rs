#![cfg(all(feature = "matroska", feature = "codecs"))]

use std::{env, fs::File, path::Path};
use triergon::session::{AudioSession, QueueLimits, SessionState, VideoSession};
use triergon::{Budget, ContainerReader, Error, MediaKind, PacketInfo, TrackFeed};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn a_feed_takes_only_its_own_track_and_only_a_codec_its_session_decodes() -> TestResult {
    let media = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/playback/tests/fixtures/mkv-feed/three-tracks.mkv");
    let pool = Budget::new(128 << 20)?;
    let mut source = triergon::open_seekable(File::open(media)?, &pool)?;
    let first = source.next_packet()?.ok_or("no packets")?;
    let reader = source.reader();
    let track = |kind| {
        (0..reader.track_count())
            .filter_map(|index| reader.track(index))
            .find(|track| track.kind() == kind)
            .ok_or("fixture track")
    };
    let (video_track, audio_track) = (track(MediaKind::Video)?, track(MediaKind::Audio)?);

    let mut video = VideoSession::new(QueueLimits::VIDEO);
    let mut audio = AudioSession::new(QueueLimits::AUDIO);
    assert_eq!(
        TrackFeed::video(&pool, audio_track, &mut video).err(),
        Some(Error::Unsupported("video track codec"))
    );
    assert_eq!(
        TrackFeed::audio(&pool, video_track, &mut audio).err(),
        Some(Error::Unsupported("audio track codec"))
    );
    assert_eq!(video.state(), SessionState::Idle);
    assert_eq!(audio.state(), SessionState::Idle);

    let mut video_feed = TrackFeed::first_video(&pool, reader, &mut video)?.ok_or("video")?;
    let mut audio_feed = TrackFeed::first_audio(&pool, reader, &mut audio)?.ok_or("audio")?;
    assert_eq!(video_feed.track(), video_track.id());
    assert_eq!(audio_feed.track(), audio_track.id());

    let (mut video_packets, mut audio_packets) = (0, 0);
    let mut packet = Some(first);
    while let Some(current) = packet.take().or(source.next_packet()?) {
        let is_video = current.track() == video_feed.track();
        let is_audio = current.track() == audio_feed.track();
        assert_eq!(video_feed.feed(&current, &mut video)?, is_video);
        assert_eq!(audio_feed.feed(&current, &mut audio)?, is_audio);
        video_packets += usize::from(is_video);
        audio_packets += usize::from(is_audio);
        while video.step(None) {}
        audio.pull(None, 0, &mut Default::default());
    }
    assert!(video_packets > 0 && audio_packets > 0);
    assert!(!matches!(video.state(), SessionState::Failed(_)));
    assert!(!matches!(audio.state(), SessionState::Failed(_)));
    Ok(())
}
