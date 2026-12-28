use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use triergon_core::source::{ByteSource, Source, SourceReply};
use triergon_core::{
    Budget, Bytes, Error as C, InputRequest, SourceCapabilities, SourceId, Step, WorkBudget,
};
use triergon_framing::nal::RawAnnexBLimits;
use triergon_playback::{
    mp4::{Mp4Event, Mp4IndexJob, Mp4Open, Mp4Packet, OpenLimits, OpenProgress, PlanLimits},
    probe::{PlaybackInput, PlaybackInputKind, PlaybackProbe, PlaybackProbeStep},
    *,
};

const ID: SourceId = SourceId(771);

fn pool() -> Budget {
    Budget::new(64 * 1024 * 1024).unwrap()
}

fn mp4_packets(v: &[Output]) -> Vec<&Mp4Packet> {
    v.iter()
        .filter_map(|o| {
            if let Event::Mp4(Mp4Event::Packet(p)) = o.event() {
                Some(p)
            } else {
                None
            }
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    Poll(u64),
    DataThrough(u64),
    End,
    Invalidate,
    Abort,
    Close,
}

struct Observed {
    inner: ByteSource,
    calls: Arc<Mutex<Vec<Call>>>,
    fail: Arc<AtomicBool>,
    end: Option<(u64, Arc<AtomicBool>)>,
    sequential: bool,
    next: u64,
    pending: usize,
}

impl Source for Observed {
    fn poll(
        &mut self,
        r: &InputRequest,
        w: &mut WorkBudget,
        c: &AtomicBool,
    ) -> Result<SourceReply> {
        if w.remaining() == 0 {
            return Ok(SourceReply::Pending);
        }
        self.calls.lock().unwrap().push(Call::Poll(r.offset));
        if self.pending > 0 {
            self.pending -= 1;
            return Ok(SourceReply::Pending);
        }
        if self.fail.load(Ordering::Relaxed) {
            return Ok(SourceReply::Failed {
                source: r.source,
                token: r.token,
                failure: triergon_core::SourceFailure::Transport,
            });
        }
        if self.sequential && r.offset != self.next {
            return Err(C::Invalid(
                "test sequential source was asked to rewind or skip",
            ));
        }
        if let Some((at, release)) = &self.end
            && r.offset == *at
            && !release.load(Ordering::Relaxed)
        {
            return Ok(SourceReply::Pending);
        }
        let out = self.inner.poll(r, w, c)?;
        if let SourceReply::Data(win) = &out {
            self.next = win.offset + win.bytes().len() as u64;
            self.calls
                .lock()
                .unwrap()
                .push(Call::DataThrough(self.next));
        } else if matches!(out, SourceReply::End { .. }) {
            let mut calls = self.calls.lock().unwrap();
            assert!(
                !calls.contains(&Call::End),
                "confirmed source EOF was requested twice"
            );
            calls.push(Call::End);
        }
        Ok(out)
    }
    fn invalidate(&mut self) {
        self.calls.lock().unwrap().push(Call::Invalidate);
        self.inner.invalidate();
    }
    fn abort(&mut self) {
        self.calls.lock().unwrap().push(Call::Abort);
        self.inner.abort();
    }
    fn close(&mut self) {
        self.calls.lock().unwrap().push(Call::Close);
        self.inner.close();
    }
}

type Calls = Arc<Mutex<Vec<Call>>>;

fn observed(
    b: &Budget,
    raw: &[u8],
    quantum: usize,
    sequential: bool,
) -> (Observed, Calls, Arc<AtomicBool>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fail = Arc::new(AtomicBool::new(false));
    (
        Observed {
            inner: ByteSource::new(ID, Bytes::copy_from_slice(b, raw).unwrap(), quantum).unwrap(),
            calls: calls.clone(),
            fail: fail.clone(),
            end: None,
            sequential,
            next: 0,
            pending: 0,
        },
        calls,
        fail,
    )
}

fn off() -> AtomicBool {
    AtomicBool::new(false)
}

/// Advance a player to its end, `units` at a time, and return what it delivered.
fn collect<S: Source>(player: &mut QueuedPlayer<S>, units: u64) -> Result<Vec<Output>> {
    let mut out = Vec::new();
    for _ in 0..2_000_000 {
        let progress = player.advance(&mut WorkBudget::new(units), &off())?;
        out.extend(std::iter::from_fn(|| player.pop()));
        if matches!(progress, Progress::Ended) {
            return Ok(out);
        }
    }
    panic!("player did not make bounded progress");
}

#[test]
fn combined_playback_probe_opens_sequential_mp4() {
    use triergon_raw_video::RawVideoProbeLimits;

    let raw = include_bytes!("../fixtures/mp4/r-front-stco.mov");
    let b = pool();
    let (source, calls, _) = observed(&b, raw, 7, true);
    let mut probe = PlaybackProbe::new(
        &b,
        ID,
        SourceCapabilities {
            length: Some(raw.len() as u64),
            random_access: false,
        },
        4096,
        source,
        RawVideoProbeLimits::default(),
    )
    .unwrap();
    let detected =
        (0..1000).find_map(
            |_| match probe.advance(&mut WorkBudget::new(1), &off()).unwrap() {
                PlaybackProbeStep::Detected(kind) => Some(kind),
                PlaybackProbeStep::Yield | PlaybackProbeStep::NeedInput(_) => None,
            },
        );
    assert_eq!(detected, Some(PlaybackInputKind::Container(Format::Mp4)));
    let PlaybackInput::Container(selected) = probe.finish(RawAnnexBLimits::default()).unwrap()
    else {
        panic!("combined probe did not hand off MP4");
    };
    drop(probe);
    let mut open = Mp4Open::new(selected, OpenLimits::default()).unwrap();
    let ready = (0..100_000).any(|_| {
        matches!(
            open.advance(&mut WorkBudget::new(1), &off()).unwrap(),
            OpenProgress::Ready
        )
    });
    assert!(ready);
    let opened = open.finish().unwrap();
    let mut index = Mp4IndexJob::new(&opened.movie, PlanLimits::default()).unwrap();
    assert!((0..100_000).any(|_| index.poll(&mut WorkBudget::new(1), &off()).unwrap()));
    let mut player = QueuedPlayer::new_queued(
        Engine::mp4(opened.input, index.finish().unwrap(), 1 << 20).unwrap(),
        opened.source,
        Selection::All,
        PlayerPolicy::default(),
    )
    .unwrap();
    drop(opened.movie);
    let out = collect(&mut player, 1).unwrap();
    let packets = mp4_packets(&out);
    assert_eq!(packets.len(), 6);
    for packet in packets {
        let range = &packet.source.sample.range;
        assert_eq!(
            packet.source.payload.as_ref(),
            &raw[range.start as usize..range.end as usize]
        );
    }
    let calls = calls.lock().unwrap();
    let offsets: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            Call::Poll(offset) => Some(*offset),
            _ => None,
        })
        .collect();
    assert!(offsets.windows(2).all(|offsets| offsets[0] < offsets[1]));
    assert!(!calls.contains(&Call::Invalidate));
    drop(calls);
    drop(out);
    drop(player);
    assert_eq!(b.used(), Budget::control_storage_bytes());
}

