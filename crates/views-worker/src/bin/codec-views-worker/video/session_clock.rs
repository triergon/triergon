//! Compare clocked session publication with the coded input and unclocked canvas.

use std::collections::BTreeMap;
use std::sync::Arc;

use triergon::framing::nal::Codec;
use triergon::{Budget, Error};
use triergon_harness_runner::Operation;
use triergon_session::{
    Canvas, OnRefusal, QueueLimits, SessionState, VideoCodec, VideoSession, video_decoder,
    video_decoder_in,
};
use views_worker::{Result, Rows, number, require, view, words};

const START: i64 = -4_000_000;
const PERIOD: i64 = 3_000_000;
const RESTART: i64 = 100_000_000;

fn data<'a>(
    input: &'a [u8],
    codec: Codec,
    positions: &BTreeMap<u64, i64>,
) -> Result<Vec<(i64, &'a [u8])>> {
    let mut data = Vec::new();
    if let Some(error) = super::units(input, codec, |unit| {
        let start = usize::try_from(unit.range.start)?;
        let end = usize::try_from(unit.range.end)?;
        let pts = *positions
            .get(&unit.range.start)
            .ok_or_else(|| format!("unmapped access unit at {start}"))?;
        data.push((
            pts,
            input.get(start..end).ok_or("access unit exceeds source")?,
        ));
        Ok(())
    })? {
        return Err(error.into());
    }
    require(
        data.len() == positions.len(),
        "picture positions do not describe the entire source",
    )?;
    Ok(data)
}

fn enqueue(
    session: &mut VideoSession,
    units: &[(i64, &[u8])],
    reset: i64,
    bounded: bool,
) -> Result {
    for (pts, data) in units {
        session.feed(data, Some(pts + reset))?;
    }
    require(
        !bounded
            || matches!(
                session.feed(units[0].1, Some(units[0].0)),
                Err(Error::Backpressure(_))
            ),
        "a full video queue accepted another access unit",
    )?;
    session.end_of_stream();
    require(
        session.feed(units[0].1, Some(units[0].0)) == Err(Error::Invalid("decode lane has ended")),
        "new input entered after end of stream",
    )
}

fn produce(
    input: &[u8],
    coding: (Codec, VideoCodec),
    canvas: Canvas,
    positions: &BTreeMap<u64, i64>,
    rows: &mut Rows<'_>,
) -> Result {
    let (codec, video) = coding;
    let units = data(input, codec, positions)?;
    let mut plain = VideoSession::with_canvas(QueueLimits::VIDEO, canvas);
    plain.load(Some(video_decoder(video)));
    enqueue(&mut plain, &units, 0, false)?;
    let mut canvases = Vec::new();
    while plain.step(None) {
        let picture = plain
            .latest()
            .ok_or("unclocked session did not publish a picture")?;
        require(
            picture.rgba.len() == canvas.bytes(),
            "unclocked session published the wrong canvas",
        )?;
        canvases.push((picture.pts, picture.rgba.clone()));
    }
    require(
        plain.state() == SessionState::Ended && canvases.len() == units.len(),
        "unclocked session did not publish all pictures",
    )?;

    let pool = Budget::new(64 << 20)?;
    let limits = QueueLimits {
        units: units.len(),
        ..QueueLimits::VIDEO
    };
    let mut clocked = VideoSession::with_canvas(limits, canvas);
    require(
        clocked.state() == SessionState::Idle && clocked.feed(&[0], None) == Err(Error::Closed),
        "an unloaded lane accepted a packet",
    )?;
    clocked.load(Some(video_decoder_in(video, &pool)));
    enqueue(&mut clocked, &units, 0, true)?;

    for (index, (expected_pts, baseline)) in canvases.iter().enumerate() {
        let pts = expected_pts.ok_or("unclocked decoder lost an input timestamp")?;
        let prior = clocked.latest().map(|picture| picture.sequence);
        if clocked.step(Some(pts - 1))
            || clocked.latest().map(|picture| picture.sequence) != prior
            || clocked.state() != SessionState::Running
            || !clocked.step(Some(pts))
        {
            return Err(format!("picture {index} did not respect its publication clock").into());
        }
        let picture = clocked.latest().ok_or("no released picture")?;
        if picture.rgba.len() != clocked.canvas().bytes()
            || picture.rgba.as_ref() != baseline.as_ref()
        {
            return Err(format!("clocked picture {index} changed its canvas").into());
        }
        let pts = picture.pts.ok_or("clocked picture PTS absent")?;
        let (width, height) = (clocked.canvas().width(), clocked.canvas().height());
        rows.row(
            1,
            &words![picture.sequence, picture.generation, pts, width, height],
        )?;
    }
    require(
        !clocked.step(None)
            && clocked.state() == SessionState::Ended
            && clocked.refusals() == 0
            && clocked.last_refusal().is_none(),
        "the clocked lane did not finish cleanly",
    )?;

    let old = clocked
        .latest()
        .ok_or("latest picture missing at EOF")?
        .clone();
    clocked.flush();
    require(
        clocked.state() == SessionState::Starved
            && clocked
                .latest()
                .is_some_and(|picture| Arc::ptr_eq(&old.rgba, &picture.rgba)),
        "flush discarded the on-screen picture",
    )?;
    enqueue(&mut clocked, &units, RESTART, true)?;
    let next = START + RESTART;
    require(
        !clocked.step(Some(next - 1)) && clocked.step(Some(next)),
        "the restarted lane ignored the new clock",
    )?;
    let picture = clocked
        .latest()
        .ok_or("restart did not publish a picture")?;
    require(
        picture.rgba.as_ref() == canvases[0].1.as_ref(),
        "the restarted lane changed the first picture",
    )?;
    let pts = picture.pts.ok_or("restart picture PTS absent")?;
    rows.row(2, &words![picture.sequence, picture.generation, pts])?;
    clocked.load(None);
    require(
        clocked.state() == SessionState::Idle
            && clocked.latest().is_none()
            && clocked.feed(units[0].1, Some(next)) == Err(Error::Closed),
        "stop kept the previous timeline or picture",
    )?;
    rows.row(3, &[clocked.generation()])?;
    refusal(video, codec, &units, canvas, canvases[0].1.as_ref(), rows)
}

