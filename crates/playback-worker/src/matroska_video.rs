//! Matroska video startup and seek through the playback engine: open a preloaded
//! seekable input with the immutable seek index, discover the streams, optionally
//! drain to the end and seek the video track, bind it to its AVC or HEVC feed and
//! fold every delivered video packet with its native clock.
//!
//! The input is a capsule: an 8-byte magic, the operation kind (startup, seek, or
//! seek after draining) and the seek target in milliseconds, then the Matroska file.

use crate::matroska::{AVC_AAC, HEVC_DOLBY, WORK, ready};
use crate::packet_fold::Work;
use crate::runner::{Invocation, Result, measure};
use std::sync::atomic::AtomicBool;
use triergon_bridge::matroska::{
    MatroskaAvcClock, MatroskaCompactDiscovery, MatroskaDiscoveryLimits, MatroskaDiscoveryStep,
    MatroskaFeedSetup, MatroskaHevcClock, MatroskaHevcDolbyFeed, MatroskaHevcDolbySetup,
    MatroskaPacketTiming, MatroskaTrackFeed, MatroskaVideoSeekGate,
};
use triergon_core::{
    Budget, Bytes, SourceId, Time, WorkBudget,
    container::{MediaKind, TrackInfo},
};
use triergon_harness_protocol::digest::{fold, signed};
use triergon_matroska::{Event as MkvEvent, Reader};
use triergon_playback::{
    ByteSource, Engine, Event, Output, PlayerPolicy, Progress, Selection, SourceOwner, TrackKey,
};

pub const PREFIX: &str = "feed-";
const OPERATION: &str = "matroska-video-session";
const QUANTUM: usize = 4096;
const HEADER: usize = 17;

#[derive(Clone, Copy)]
enum Operation {
    Startup,
    Seek { milliseconds: i64, drain: bool },
}

impl Operation {
    /// The operation recorded in a capsule header.
    fn from_header(header: &[u8]) -> Option<Self> {
        if header.len() < HEADER || !header.starts_with(b"SMVCL001") {
            return None;
        }
        let milliseconds = i64::from_be_bytes(header[9..HEADER].try_into().ok()?);
        match header[8] {
            0 => Some(Self::Startup),
            kind @ (1 | 2) => Some(Self::Seek {
                milliseconds,
                drain: kind == 2,
            }),
            _ => None,
        }
    }
}

/// Packets, payload bytes and the digest of one session: PTS, DTS, duration and
/// size, then the payload as little-endian words, the last one zero-padded.
impl Work<()> {
    fn matroska_packet(&mut self, timing: MatroskaPacketTiming, data: &[u8]) {
        self.packets += 1;
        self.bytes += data.len() as u64;
        fold(&mut self.digest, signed(timing.pts_ns.unwrap_or(i64::MIN)));
        fold(&mut self.digest, signed(timing.dts_ns.unwrap_or(i64::MIN)));
        fold(&mut self.digest, timing.duration_ns.unwrap_or(0));
        fold(&mut self.digest, data.len() as u64);
        let chunks = data.chunks_exact(8);
        let tail = chunks.remainder();
        for chunk in chunks {
            fold(
                &mut self.digest,
                u64::from_le_bytes(chunk.try_into().expect("an 8-byte chunk")),
            );
        }
        if !tail.is_empty() {
            let mut chunk = [0; 8];
            chunk[..tail.len()].copy_from_slice(tail);
            fold(&mut self.digest, u64::from_le_bytes(chunk));
        }
    }
}

enum Feed {
    Avc(MatroskaTrackFeed),
    Hevc(MatroskaHevcDolbyFeed),
}

enum TimedFeed<'a> {
    Avc(&'a MatroskaTrackFeed, MatroskaAvcClock<'a>),
    Hevc(&'a MatroskaHevcDolbyFeed, MatroskaHevcClock<'a>),
}