#[test]
fn combined_probe_selects_a_transport_stream_that_ends_before_the_signature() {
    use triergon_mpegts::PacketFormat;
    use triergon_raw_video::RawVideoProbeLimits;

    let ts = include_bytes!("../fixtures/ts/ts188-basic.ts");
    for (skip, len, detected) in [
        (
            0,
            376,
            Ok(PlaybackInputKind::Container(Format::Ts(
                PacketFormat::Ts188,
            ))),
        ),
        (
            0,
            377,
            Ok(PlaybackInputKind::Container(Format::Ts(
                PacketFormat::Ts188,
            ))),
        ),
        (
            0,
            188,
            Err(C::Unsupported(
                "raw video probe needs a leading Annex B start code",
            )),
        ),
        (
            128,
            377,
            Ok(PlaybackInputKind::Container(Format::Ts(
                PacketFormat::Ts188,
            ))),
        ),
        (
            128,
            564,
            Ok(PlaybackInputKind::Container(Format::Ts(
                PacketFormat::Ts188,
            ))),
        ),
    ] {
        let capture = [&[0x21; 128][..skip], &ts[..len]].concat();
        let b = pool();
        let (source, _, _) = observed(&b, &capture, 7, true);
        let caps = SourceCapabilities {
            length: None,
            random_access: false,
        };
        let mut probe =
            PlaybackProbe::new(&b, ID, caps, 4096, source, RawVideoProbeLimits::default()).unwrap();
        let outcome = loop {
            match probe.advance(&mut WorkBudget::new(1), &off()) {
                Ok(PlaybackProbeStep::Detected(kind)) => break Ok(kind),
                Ok(PlaybackProbeStep::Yield | PlaybackProbeStep::NeedInput(_)) => {}
                Err(error) => break Err(error),
            }
        };
        assert_eq!(outcome, detected, "{len} bytes");
        if outcome.is_ok() {
            let PlaybackInput::Container(selected) =
                probe.finish(RawAnnexBLimits::default()).unwrap()
            else {
                panic!("combined probe did not hand off the transport stream");
            };
            assert_eq!(selected.format, Format::Ts(PacketFormat::Ts188));
        }
    }
}

