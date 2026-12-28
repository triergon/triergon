#![cfg(feature = "matroska")]

use std::{
    env,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::{self, Command},
};
use triergon::render::ass::{Change, Frame, ImageKind};

#[path = "../examples/play/consumer.rs"]
mod consumer;
use consumer::Presented;

type TestResult = Result<(), Box<dyn std::error::Error>>;
const CANVAS_BYTES: usize = 640 * 360 * 4;
const TIMES: [i64; 2] = [500, 1000];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn media(root: &Path) -> PathBuf {
    root.join("crates/playback/tests/fixtures/mkv-feed/three-tracks.mkv")
}

#[test]
fn a_matroska_file_decodes_and_an_ass_script_draws() -> TestResult {
    let root = root();
    let script = root.join("harness/fixtures/ass-render/decorations-orientation.ass");
    let (mut pictures, mut samples) = (0, 0);
    let mut visible = Vec::new();
    consumer::play(&media(&root), &script, &TIMES, |output| match output {
        Presented::Picture(picture) => {
            assert_eq!(picture.rgba.len(), CANVAS_BYTES);
            pictures += 1;
        }
        Presented::Pcm(block) => {
            assert_eq!(block.sample_rate, 48_000);
            samples += block.samples.len() / 2;
        }
        Presented::Subtitles(frame) => visible.push(
            frame
                .images
                .iter()
                .any(|image| image.rows().flatten().any(|&alpha| alpha != 0)),
        ),
    })?;
    assert_eq!(pictures, 8);
    assert!(samples >= 48_000);
    assert_eq!(visible, [true, false]);
    Ok(())
}

struct ReferenceOutputs(PathBuf);

impl ReferenceOutputs {
    fn create() -> std::io::Result<Self> {
        let directory = env::temp_dir().join(format!("triergon-play-{}", process::id()));
        fs::create_dir(&directory)?;
        Ok(Self(directory))
    }
}

impl Drop for ReferenceOutputs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn subtitle_record(out: &mut String, now: i64, frame: Frame<'_>) {
    let change = match frame.change {
        Change::None => 0,
        Change::Positions => 1,
        Change::Content => 2,
    };
    writeln!(out, "frame {now} {change} {}", frame.images.len()).unwrap();
    for image in frame.images {
        let kind = match image.kind {
            ImageKind::Fill => 0,
            ImageKind::Border => 1,
            ImageKind::Shadow => 2,
            ImageKind::Background => 3,
        };
        write!(
            out,
            "image {kind} {} {} {} {} {:08x}",
            image.x,
            image.y,
            image.width(),
            image.height(),
            image.colour.0
        )
        .unwrap();
        for row in image.rows() {
            out.push(' ');
            for byte in row {
                write!(out, "{byte:02x}").unwrap();
            }
        }
        out.push('\n');
    }
}

#[test]
#[ignore = "requires the prepared media and subtitle reference workers"]
fn the_example_matches_picture_pcm_and_subtitle_output_at_640_by_360() -> TestResult {
    let root = root();
    let input = media(&root);
    let reference_dir = ReferenceOutputs::create()?;
    let authored = fs::read_to_string(
        root.join("harness/fixtures/ass-render/decorations-orientation-example.ass"),
    )?;
    let script = reference_dir.0.join("overlay.ass");
    // Both renderers use the script's embedded face, without default fonts.
    let overlay: String = authored
        .split_inclusive('\n')
        .filter(|line| {
            !line.starts_with(";@default-family ") && !line.starts_with(";@default-font ")
        })
        .collect();
    fs::write(&script, overlay)?;
    let [video, audio, packets] =
        ["video.rgba", "audio.s16", "packets.txt"].map(|name| reference_dir.0.join(name));
    let reference = Command::new(
        env::var_os("TRIERGON_PLAY_MEDIA_REFERENCE")
            .ok_or("set TRIERGON_PLAY_MEDIA_REFERENCE to the prepared media worker")?,
    )
    .arg("play-raw")
    .arg(&input)
    .arg(&video)
    .arg(&audio)
    .arg(&packets)
    .args(["640x360", "0", "1"])
    .output()?;
    assert!(
        reference.status.success(),
        "{}",
        String::from_utf8_lossy(&reference.stderr)
    );
    let subtitles = Command::new(
        env::var_os("TRIERGON_PLAY_SUBTITLE_REFERENCE")
            .ok_or("set TRIERGON_PLAY_SUBTITLE_REFERENCE to the prepared subtitle worker")?,
    )
    .arg("ass-render-dump")
    .arg(&script)
    .arg("script")
    .arg(root.join(".research/fonts/files"))
    .args(["640", "360", "640", "360"])
    .output()?;
    assert!(
        subtitles.status.success(),
        "{}",
        String::from_utf8_lossy(&subtitles.stderr)
    );
    assert!(!String::from_utf8_lossy(&subtitles.stderr).contains("host-dependent"));

    let reference_output = std::str::from_utf8(&reference.stdout)?;
    let mut reference_pts = reference_output
        .lines()
        .filter_map(|row| row.strip_prefix("v "))
        .map(str::parse::<i64>);
    let mut picture_count = 0;
    let reference_video = fs::read(video)?;
    assert_eq!(reference_video.len(), 8 * CANVAS_BYTES);
    let mut pcm = Vec::new();
    let mut images = String::new();
    let mut times = TIMES.into_iter();
    consumer::play(&input, &script, &TIMES, |output| match output {
        Presented::Picture(picture) => {
            let start = picture_count * CANVAS_BYTES;
            let reference = reference_video
                .get(start..start + CANVAS_BYTES)
                .expect("unexpected additional picture");
            let first = picture.rgba.iter().zip(reference).position(|(a, b)| a != b);
            assert_eq!(picture.rgba.len(), CANVAS_BYTES);
            assert_eq!(first, None, "picture {picture_count} first differing byte");
            assert_eq!(picture.pts, Some(reference_pts.next().unwrap().unwrap()));
            picture_count += 1;
        }
        Presented::Pcm(block) => {
            assert_eq!(block.sample_rate, 48_000);
            pcm.extend_from_slice(&block.samples);
        }
        Presented::Subtitles(frame) => subtitle_record(&mut images, times.next().unwrap(), frame),
    })?;
    assert_eq!(picture_count, 8);
    assert!(reference_pts.next().is_none());
    assert_eq!(times.next(), None);

    let reference_audio = fs::read(audio)?;
    // The source clock places the reference's first AAC frame at −333,333 ns.
    // At 48 kHz, 16 stereo frames precede the presentation origin.
    let (reference_samples, remainder) = reference_audio[16 * 4..].as_chunks::<2>();
    assert!(remainder.is_empty());
    assert_eq!(pcm.len(), reference_samples.len());
    for (index, (actual, expected)) in pcm.into_iter().zip(reference_samples).enumerate() {
        assert!(
            actual.abs_diff(i16::from_le_bytes(*expected)) <= 1,
            "PCM sample {index} differs"
        );
    }
    assert!(images.lines().any(|line| line.starts_with("image ")));
    let expected = std::str::from_utf8(&subtitles.stdout)?;
    assert_eq!(images.lines().count(), expected.lines().count());
    let first = images
        .lines()
        .zip(expected.lines())
        .position(|(a, b)| a != b);
    assert_eq!(first, None, "first differing subtitle record");
    assert!(
        images.as_bytes() == subtitles.stdout,
        "subtitle record encoding differs"
    );
    Ok(())
}
