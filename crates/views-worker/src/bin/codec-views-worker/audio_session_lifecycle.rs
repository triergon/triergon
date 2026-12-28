//! The session clock, discard and drain rules with caller-provided PCM.

use triergon::{Error, PacketInfo, RandomAccess, TimeBase, TrackId, Trim};
use triergon_codec::{AudioDecoder, AudioFrame, ChannelLayout, Concealment, Decoded, SampleFormat};
use triergon_harness_runner::{Operation, records::ABSENT};
use triergon_session::{
    AudioCodec, AudioSession, OnRefusal, PcmBlock, Planar, Planes, QueueLimits, SessionState,
    StreamSelection, VideoCodec, VideoSession,
};
use views_worker::{Result, Rows, require, view, words};

const RATE: u32 = 1000;
const MS: i64 = 1_000_000;
const REFUSED: Error = Error::Invalid("caller PCM refusal");

struct Packet<'a> {
    raw: &'a [u8],
    pts: i64,
    trim: Trim,
}

impl PacketInfo for Packet<'_> {
    fn track(&self) -> TrackId {
        TrackId(1)
    }
    fn payload(&self) -> &[u8] {
        self.raw
    }
    fn time_base(&self) -> TimeBase {
        TimeBase::MILLISECONDS
    }
    fn pts(&self) -> Option<i64> {
        Some(self.pts)
    }
    fn dts(&self) -> Option<i64> {
        None
    }
    fn duration(&self) -> Option<i64> {
        None
    }
    fn random_access(&self) -> RandomAccess {
        RandomAccess::Sync
    }
    fn trim(&self) -> Trim {
        self.trim
    }
}

struct CallerPcm {
    delay: usize,
    flush_error: bool,
    had_input: bool,
    report_conditions: bool,
}

impl CallerPcm {
    fn frame(out: &mut AudioFrame, values: &[u8], rate: u32) -> triergon::Result<()> {
        *out = AudioFrame {
            sample_rate: rate,
            layout: ChannelLayout::MONO,
            sample_format: SampleFormat::Float,
            samples_per_channel: values.len(),
            planes: vec![
                values
                    .iter()
                    .map(|&sample| f32::from(sample) / 256.0)
                    .collect(),
            ],
        };
        Ok(())
    }
}

impl AudioDecoder for CallerPcm {
    type Error = Error;

    fn decode(&mut self, unit: &[u8], out: &mut AudioFrame) -> triergon::Result<Decoded> {
        let ([scale @ (1 | 2)], data) = unit.split_at_checked(1).ok_or(REFUSED)? else {
            return Err(REFUSED);
        };
        Self::frame(out, data, u32::from(*scale) * RATE)?;
        self.had_input = true;
        let concealment = match (self.report_conditions, data.first()) {
            (true, Some(1)) => Concealment::DATA_MISSING,
            (true, Some(8)) => Concealment::CHECKSUM_FAILED,
            (true, Some(16)) => Concealment::EXTENSION_SKIPPED,
            _ => Concealment::default(),
        };
        Ok(Decoded {
            downmix: None,
            concealment,
        })
    }

    fn delay(&self) -> usize {
        self.delay
    }