#[test]
fn playback_probe_selects_containers_and_replays_the_exact_forward_prefix() {
    use triergon_mpegts::PacketFormat;
    use triergon_playback::Format;
    use triergon_raw_video::RawVideoProbeLimits;
    let inputs: [(Format, &[u8], u64); 4] = [
        (
            Format::Matroska,
            include_bytes!("../fixtures/mkv-feed/three-tracks.mkv"),
            4,
        ),
        (
            Format::Mp4,
            include_bytes!("../fixtures/mp4/encoded-avc-aac-front.mp4"),
            8,
        ),
        (
            Format::Ts(PacketFormat::Ts188),
            include_bytes!("../fixtures/ts/ts188-basic.ts"),
            389,
        ),
        (
            Format::Ts(PacketFormat::M2ts192),
            include_bytes!("../fixtures/ts/m2ts192-opaque-prefix.m2ts"),
            389,
        ),
    ];
    for (format, bytes, probe_end) in inputs {
        for (quantum, work) in [(1, 1), (13, 19), (4096, 4096)] {
            let pool = Budget::new(1 << 20).unwrap();
            let (source, calls, _) = observed(&pool, bytes, quantum, true);
            let mut probe = PlaybackProbe::new(
                &pool,
                ID,
                SourceCapabilities {
                    length: None,
                    random_access: false,
                },
                4096,
                source,
                RawVideoProbeLimits::default(),
            )
            .unwrap();
            let detected = (0..20_000).find_map(|_| {
                match probe.advance(&mut WorkBudget::new(work), &off()).unwrap() {
                    PlaybackProbeStep::Detected(kind) => Some(kind),
                    PlaybackProbeStep::NeedInput(_) | PlaybackProbeStep::Yield => None,
                }
            });
            assert_eq!(detected, Some(PlaybackInputKind::Container(format)));
            assert_eq!(last_source_offset(&calls), Some(probe_end));
            let PlaybackInput::Container(mut selected) =
                probe.finish(RawAnnexBLimits::default()).unwrap()
            else {
                panic!("container probe did not produce an opener input");
            };
            assert_eq!(selected.format, format);
            assert_eq!(selected.input.position(), 0);
            drop(probe);

            let mut compared = 0;
            for _ in 0..100_000 {
                let mut work = WorkBudget::new(work);
                match selected.input.read_span(4096, &mut work, &off()).unwrap() {
                    Step::Ready(span) => {
                        let end = compared + span.len();
                        assert_eq!(span.as_ref(), &bytes[compared..end]);
                        compared = end;
                    }
                    Step::NeedInput(request) => {
                        let reply = selected.source.poll(&request, &mut work, &off()).unwrap();
                        reply.provide_to(&mut selected.input).unwrap();
                    }
                    Step::Yield => {}
                    Step::End(at) => {
                        assert_eq!(at.offset, bytes.len() as u64);
                        break;
                    }
                }
            }
            assert_eq!(compared, bytes.len());
            assert_eq!(last_source_offset(&calls), Some(bytes.len() as u64));
            drop(selected);
            assert_source_released(&calls);
            assert_eq!(pool.used(), Budget::control_storage_bytes());
        }
    }
}