fn refusal(
    video: VideoCodec,
    codec: Codec,
    units: &[(i64, &[u8])],
    canvas: Canvas,
    first_rgba: &[u8],
    rows: &mut Rows<'_>,
) -> Result {
    let invalid = match codec {
        Codec::Avc => &[0, 0, 1, 0xe5, 0x80][..],
        Codec::Hevc => &[0, 0, 1, 0x26, 1, 0xa0][..],
    };
    let mut failed = VideoSession::new(QueueLimits::VIDEO);
    failed.load(Some(video_decoder(video)));
    require(
        failed.canvas() == Canvas::default()
            && failed.feed(&[], None) == Err(Error::Invalid("empty access unit")),
        "invalid default canvas or empty access-unit admission",
    )?;
    failed.feed(invalid, None)?;
    require(
        !failed.step(None) && failed.refusals() == 1 && failed.latest().is_none(),
        "a malformed NAL entered the visible timeline",
    )?;
    let SessionState::Failed(error @ Error::Invalid(_)) = failed.state() else {
        return Err(format!("malformed NAL returned {:?}", failed.state()).into());
    };
    require(
        failed.last_refusal() == Some(error),
        "fail policy lost the typed decoder error",
    )?;
    rows.row(4, &[failed.refusals()])?;

    let mut skipping =
        VideoSession::with_canvas(QueueLimits::VIDEO, canvas).on_refusal(OnRefusal::Skip);
    skipping.load(Some(video_decoder(video)));
    skipping.feed(invalid, None)?;
    enqueue(&mut skipping, units, 0, false)?;
    require(
        skipping.step(Some(START))
            && skipping.refusals() == 1
            && skipping.last_refusal() == Some(error)
            && skipping
                .latest()
                .is_some_and(|picture| picture.rgba.as_slice() == first_rgba),
        "skip policy did not preserve the first valid picture or refusal",
    )?;
    rows.row(5, &[skipping.refusals()])
}

pub(crate) fn prepare<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let [codec, width, height, positions] = arguments else {
        return Err("expected AVC|HEVC WIDTH HEIGHT PICTURE_POSITIONS".into());
    };
    let coding = match *codec {
        "avc" => (Codec::Avc, VideoCodec::H264),
        "hevc" => (Codec::Hevc, VideoCodec::Hevc),
        _ => return Err("unknown session codec".into()),
    };
    let canvas = Canvas::new(number(width)?, number(height)?).ok_or("invalid canvas geometry")?;
    let positions = positions
        .split(',')
        .enumerate()
        .map(|(index, value)| {
            let position = number(value)?;
            let index = i64::try_from(index)?;
            let pts = index
                .checked_mul(PERIOD)
                .and_then(|ticks| ticks.checked_add(START))
                .ok_or("picture timestamp overflow")?;
            Ok((position, pts))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    require(!positions.is_empty(), "empty picture position list")?;
    view("video-session-clock", move |rows| {
        produce(input, coding, canvas, &positions, rows)
    })
}