    fn flush(&mut self, out: &mut AudioFrame) -> triergon::Result<()> {
        if self.flush_error {
            return Err(REFUSED);
        }
        if std::mem::take(&mut self.had_input) {
            Self::frame(out, &[251, 252], 2 * RATE)?;
        } else {
            out.clear();
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.had_input = false;
    }
}

fn block(rows: &mut Rows<'_>, kind: u64, consumed: usize, pcm: &PcmBlock<Planes>) -> Result {
    let [samples] = pcm.samples.planes.as_slice() else {
        return Err("expected mono PCM".into());
    };
    let bytes: Vec<_> = samples
        .iter()
        .map(|sample| (*sample * 256.0) as u8)
        .collect();
    require(
        samples
            .iter()
            .zip(&bytes)
            .all(|(sample, byte)| sample.to_bits() == (f32::from(*byte) / 256.0).to_bits()),
        "session changed a planar sample",
    )?;
    let conditions = [
        Concealment::DATA_MISSING,
        Concealment::CHECKSUM_FAILED,
        Concealment::EXTENSION_SKIPPED,
    ]
    .into_iter()
    .enumerate()
    .map(|(bit, condition)| u64::from(pcm.concealment.contains(condition)) << bit)
    .sum::<u64>();
    let pts = pcm.pts.map_or(ABSENT, |pts| pts as u64);
    let count = pcm.samples.samples_per_channel();
    let fields = words![consumed, pcm.sample_rate, pts, count, conditions];
    rows.row_with(kind, &fields, &bytes)
}

fn lifecycle(input: &[u8], rows: &mut Rows<'_>) -> Result {
    let mut session = AudioSession::with_form(
        QueueLimits {
            units: 2,
            bytes: 10,
            unit_bytes: 5,
        },
        Planar,
    );
    require(
        session.feed(&input[..5], None) == Err(Error::Closed),
        "an unloaded audio lane accepts a unit",
    )?;
    session.load(Some(
        CallerPcm {
            delay: 6,
            flush_error: false,
            had_input: false,
            report_conditions: true,
        }
        .boxed(),
    ));
    for (raw, pts, trim) in [
        (
            &input[..5],
            0,
            Trim {
                start: Some(6),
                end: None,
            },
        ),
        (
            &input[5..10],
            20,
            Trim {
                start: None,
                end: Some(1),
            },
        ),
    ] {
        session.feed_packet(&Packet { raw, pts, trim })?;
    }
    let after = &input[10..];
    require(
        matches!(session.feed(after, None), Err(Error::Backpressure(_))),
        "an occupied audio queue accepted another unit",
    )?;
    let mut pcm = PcmBlock::default();
    require(
        session.pull(Some(17 * MS - 1), 3 * MS, &mut pcm) == 1
            && pcm.samples.samples_per_channel() == 0,
        "audio ignored lead or leaked completely discarded samples",
    )?;
    session.feed(after, None)?;
    let consumed = session.pull(Some(17 * MS), 3 * MS, &mut pcm);
    block(rows, 1, consumed, &pcm)?;
    require(
        session.pull(None, 0, &mut pcm) == 0,
        "audio lost the carried block while the output was occupied",
    )?;
    let mut later = PcmBlock::default();
    let consumed = session.pull(None, 0, &mut later);
    block(rows, 2, consumed, &later)?;
    session.end_of_stream();
    require(
        session.feed(after, None) == Err(Error::Invalid("decode lane has ended"))
            && session.pull(None, 0, &mut later) == 0
            && later.samples.samples_per_channel() == 4,
        "the drain displaced occupied output or admitted later input",
    )?;
    let mut drained = PcmBlock::default();
    let consumed = session.pull(None, 0, &mut drained);
    block(rows, 3, consumed, &drained)?;
    require(
        session.state() == SessionState::Ended && session.refusals() == 0,
        "a drained block did not end the lane",
    )?;
    session.flush();
    require(
        session.state() == SessionState::Starved,
        "stop removed the audio decoder",
    )?;
    session.end_of_stream();
    let mut empty = PcmBlock::default();
    require(
        session.pull(None, 0, &mut empty) == 0 && empty.samples.samples_per_channel() == 0,
        "stop retained prior drain state",
    )?;
    session.load(None);
    require(
        session.state() == SessionState::Idle && session.feed(after, None) == Err(Error::Closed),
        "unload retained queued audio",
    )?;
    rows.row(4, &[session.generation()])
}

fn refusals(input: &[u8], rows: &mut Rows<'_>) -> Result {
    let limits = QueueLimits::AUDIO;
    for (mode, policy) in [(0, OnRefusal::Fail), (1, OnRefusal::Skip)] {
        let mut lane = AudioSession::with_form(limits, Planar).on_refusal(policy);
        lane.load(Some(
            CallerPcm {
                delay: 0,
                flush_error: true,
                had_input: false,
                report_conditions: false,
            }
            .boxed(),
        ));
        lane.feed(&[0, 0], Some(0))?;
        lane.feed(&input[..5], Some(10 * MS))?;
        lane.end_of_stream();
        let mut pcm = PcmBlock::default();
        let consumed = lane.pull(None, 0, &mut pcm);
        if policy == OnRefusal::Fail {
            require(
                lane.state() == SessionState::Failed(REFUSED)
                    && pcm.samples.samples_per_channel() == 0,
                "fatal decoder refusal published later audio",
            )?;
        } else {
            require(
                lane.state() == SessionState::Ended,
                "skip policy refused the whole lane",
            )?;
            block(rows, 6, consumed, &pcm)?;
        }
        require(
            lane.last_refusal() == Some(REFUSED),
            "the session lost its last typed refusal",
        )?;
        rows.row(5, &words![mode, consumed, lane.refusals()])?;
        lane.flush();
        require(
            lane.refusals() == 0 && lane.last_refusal().is_none(),
            "stop kept diagnostics from the old generation",
        )?;
        lane.end_of_stream();
        let expected = if policy == OnRefusal::Fail {
            SessionState::Failed(REFUSED)
        } else {
            SessionState::Ended
        };
        require(
            lane.state() == expected
                && lane.refusals() == 1
                && lane.last_refusal() == Some(REFUSED),
            "the same policy did not govern a drain-only error",
        )?;
        rows.row(7, &[mode, lane.refusals(), lane.generation()])?;
    }

    let mut audio = AudioSession::new(limits);
    let mut video = VideoSession::new(QueueLimits::VIDEO);
    let before = (audio.generation(), video.generation());
    let refused = StreamSelection {
        video: Some(VideoCodec::H264),
        audio: Some(AudioCodec::Opus),
    };
    require(
        refused.load(&mut video, &mut audio, &[]).is_err()
            && (audio.generation(), video.generation()) == before,
        "a refused audio configuration changed the stream",
    )?;
    let selection = StreamSelection {
        video: Some(VideoCodec::H264),
        audio: Some(AudioCodec::Aac),
    };
    selection.load(&mut video, &mut audio, &[])?;
    require(
        audio.state() == SessionState::Starved && video.state() == SessionState::Starved,
        "the admitted stream did not load both sessions",
    )?;
    rows.row(8, &[audio.generation(), video.generation()])
}

pub(super) fn prepare<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    require(
        input.len() == 15 && input[0] == 1 && input[5] == 1 && input[10] == 2,
        "the lifecycle control needs three four-sample units",
    )?;
    let run = match arguments {
        ["lifecycle"] => lifecycle,
        ["refusals"] => refusals,
        _ => return Err("expected lifecycle or refusals".into()),
    };
    view("audio-session-lifecycle", move |rows| run(input, rows))
}
