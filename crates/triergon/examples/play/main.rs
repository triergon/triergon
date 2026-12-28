#![forbid(unsafe_code)]

//! Decode a Matroska file and render a separate ASS script at a time in milliseconds.

use std::{env, path::Path};

mod consumer;
use consumer::Presented;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [media, subtitles, time] = args.as_slice() else {
        return Err("usage: play MEDIA.mkv SUBTITLES.ass TIME_MS".into());
    };
    let time = time.to_str().ok_or("TIME_MS must be an integer")?.parse()?;
    let (mut pictures, mut rgba, mut samples, mut rate, mut images) = (0, 0, 0, 0, 0);
    consumer::play(
        Path::new(media),
        Path::new(subtitles),
        &[time],
        |output| match output {
            Presented::Picture(picture) => {
                pictures += 1;
                rgba = picture.rgba.len();
            }
            Presented::Pcm(block) => {
                samples += block.samples.len() / 2;
                rate = block.sample_rate;
            }
            Presented::Subtitles(frame) => {
                images = frame
                    .images
                    .iter()
                    .filter(|image| image.rows().flatten().any(|&alpha| alpha != 0))
                    .count();
            }
        },
    )?;
    println!(
        "{pictures} video frames ({rgba} RGBA bytes in the last), {samples} audio sample frames at {rate} Hz, {images} subtitle images",
    );
    Ok(())
}
