use std::{fs::File, io::Read, path::Path};
use triergon::{
    AnyReader, Budget, BudgetVec, Error, MediaDecoder, Output, open_seekable,
    render::ass::{Fonts, Frame, Options, Renderer, Script, Settings, Size, Timestamp},
    session::{AudioSession, Canvas, PcmBlock, Published, QueueLimits, VideoSession},
};

const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;

pub(super) enum Presented<'a> {
    Picture(&'a Published),
    Pcm(&'a PcmBlock),
    Subtitles(Frame<'a>),
}

fn decode(
    pool: &Budget,
    media: &Path,
    present: &mut impl FnMut(Presented<'_>),
) -> Result<(), Box<dyn std::error::Error>> {
    let source = open_seekable(File::open(media)?, pool)?;
    if !matches!(source.reader(), AnyReader::Matroska(_)) {
        return Err(Error::Unsupported("unexpected playback container").into());
    }
    let canvas =
        Canvas::new(WIDTH as usize, HEIGHT as usize).ok_or(Error::Misuse("example canvas"))?;
    let mut media = MediaDecoder::with_sessions(
        source,
        pool,
        VideoSession::with_canvas(QueueLimits::VIDEO, canvas),
        AudioSession::new(QueueLimits::AUDIO),
    );
    while let Some(output) = media.next_output()? {
        present(match output {
            Output::Picture(picture) => Presented::Picture(picture),
            Output::Pcm(block) => Presented::Pcm(block),
        });
    }
    if media.video_track().is_none() {
        return Err(Error::Unsupported("no decodable video track").into());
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