#[test]
fn playback_probe_hands_off_raw_video_and_preserves_already_observed_eof() {
    use triergon_framing::nal::Codec;
    use triergon_raw_video::RawVideoProbeLimits;
    let short = include_bytes!("../fixtures/raw-video/avc-short.h264");
    for (codec, bytes, eof_at_selection, expected_packets) in [
        (Codec::Avc, short.as_slice(), true, 1),
        (
            Codec::Avc,
            include_bytes!("../../../framing/fixtures/raw-annex-b/avc-aud0.h264").as_slice(),
            false,
            12,
        ),
        (
            Codec::Hevc,
            include_bytes!("../../../framing/fixtures/raw-annex-b/hevc-aud0.hevc").as_slice(),
            false,
            12,
        ),
    ] {
        let pool = Budget::new(1 << 20).unwrap();
        let (source, calls, _) = observed(&pool, bytes, 4096, true);
        let mut probe = PlaybackProbe::new(
            &pool,
            ID,
            SourceCapabilities {
                length: None,
                random_access: false,
            },
            4096,
            source,
            RawVideoProbeLimits::default(),
        )
        .unwrap();
        let detected = (0..50_000).find_map(|_| {
            match probe.advance(&mut WorkBudget::new(1), &off()).unwrap() {
                PlaybackProbeStep::Detected(kind) => Some(kind),
                PlaybackProbeStep::NeedInput(_) | PlaybackProbeStep::Yield => None,
            }
        });
        assert_eq!(detected, Some(PlaybackInputKind::RawVideo(codec)));
        assert_eq!(calls.lock().unwrap().contains(&Call::End), eof_at_selection);
        let PlaybackInput::RawVideo {
            codec: selected,
            mut source,
        } = probe.finish(RawAnnexBLimits::default()).unwrap()
        else {
            panic!("raw source was not opened");
        };
        assert_eq!(selected, codec);
        drop(probe);
        let mut compared = 0;
        let mut count = 0;
        for _ in 0..100_000 {
            match source.poll(&mut WorkBudget::new(31), &off()).unwrap() {
                Step::Ready(unit) => {
                    assert_eq!(unit.range.start as usize, compared);
                    let end = unit.range.end as usize;
                    assert!(
                        unit.segments()
                            .flatten()
                            .copied()
                            .eq(bytes[compared..end].iter().copied())
                    );
                    compared = end;
                    count += 1;
                }
                Step::End(at) => {
                    assert_eq!(at.offset, bytes.len() as u64);
                    break;
                }
                Step::NeedInput(_) | Step::Yield => {}
            }
        }
        assert_eq!(compared, bytes.len());
        assert_eq!(count, expected_packets);
        drop(source);
        assert_source_released(&calls);
        assert_eq!(pool.used(), Budget::control_storage_bytes());
    }
}

#[test]
fn playback_probe_rejects_conflicting_transport_signatures() {
    use triergon_raw_video::RawVideoProbeLimits;
    let mut bytes = [0; 389];
    for at in [0, 188, 376, 4, 196, 388] {
        bytes[at] = 0x47;
    }
    let pool = Budget::new(1 << 20).unwrap();
    let source = ByteSource::new(ID, Bytes::copy_from_slice(&pool, &bytes).unwrap(), 17).unwrap();
    let mut probe = PlaybackProbe::new(
        &pool,
        ID,
        SourceCapabilities {
            length: None,
            random_access: false,
        },
        64,
        source,
        RawVideoProbeLimits::default(),
    )
    .unwrap();
    let err = (0..1000).find_map(|_| match probe.advance(&mut WorkBudget::new(43), &off()) {
        Err(error) => Some(error),
        Ok(PlaybackProbeStep::NeedInput(_) | PlaybackProbeStep::Yield) => None,
        other => panic!("unexpected ambiguous probe outcome {other:?}"),
    });
    assert_eq!(err, Some(Error::Invalid("ambiguous transport signature")));
    assert!(matches!(
        probe.advance(&mut WorkBudget::new(43), &off()),
        Err(Error::Closed)
    ));
}

fn assert_source_released(calls: &Calls) {
    let calls = calls.lock().unwrap();
    for expected in [Call::End, Call::Abort, Call::Close] {
        assert_eq!(calls.iter().filter(|call| **call == expected).count(), 1);
    }
    assert!(!calls.contains(&Call::Invalidate));
}

fn last_source_offset(calls: &Calls) -> Option<u64> {
    calls.lock().unwrap().iter().rev().find_map(|call| {
        if let Call::DataThrough(offset) = *call {
            Some(offset)
        } else {
            None
        }
    })
}
