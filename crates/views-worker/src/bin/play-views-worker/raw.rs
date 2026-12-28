use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use triergon::mpegts::psi::DescriptorNamespace;
use triergon::render::ass::{Change, Frame, ImageKind};
use triergon::session::{Canvas, PcmBlock, Published};
use triergon::{Budget, Bytes, PacketInfo, RandomAccess};
use triergon_harness_protocol::md5;

use super::pipeline::{self, Observer, Options};
use triergon_harness_runner::{Operation, read_input};
use views_worker::{Result, Rows, number, require, view, words};

/// `[WxH [VIDEO_TRACK AUDIO_TRACK [atsc]]]`, a track `-` being the first that decodes.
fn options(arguments: &[&str]) -> Result<Options> {
    let track = |value: &str| -> Result<Option<usize>> {
        if value == "-" {
            return Ok(None);
        }
        Ok(Some(usize::try_from(number::<i32>(value)?)?))
    };
    let (size, video, audio, namespace) = match arguments {
        [] => ("1920x1080", None, None, DescriptorNamespace::Dvb),
        [size] => (*size, None, None, DescriptorNamespace::Dvb),
        [size, video, audio] => (
            *size,
            track(video)?,
            track(audio)?,
            DescriptorNamespace::Dvb,
        ),
        [size, video, audio, "atsc"] => (
            *size,
            track(video)?,
            track(audio)?,
            DescriptorNamespace::Atsc,
        ),
        _ => return Err("expected [WxH [VIDEO_TRACK AUDIO_TRACK [atsc]]]".into()),
    };
    let (width, height) = size.split_once('x').ok_or("invalid canvas")?;
    let canvas = Canvas::new(number(width)?, number(height)?)
        .filter(|canvas| canvas.width().max(canvas.height()) <= 8192)
        .ok_or("invalid canvas")?;
    Ok(Options {
        canvas,
        video,
        audio,
        namespace,
    })
}

/// Folds the packets, pictures and samples as rows of kind 1, 4 and 3.
impl Observer for Rows<'_> {
    fn packet(&mut self, index: usize, packet: &impl PacketInfo) -> Result {
        let base = packet.time_base();
        let data = packet.payload();
        let fields = words![
            index,
            base.numerator(),
            base.denominator(),
            packet.pts().unwrap_or(i64::MIN),
            packet.dts().unwrap_or(i64::MIN),
            packet.duration().unwrap_or(i64::MIN),
            packet.random_access() == RandomAccess::Sync,
            data.len()
        ];
        self.outcome.record(1, &fields, data);
        Ok(())
    }

    fn picture(&mut self, picture: &Published) -> Result {
        let pts = words![picture.pts.unwrap_or(i64::MIN)];
        self.row_as(4, &pts, &picture.rgba, || picture_line(picture))
    }

    fn pcm(&mut self, block: &PcmBlock) -> Result {
        self.print(|| pcm_line(block))?;
        let (samples, _) = block.samples.as_chunks::<2>();
        for &[left, right] in samples {
            let ([l0, l1], [r0, r1]) = (left.to_le_bytes(), right.to_le_bytes());
            self.outcome
                .record(3, &words![block.sample_rate], &[l0, l1, r0, r1]);
        }
        Ok(())
    }
}

/// Writes the packets, pictures, samples and subtitle images to files, and a line for
/// each picture and block to stdout.
struct Raw {
    video: BufWriter<File>,
    audio: BufWriter<File>,
    packets: BufWriter<File>,
    subtitles: Option<BufWriter<File>>,
}

impl Raw {
    fn flush(&mut self) -> io::Result<()> {
        self.video.flush()?;
        self.audio.flush()?;
        self.packets.flush()?;
        self.subtitles.as_mut().map_or(Ok(()), Write::flush)
    }
}

