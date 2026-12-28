use crate::support::players::*;
use crate::support::*;
use triergon_core::{Time, WorkBudget};
use triergon_mpegts::stream::TraceEvent;
use triergon_playback::*;

#[test]
fn eof_mp4_seek_replays_all_source_preroll_without_editing_packet_time() {
    let raw = include_bytes!("../fixtures/mp4/r-front-stco.mov");
    let (mut p, _) = mp4(raw, View::Source, 1, 1).unwrap();
    let old = collect(&mut p, 1).unwrap();
    let first = &old[0];
    assert!(p.current(first));
    assert!(
        p.seek_and_select(
            TrackKey::Mp4(1),
            Time::new(3, 1).unwrap(),
            Selection::All,
            &mut WorkBudget::new(1),
            &off()
        )
        .unwrap()
    );
    assert!(!p.current(first));
    let replay = collect(&mut p, 1).unwrap();
    assert_eq!(mp4_packets(&old).len(), mp4_packets(&replay).len());
    for o in replay.iter().filter(|o| o.event().track().is_some()) {
        let pts = o.event().source_pts().unwrap().unwrap();
        if pts < Time::new(3, 1).unwrap() {
            assert_eq!(
                o.delivery(),
                Delivery::DecodeOnly {
                    until: Time::new(3, 1).unwrap()
                }
            );
        } else {
            assert_eq!(o.delivery(), Delivery::Present);
        }
    }
}

#[test]
fn source_ts_seek_replay_has_new_generation_and_keeps_complete_psi_before_pes() {
    let (mut p, _, _, _) = observed_ts();
    let old = first_packet(&mut p);
    assert!(
        p.seek_and_select(
            TrackKey::Ts {
                program: 1,
                pid: 256
            },
            Time::new(1, 1).unwrap(),
            Selection::All,
            &mut WorkBudget::new(1),
            &off()
        )
        .unwrap()
    );
    assert!(!p.current(&old));
    let out = collect(&mut p, 1).unwrap();
    let map = out
        .iter()
        .position(|o| {
            matches!(
                o.event(),
                Event::Ts(TsEvent {
                    source: TraceEvent::ProgramMap { active: true, .. },
                    ..
                })
            )
        })
        .unwrap();
    let packet = out
        .iter()
        .position(|o| o.event().track().is_some())
        .unwrap();
    assert!(map < packet);
    assert_eq!(pes(&out).len(), 1);
    assert!(out.iter().all(|o| p.current(o)));
}

#[test]
fn track_switch_keeps_all_mp4_source_packets_and_marks_unselected() {
    let raw = include_bytes!("../fixtures/mp4/r-multitrack.mov");
    let (mut p, _) = mp4(raw, View::Source, 1, 1).unwrap();
    let old = first_packet(&mut p);
    let selection = Selection::Tracks {
        video: Some(TrackKey::Mp4(1)),
        audio: None,
        subtitle: None,
    };
    p.seek_and_select(
        TrackKey::Mp4(1),
        Time::new(0, 1).unwrap(),
        selection,
        &mut WorkBudget::new(1),
        &off(),
    )
    .unwrap();
    assert!(!p.current(&old));
    let out = collect(&mut p, 1).unwrap();
    assert_eq!(mp4_packets(&out).len(), 12);
    for o in out.iter().filter(|o| o.event().track().is_some()) {
        assert_eq!(
            o.delivery() == Delivery::Unselected,
            o.event().track() == Some(TrackKey::Mp4(2))
        );
    }
}