/// Discover, optionally seek, and fold one video session from the validated corpus.
// Propagating session errors through the runner cost up to +2.92% on the Matroska video workloads.
fn session(pool: &Budget, raw: &Bytes, operation: Operation) -> Work<()> {
    let cancel = AtomicBool::new(false);
    let id = SourceId(31);
    let reader = Reader::with_options(
        pool,
        id,
        triergon_matroska::ReaderOptions::for_immutable(
            raw.clone(),
            triergon_matroska::Limits::default(),
            QUANTUM,
        ),
    )
    .expect("immutable Matroska seek index");
    let engine = Engine::matroska(reader);
    let source = ByteSource::new(id, raw.clone(), QUANTUM).expect("file-backed Matroska source");
    let mut discovery = MatroskaCompactDiscovery::new(
        engine,
        SourceOwner::new(source),
        Selection::All,
        PlayerPolicy::default(),
        MatroskaDiscoveryLimits::default(),
    )
    .expect("Matroska compact discovery setup");
    loop {
        if let MatroskaDiscoveryStep::Ready(_) = discovery
            .poll(&mut WorkBudget::new(WORK), &cancel)
            .expect("Matroska compact discovery progress")
        {
            break;
        }
    }
    let finished = discovery.finish().expect("completed Matroska discovery");
    let mut player = finished.player;
    let prefix = finished.prefix;
    let mut configuration = prefix
        .events()
        .find_map(|event| match event {
            MkvEvent::Configuration(configuration) => Some(configuration),
            _ => None,
        })
        .expect("Matroska track configuration")
        .clone();
    let (track, descriptor) = configuration
        .tracks()
        .iter()
        .enumerate()
        .find(|(_, track)| track.kind() == MediaKind::Video)
        .expect("Matroska video track");
    let key = TrackKey::Matroska(descriptor.number);
    let mut pending = None;
    let mut first = None;
    let mut gate = None;
    let prefix = match operation {
        Operation::Startup => Some(prefix),
        Operation::Seek {
            milliseconds,
            drain,
        } => {
            drop(prefix);
            if drain {
                loop {
                    let progress = player
                        .read_output(&mut pending, &mut WorkBudget::new(WORK), &cancel)
                        .expect("Matroska output before seek");
                    pending = None;
                    if matches!(progress, Progress::Ended) {
                        break;
                    }
                }
            }
            assert!(
                player
                    .seek_and_select(
                        key,
                        Time::new(i128::from(milliseconds), 1000)
                            .expect("Matroska seek time at millisecond scale"),
                        Selection::All,
                        &mut WorkBudget::new(WORK),
                        &cancel,
                    )
                    .expect("Matroska video seek accepted")
            );
            let mut intent = None;
            loop {
                let progress = player
                    .read_output(&mut pending, &mut WorkBudget::new(WORK), &cancel)
                    .expect("Matroska output after seek");
                if let Some(output) = pending.take() {
                    match output.event() {
                        Event::Seek(_) => intent = Some(output),
                        Event::Matroska(MkvEvent::Seek(_)) => {
                            gate = Some(
                                MatroskaVideoSeekGate::new(
                                    intent
                                        .as_ref()
                                        .expect("player seek event before the Matroska seek event"),
                                    &output,
                                )
                                .expect("Matroska video seek gate"),
                            );
                        }
                        Event::Matroska(MkvEvent::Packet(packet))
                            if packet.packet.track == track
                                && gate
                                    .as_mut()
                                    .expect("Matroska seek gate before packet delivery")
                                    .admits(&output)
                                    .expect("first packet after Matroska seek") =>
                        {
                            configuration = packet.configuration.clone();
                            first = Some(output);
                            break;
                        }
                        _ => {}
                    }
                }
                assert!(!matches!(progress, Progress::Ended));
            }
            None
        }
    };
    let feed = match configuration.tracks()[track].codec.as_str() {
        "V_MPEG4/ISO/AVC" => {
            let mut setup = MatroskaFeedSetup::new(pool, id, &configuration, track, AVC_AAC)
                .expect("Matroska AVC feed setup");
            Feed::Avc(ready(|work| setup.step(work, &cancel)).expect("Matroska AVC feed ready"))
        }
        "V_MPEGH/ISO/HEVC" => {
            let mut setup =
                MatroskaHevcDolbySetup::new(pool, id, &configuration, track, HEVC_DOLBY)
                    .expect("Matroska HEVC feed setup");
            Feed::Hevc(ready(|work| setup.step(work, &cancel)).expect("Matroska HEVC feed ready"))
        }
        _ => panic!("unknown video codec"),
    };
    let mut feed = match &feed {
        Feed::Avc(feed) => TimedFeed::Avc(
            feed,
            feed.demux_avc_clock()
                .expect("Matroska AVC clock configuration")
                .expect("Matroska AVC feed supplies a clock"),
        ),
        Feed::Hevc(feed) => TimedFeed::Hevc(
            feed,
            feed.demux_hevc_clock()
                .expect("Matroska HEVC clock configuration")
                .expect("Matroska HEVC feed supplies a clock"),
        ),
    };
    let mut work = Work::default();
    let mut output = |event: &Output| {
        let Event::Matroska(MkvEvent::Packet(packet)) = event.event() else {
            return;
        };
        if packet.packet.track != track
            || gate
                .as_mut()
                .is_some_and(|gate| !gate.admits(event).expect("Matroska video seek admission"))
        {
            return;
        }
        let timing = match &mut feed {
            TimedFeed::Avc(feed, clock) => {
                let mut job = feed
                    .packet(event)
                    .expect("open Matroska AVC packet")
                    .expect("Matroska AVC packet job for selected track");
                clock
                    .observe(
                        &ready(|work| job.step(work, &cancel)).expect("Matroska AVC packet ready"),
                    )
                    .expect("Matroska AVC packet timing")
            }
            TimedFeed::Hevc(feed, clock) => {
                let mut job = feed
                    .packet(event)
                    .expect("open Matroska HEVC packet")
                    .expect("Matroska HEVC packet job for selected track");
                clock
                    .observe(
                        &ready(|work| job.step(work, &cancel)).expect("Matroska HEVC packet ready"),
                    )
                    .expect("Matroska HEVC packet timing")
            }
        };
        work.matroska_packet(timing, packet.packet.data.as_ref());
    };
    if let Some(prefix) = prefix {
        for event in prefix.into_outputs() {
            output(&event);
        }
    }
    if let Some(first) = first {
        output(&first);
    }
    loop {
        let progress = player
            .read_output(&mut pending, &mut WorkBudget::new(WORK), &cancel)
            .expect("Matroska video packet delivery");
        if let Some(event) = pending.take() {
            output(&event);
        }
        if matches!(progress, Progress::Ended) {
            break;
        }
    }
    work
}

/// `feed-fold CAPSULE`, `feed-bench CAPSULE ITERATIONS` or `feed-memory CAPSULE`.
pub fn run(args: &[String]) -> Result<()> {
    let invocation = Invocation::parse(args, PREFIX, "", 0..=0, false)?;
    let pool = Budget::new(64 << 20)?;
    let capsule = std::fs::read(invocation.path)?;
    let operation = Operation::from_header(&capsule).ok_or("not a playback capsule")?;
    let raw = Bytes::copy_from_slice(&pool, &capsule[HEADER..])?;
    drop(capsule);
    measure(&invocation, OPERATION, Some(&pool), || {
        Ok(session(&pool, &raw, operation).totals())
    })
}