impl Observer for Raw {
    fn packet(&mut self, index: usize, packet: &impl PacketInfo) -> Result {
        let base = packet.time_base();
        let data = packet.payload();
        Ok(writeln!(
            self.packets,
            "{index} {}/{} {} {} {} {} {} {}",
            base.numerator(),
            base.denominator(),
            tick(packet.pts()),
            tick(packet.dts()),
            tick(packet.duration()),
            u8::from(packet.random_access() == RandomAccess::Sync),
            data.len(),
            md5::hex_digest(data),
        )?)
    }

    fn picture(&mut self, picture: &Published) -> Result {
        writeln!(io::stdout(), "{}", picture_line(picture))?;
        Ok(self.video.write_all(&picture.rgba)?)
    }

    fn pcm(&mut self, block: &PcmBlock) -> Result {
        writeln!(io::stdout(), "{}", pcm_line(block))?;
        for sample in &block.samples {
            self.audio.write_all(&sample.to_le_bytes())?;
        }
        Ok(())
    }

    fn subtitle(&mut self, now_ms: i64, frame: Frame<'_>) -> Result {
        let out = self.subtitles.as_mut().ok_or("missing subtitle output")?;
        let change = match frame.change {
            Change::None => 0,
            Change::Positions => 1,
            Change::Content => 2,
        };
        writeln!(out, "frame {now_ms} {change} {}", frame.images.len())?;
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
            )?;
            for row in image.rows() {
                out.write_all(b" ")?;
                triergon_harness_protocol::write_hex(out, row)?;
            }
            writeln!(out)?;
        }
        Ok(())
    }
}

fn picture_line(picture: &Published) -> String {
    format!("v {}", tick(picture.pts))
}

fn pcm_line(block: &PcmBlock) -> String {
    format!("a {} {}", block.sample_rate, block.samples.len() / 2)
}

fn tick(value: Option<i64>) -> String {
    value.map_or_else(|| "-".into(), |value| value.to_string())
}

const INPUT_POOL_BYTES: usize = 384 << 20;

pub(super) fn play<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let opts = options(arguments)?;
    let pool = Budget::new(INPUT_POOL_BYTES)?;
    let bytes = Bytes::copy_from_slice(&pool, input)?;
    view("play", move |rows| {
        pipeline::play_with(&pool, bytes.clone(), opts, rows)
    })
}

/// `play-raw`: play a file into one file per kind of output.
pub(super) fn command(_: &str, arguments: &[&str]) -> Result {
    let [file, video, audio, packets, arguments @ ..] = arguments else {
        return Err("usage: play-raw FILE VIDEO AUDIO PACKETS [WxH [VIDEO_TRACK AUDIO_TRACK [atsc]]] [--ass SCRIPT OUTPUT TIME...]".into());
    };
    let (arguments, subtitles) = match arguments.iter().position(|arg| *arg == "--ass") {
        Some(index) => {
            let (arguments, subtitles) = arguments.split_at(index);
            let [_, script, output, times @ ..] = subtitles else {
                return Err("expected --ass SCRIPT OUTPUT TIME...".into());
            };
            let times = times
                .iter()
                .map(|time| number(time))
                .collect::<Result<Vec<i64>>>()?;
            require(!times.is_empty(), "expected subtitle times in milliseconds")?;
            (arguments, Some((script, output, times)))
        }
        None => (arguments, None),
    };
    let opts = options(arguments)?;
    let input = read_input(OsStr::new(file))?;
    let create = |path: &str| File::create(path).map(BufWriter::new);
    let mut output = Raw {
        video: create(video)?,
        audio: create(audio)?,
        packets: create(packets)?,
        subtitles: subtitles
            .as_ref()
            .map(|(_, path, _)| create(path))
            .transpose()?,
    };
    let pool = Budget::new(INPUT_POOL_BYTES)?;
    let bytes = Bytes::try_from_vec(&pool, input).map_err(|refused| refused.error)?;
    let result = if let Some((script, _, times)) = subtitles {
        let script = Path::new(script);
        pipeline::play_with_subtitles(&pool, bytes, opts, script, &times, &mut output)
    } else {
        pipeline::play_with(&pool, bytes, opts, &mut output)
    };
    output.flush()?;
    result
}