#[test]
fn matroska_seek_delivers_video_from_the_landing_keyframe() {
    let raw = include_bytes!("../../../../harness/fixtures/playback/avc-seek.mkv");
    let mut player = matroska_player(raw);
    let track = first_packet(&mut player).event().track().unwrap();
    let target = Time::new(7, 10).unwrap();
    assert!(
        player
            .seek_and_select(
                track,
                target,
                Selection::All,
                &mut WorkBudget::new(1),
                &off()
            )
            .unwrap()
    );

    let outputs = collect(&mut player, 1).unwrap();
    let landing = outputs
        .iter()
        .find_map(|output| match output.event() {
            Event::Matroska(triergon_matroska::Event::Seek(receipt)) => Some(receipt.actual_ns),
            _ => None,
        })
        .unwrap();
    let mut video = outputs.iter().filter_map(|output| match output.event() {
        Event::Matroska(triergon_matroska::Event::Packet(packet))
            if output.event().track() == Some(track) =>
        {
            Some((&packet.packet, output.delivery()))
        }
        _ => None,
    });
    let (first, delivery) = video.next().unwrap();
    assert!(first.keyframe);
    assert_eq!(first.pts_ns, Some(landing));
    assert_eq!(delivery, Delivery::DecodeOnly { until: target });
    assert!(video.any(|(packet, delivery)| !packet.keyframe && delivery == Delivery::Present));
}

#[test]
fn matroska_seek_keeps_audio_preroll_before_the_video_keyframe() {
    let raw = include_bytes!("../../../matroska/tests/fixtures/seek/cues-delay-preroll.mkv");
    let mut player = matroska_player(raw);
    let _ = first_packet(&mut player);
    let target = Time::new(3, 2).unwrap();
    let video = player.engine().unwrap().track(0).unwrap().key();
    assert!(
        player
            .seek_and_select(
                video,
                target,
                Selection::All,
                &mut WorkBudget::new(1),
                &off()
            )
            .unwrap()
    );

    let outputs = collect(&mut player, 1).unwrap();
    let mut packets = outputs.iter().filter_map(|output| {
        let Event::Matroska(triergon_matroska::Event::Packet(packet)) = output.event() else {
            return None;
        };
        Some((packet.packet.track, packet.packet.pts_ns, output.delivery()))
    });
    assert_eq!(
        packets.next(),
        Some((1, Some(950_000_000), Delivery::DecodeOnly { until: target }))
    );
    assert_eq!(
        packets.next(),
        Some((
            0,
            Some(1_000_000_000),
            Delivery::DecodeOnly { until: target }
        ))
    );
}

#[test]
fn matroska_seek_on_an_audio_track_lands_at_or_before_the_target() {
    // Eight AAC-LC packets at 48 kHz and no video track.
    let raw = include_bytes!("../fixtures/mkv-feed/aac-mpeg4-lc.mkv");
    let mut player = matroska_player(raw);
    let track = first_packet(&mut player).event().track().unwrap();
    let target = Time::new(1, 10).unwrap();
    assert!(
        player
            .seek_and_select(
                track,
                target,
                Selection::All,
                &mut WorkBudget::new(1),
                &off()
            )
            .unwrap()
    );

    let outputs = collect(&mut player, 1).unwrap();
    let landing = outputs
        .iter()
        .find_map(|output| match output.event() {
            Event::Matroska(triergon_matroska::Event::Seek(receipt)) => Some(receipt.actual_ns),
            _ => None,
        })
        .unwrap();
    assert!((0..=100_000_000).contains(&landing));
    let first = outputs
        .iter()
        .find_map(|output| match output.event() {
            Event::Matroska(triergon_matroska::Event::Packet(packet))
                if output.event().track() == Some(track) =>
            {
                packet.packet.pts_ns
            }
            _ => None,
        })
        .unwrap();
    assert!(first <= 100_000_000);
}

fn matroska_player(raw: &[u8]) -> QueuedPlayer<ByteSource> {
    let pool = pool();
    let bytes = triergon_core::Bytes::copy_from_slice(&pool, raw).unwrap();
    let caps = triergon_core::SourceCapabilities {
        length: Some(raw.len() as u64),
        random_access: true,
    };
    let reader =
        triergon_matroska::Reader::new(&pool, ID, caps, triergon_matroska::Limits::default(), 4096)
            .unwrap();
    QueuedPlayer::new_queued(
        Engine::matroska(reader),
        SourceOwner::new(ByteSource::new(ID, bytes, 4096).unwrap()),
        Selection::All,
        PlayerPolicy::default(),
    )
    .unwrap()
}
