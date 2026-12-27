use std::{fs::File, io::Read, path::Path};
use triergon::{
    AnyReader, Budget, BudgetVec, Error, TrackFeed, open_seekable,
    render::ass::{Fonts, Frame, Options, Renderer, Script, Settings, Size, Timestamp},
    session::{AudioSession, Canvas, PcmBlock, Published, QueueLimits, SessionState, VideoSession},
};

const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;

pub(super) enum Presented<'a> {
    Picture(&'a Published),
    Pcm(&'a PcmBlock),
    Subtitles(Frame<'a>),
}

fn present_video(video: &mut VideoSession, present: &mut impl FnMut(Presented<'_>)) {
    while video.step(None) {
        if let Some(picture) = video.latest() {
            present(Presented::Picture(picture));
        }
    }
}

fn present_audio(audio: &mut AudioSession, present: &mut impl FnMut(Presented<'_>)) {
    let mut block = PcmBlock::default();
    // No clock and no lead: every decoded sample is due.
    audio.pull(None, 0, &mut block);
    if !block.samples.is_empty() {
        present(Presented::Pcm(&block));
    }
}

fn decode(
    pool: &Budget,
    media: &Path,
    present: &mut impl FnMut(Presented<'_>),
) -> Result<(), Box<dyn std::error::Error>> {
    let mut source = open_seekable(File::open(media)?, pool)?;
    if !matches!(source.reader(), AnyReader::Matroska(_)) {
        return Err(Error::Unsupported("unexpected playback container").into());
    }

    let canvas =
        Canvas::new(WIDTH as usize, HEIGHT as usize).ok_or(Error::Invalid("example canvas"))?;
    let mut video = VideoSession::with_canvas(QueueLimits::VIDEO, canvas);
    let mut audio = AudioSession::new(QueueLimits::AUDIO);
    // The track list is complete once the first packet arrives.
    let mut packet = source
        .next_packet()?
        .ok_or(Error::Invalid("no media packets"))?;
    let reader = source.reader();
    let mut video_feed = TrackFeed::first_video(pool, reader, &mut video)?
        .ok_or(Error::Unsupported("no decodable video track"))?;
    let mut audio_feed = TrackFeed::first_audio(pool, reader, &mut audio)?;

    loop {
        if video_feed.feed(&packet, &mut video)? {
            present_video(&mut video, present);
        } else if let Some(feed) = &mut audio_feed
            && feed.feed(&packet, &mut audio)?
        {
            present_audio(&mut audio, present);
        }
        let Some(next) = source.next_packet()? else {
            break;
        };
        packet = next;
    }

    video.end_of_stream();
    present_video(&mut video, present);
    audio.end_of_stream();
    // After end of stream a session leaves `Running` once its decoder is drained.
    while audio.state() == SessionState::Running {
        present_audio(&mut audio, present);
    }
    for state in [video.state(), audio.state()] {
        if let SessionState::Failed(error) = state {
            return Err(error.into());
        }
    }
    Ok(())
}

pub(super) fn play(
    media: &Path,
    subtitles: &Path,
    times: &[i64],
    mut present: impl FnMut(Presented<'_>),
) -> Result<(), Box<dyn std::error::Error>> {
    let pool = Budget::new(128 << 20)?;
    decode(&pool, media, &mut present)?;
    let options = Options {
        extract_fonts: true,
        ..Options::default()
    };
    let mut file = File::open(subtitles)?;
    let len = usize::try_from(file.metadata()?.len())?;
    let mut bytes = BudgetVec::try_filled(&pool, 0, len)?;
    file.read_exact(&mut bytes)?;
    let script = Script::parse(&pool, &bytes, &options)?;
    drop(bytes);
    let settings = Settings::new(Size::new(WIDTH, HEIGHT));
    let mut renderer = Renderer::new(&pool, &settings, &Fonts::default())?;
    for &time in times {
        let frame = renderer.render(&script, Timestamp::from_milliseconds(time))?;
        present(Presented::Subtitles(frame));
    }
    Ok(())
}
