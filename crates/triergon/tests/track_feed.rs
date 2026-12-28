#![cfg(all(feature = "matroska", feature = "codecs"))]

use std::{env, fs::File, path::Path};
use triergon::session::{AudioSession, PcmBlock, QueueLimits, SessionState, VideoSession};
use triergon::{
    Budget, ContainerReader, Error, MediaDecoder, MediaKind, Output, PacketInfo, SeekPolicy,
    SeekRequest, Time, TrackFeed,
};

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
        audio.pull(None, 0, &mut PcmBlock::default());
    }
    assert!(video_packets > 0 && audio_packets > 0);
    assert!(!matches!(video.state(), SessionState::Failed(_)));
    assert!(!matches!(audio.state(), SessionState::Failed(_)));
    Ok(())
}

#[test]
fn a_media_decoder_yields_every_picture_and_all_pcm_then_ends() -> TestResult {
    let media = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/playback/tests/fixtures/mkv-feed/three-tracks.mkv");
    let pool = Budget::new(128 << 20)?;
    let mut media = MediaDecoder::new(triergon::open_seekable(File::open(media)?, &pool)?, &pool);
    assert_eq!((media.video_track(), media.audio_track()), (None, None));
    let (mut pictures, mut samples, mut rate) = (0, 0, 0);
    while let Some(output) = media.next_output()? {
        match output {
            Output::Picture(picture) => {
                assert!(!picture.rgba.is_empty());
                pictures += 1;
            }
            Output::Pcm(block) => {
                assert!(!block.samples.is_empty());
                samples += block.samples.len() / 2;
                rate = block.sample_rate;
            }
        }
    }
    assert_eq!(pictures, 8);
    assert_eq!(rate, 48_000);
    assert!(samples >= 48_000);
    assert!(media.video_track().is_some() && media.audio_track().is_some());
    assert!(media.next_output()?.is_none());
    Ok(())
}

#[test]
fn a_media_decoder_decodes_again_from_a_seek_after_the_end() -> TestResult {
    let media = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/playback/tests/fixtures/mkv-feed/three-tracks.mkv");
    let pool = Budget::new(128 << 20)?;
    let mut media = MediaDecoder::new(triergon::open_seekable(File::open(media)?, &pool)?, &pool);
    let pictures = |media: &mut MediaDecoder<_, _>| -> triergon::Result<usize> {
        let mut count = 0;
        while let Some(output) = media.next_output()? {
            count += usize::from(matches!(output, Output::Picture(_)));
        }
        Ok(count)
    };
    assert_eq!(pictures(&mut media)?, 8);
    media.seek(SeekRequest {
        track: media.video_track().ok_or("video track")?,
        target: Time::new(0, 1)?,
        policy: SeekPolicy::PreviousRandomAccess,
    })?;
    assert_eq!(pictures(&mut media)?, 8);
    Ok(())
}

#[test]
fn a_media_decoder_restarts_from_a_seek_in_mid_stream() -> TestResult {
    let media = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/playback/tests/fixtures/mkv-feed/three-tracks.mkv");
    let pool = Budget::new(128 << 20)?;
    let mut media = MediaDecoder::new(triergon::open_seekable(File::open(media)?, &pool)?, &pool);
    let mut early = 0;
    while early < 3 {
        let output = media.next_output()?.ok_or("three pictures")?;
        early += usize::from(matches!(output, Output::Picture(_)));
    }
    media.seek(SeekRequest {
        track: media.video_track().ok_or("video track")?,
        target: Time::new(0, 1)?,
        policy: SeekPolicy::PreviousRandomAccess,
    })?;
    let (mut pictures, mut samples) = (0, 0);
    while let Some(output) = media.next_output()? {
        match output {
            Output::Picture(_) => pictures += 1,
            Output::Pcm(block) => samples += block.samples.len() / 2,
        }
    }
    assert_eq!(
        pictures, 8,
        "every picture again, none left over from before the seek"
    );
    assert!(samples >= 48_000);
    Ok(())
}

/// A source whose transport fails after `left` bytes.
struct FailsAfter<R> {
    inner: R,
    left: usize,
}

impl<R: std::io::Read> std::io::Read for FailsAfter<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.left == 0 {
            return Err(std::io::ErrorKind::ConnectionReset.into());
        }
        let count = buffer.len().min(self.left);
        let read = self.inner.read(&mut buffer[..count])?;
        self.left -= read;
        Ok(read)
    }
}

#[test]
fn a_media_decoder_repeats_its_error_on_every_later_call() -> TestResult {
    let media = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/playback/tests/fixtures/mkv-feed/three-tracks.mkv");
    let pool = Budget::new(128 << 20)?;
    let source = FailsAfter {
        inner: File::open(media)?,
        left: 8192,
    };
    let mut media = MediaDecoder::new(triergon::open(source, &pool)?, &pool);
    let error = loop {
        match media.next_output() {
            Ok(Some(_)) => {}
            Ok(None) => return Err("the source failed, it did not end".into()),
            Err(error) => break error,
        }
    };
    assert_eq!(error, Error::Io(std::io::ErrorKind::ConnectionReset));
    for _ in 0..3 {
        assert_eq!(media.next_output().err(), Some(error));
    }
    Ok(())
}
