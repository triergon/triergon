//! Matroska audio startup and forward clocks through the playback engine: open a
//! preloaded seekable input read in 4 KiB windows, discover the streams, bind every
//! selected AAC-LC, AC-3 or E-AC-3 track to its feed, project the discovery prefix
//! through `demux_audio_clock_probe`, continue with the
//! forward clock through the end of file and fold every selected packet with its
//! native PTS, DTS and duration in nanoseconds.
//!
//! AAC packets pass through the ADTS feed before their clock; Dolby packets use the
//! source clock, so a syncframe the decoder would refuse keeps its packet and time.

use crate::matroska::{AVC_AAC, WORK, ready};
use crate::packet_fold::{Packet, Work, drive};
use crate::runner::Result;
use std::sync::atomic::AtomicBool;
use triergon_bridge::compat::matroska::{
    MatroskaClock, MatroskaCompactDiscovery, MatroskaDiscoveryLimits, MatroskaDiscoveryStep,
    MatroskaPacketTiming, MatroskaReplayPrefix,
};
use triergon_bridge::matroska::{MatroskaFeedSetup, MatroskaTrackFeed};
use triergon_core::container::{CodecId, MediaKind, TrackInfo};
use triergon_core::{Budget, Bytes, SourceCapabilities, SourceId, WorkBudget};
use triergon_matroska::{
    Configuration, Event as MkvEvent, LegacyAacProfile, TypedPacket as MatroskaPacket,
};
use triergon_playback::{
    ByteSource, Engine, Event, Output, PlayerPolicy, Progress, Selection, SourceOwner,
};

pub const PREFIX: &str = "mkv-audio-";
const OPERATION: &str = "matroska-audio-clock";
const QUANTUM: usize = 4096;
const MAX_TRACKS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Select {
    Aac,
    Dolby,
    All,
}

/// The feed an audio track's codec family binds to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    Aac,
    Dolby,
}

impl Select {
    /// Select the reader's codec family within the feed's supported profiles.
    fn family(
        self,
        kind: MediaKind,
        codec: CodecId,
        legacy_aac: Option<LegacyAacProfile>,
    ) -> Option<Family> {
        match (kind, codec) {
            (MediaKind::Audio, CodecId::Aac)
                if self != Self::Dolby
                    && matches!(legacy_aac, None | Some(LegacyAacProfile::LowComplexity)) =>
            {
                Some(Family::Aac)
            }
            (MediaKind::Audio, CodecId::Ac3 | CodecId::Eac3) if self != Self::Aac => {
                Some(Family::Dolby)
            }
            _ => None,
        }
    }
}

struct Feed {
    track: MatroskaTrackFeed,
    family: Family,
}

fn output_packet(output: &Output) -> Option<&MatroskaPacket> {
    let Event::Matroska(event) = output.event() else {
        return None;
    };
    source_packet(event)
}

fn source_packet(event: &MkvEvent) -> Option<&MatroskaPacket> {
    match event {
        MkvEvent::Packet(packet) => Some(packet),
        _ => None,
    }
}

fn fold(work: &mut Work, packet: &MatroskaPacket, timing: MatroskaPacketTiming) -> Result<()> {
    let data = packet.packet.data.as_ref();
    work.packet(Packet {
        track: packet.packet.track as u64,
        pts: timing.pts_ns,
        dts: timing.dts_ns,
        duration: timing.duration_ns.unwrap_or(0),
        flags: u64::from(packet.packet.keyframe),
        size: data.len(),
        payload: [data],
    })
}

fn feeds(
    pool: &Budget,
    id: SourceId,
    configuration: &Configuration,
    select: Select,
) -> Result<Vec<Option<Feed>>> {
    let tracks = configuration.tracks();
    if tracks.len() > MAX_TRACKS {
        return Err("too many Matroska tracks".into());
    }
    let cancel = AtomicBool::new(false);
    let mut feeds = Vec::with_capacity(tracks.len());
    for (track, descriptor) in tracks.iter().enumerate() {
        let family = select.family(
            descriptor.kind(),
            descriptor.codec(),
            descriptor.legacy_aac_profile(),
        );
        let feed = if let Some(family) = family {
            let mut setup = MatroskaFeedSetup::new(pool, id, configuration, track, AVC_AAC)?;
            Some(Feed {
                track: ready(|work| setup.step(work, &cancel))?,
                family,
            })
        } else {
            None
        };
        feeds.push(feed);
    }
    if feeds.iter().all(Option::is_none) {
        return Err("no selected audio track".into());
    }
    Ok(feeds)
}

fn startup_clocks<'feed>(
    pool: &Budget,
    prefix: MatroskaReplayPrefix,
    feeds: &'feed [Option<Feed>],
    work: &mut Work,
    cancel: &AtomicBool,
) -> Result<Vec<Option<(MatroskaClock<'feed>, &'feed Feed)>>> {
    // The discovery prefix is projected as one unit per selected track before any
    // of its rows is delivered, as the native clock resolves earlier unknown times.
    let mut counts = vec![0_usize; feeds.len()];
    for packet in prefix.events().filter_map(source_packet) {
        if let Some(count) = counts.get_mut(packet.packet.track) {
            *count += 1;
        }
    }
    let mut prefixes = Vec::with_capacity(feeds.len());
    for (track, (feed, &count)) in feeds.iter().zip(&counts).enumerate() {
        let Some(feed) = feed else {
            prefixes.push(None);
            continue;
        };
        let missing = match feed.family {
            Family::Aac => "AAC clock probe",
            Family::Dolby => "Dolby clock probe",
        };
        let mut probe = feed
            .track
            .demux_audio_clock_probe(pool, count)?
            .ok_or(missing)?;
        for (ordinal, event) in prefix.events().enumerate() {
            let Some(packet) = source_packet(event).filter(|p| p.packet.track == track) else {
                continue;
            };
            match feed.family {
                Family::Aac => {
                    let mut job = prefix
                        .feed_packet(ordinal, &feed.track)?
                        .ok_or("AAC feed packet")?;
                    probe.push(&ready(|work| job.step(work, cancel))?)?;
                }
                Family::Dolby => {
                    probe.push_source(packet)?;
                }
            }
        }
        prefixes.push(Some(probe.finish()));
    }

    counts.fill(0);
    for packet in prefix.events().filter_map(source_packet) {
        let track = packet.packet.track;
        let Some(Some(clock)) = prefixes.get(track) else {
            continue;
        };
        let ordinal = counts[track];
        counts[track] += 1;
        fold(work, packet, clock.timing(ordinal)?)?;
    }
    drop(prefix);
    Ok(prefixes
        .into_iter()
        .zip(feeds)
        .map(|(prefix, feed)| {
            prefix
                .zip(feed.as_ref())
                .map(|(prefix, feed)| (prefix.into_live(), feed))
        })
        .collect())
}

fn operation(pool: &Budget, raw: &Bytes, select: Select, mut work: Work) -> Result<Work> {
    let cancel = AtomicBool::new(false);
    let id = SourceId(41);
    let engine = Engine::matroska(triergon_matroska::Reader::new(
        pool,
        id,
        SourceCapabilities {
            length: Some(raw.len() as u64),
            random_access: true,
        },
        triergon_matroska::Limits::default(),
        QUANTUM,
    )?);
    let mut discovery = MatroskaCompactDiscovery::new(
        engine,
        SourceOwner::new(ByteSource::new(id, raw.clone(), QUANTUM)?),
        Selection::All,
        PlayerPolicy::default(),
        MatroskaDiscoveryLimits::default(),
    )?;
    while !matches!(
        discovery.poll(&mut WorkBudget::new(WORK), &cancel)?,
        MatroskaDiscoveryStep::Ready(_)
    ) {}
    let discovered = discovery.finish()?;
    let mut player = discovered.player;
    let prefix = discovered.prefix;
    let configuration = prefix
        .events()
        .find_map(|event| match event {
            MkvEvent::Configuration(configuration) => Some(configuration),
            _ => None,
        })
        .ok_or("no Matroska configuration before the first packet")?;
    let feeds = feeds(pool, id, configuration, select)?;

    let mut clocks = startup_clocks(pool, prefix, &feeds, &mut work, &cancel)?;

    let mut pending = None;
    loop {
        let progress = player.read_output(&mut pending, &mut WorkBudget::new(WORK), &cancel)?;
        if let Some(output) = pending.take()
            && let Some(packet) = output_packet(&output)
        {
            let track = packet.packet.track;
            if let Some(Some((clock, feed))) = clocks.get_mut(track) {
                let timing = match feed.family {
                    Family::Aac => {
                        let mut job = feed.track.packet(&output)?.ok_or("AAC feed packet")?;
                        clock.observe(&ready(|work| job.step(work, &cancel))?)?
                    }
                    Family::Dolby => clock.observe_source(packet)?,
                };
                fold(&mut work, packet, timing)?;
            }
        }
        match progress {
            Progress::Ended => break,
            Progress::NeedInput(_) | Progress::Yield | Progress::Queued => {}
            other => return Err(format!("unexpected player progress: {other:?}").into()),
        }
    }
    Ok(work)
}

/// `mkv-audio-fold FILE SELECT`, `mkv-audio-bench FILE ITERATIONS SELECT` or
/// `mkv-audio-memory FILE SELECT`; SELECT is `aac`, `dolby` or `all`.
pub fn run(args: &[String]) -> Result<()> {
    drive(args, PREFIX, OPERATION, operate)
}

/// One operation on a preloaded input with the case argument.
pub fn operate(pool: &Budget, raw: &Bytes, argument: &str, work: Work) -> Result<Work> {
    let select = match argument {
        "aac" => Select::Aac,
        "dolby" => Select::Dolby,
        "all" => Select::All,
        _ => return Err("expected aac, dolby or all".into()),
    };
    operation(pool, raw, select, work)
}

#[cfg(test)]
mod tests {
    use super::{Family, Select};
    use triergon_core::container::{CodecId, MediaKind};
    use triergon_matroska::LegacyAacProfile;

    #[test]
    fn selection_follows_the_codec_family_the_reader_identifies() {
        let audio = MediaKind::Audio;
        for (select, aac, dolby) in [
            (Select::Aac, Some(Family::Aac), None),
            (Select::Dolby, None, Some(Family::Dolby)),
            (Select::All, Some(Family::Aac), Some(Family::Dolby)),
        ] {
            assert_eq!(select.family(audio, CodecId::Aac, None), aac);
            assert_eq!(
                select.family(audio, CodecId::Aac, Some(LegacyAacProfile::LowComplexity)),
                aac
            );
            for profile in [
                LegacyAacProfile::Main,
                LegacyAacProfile::ScalableSamplingRate,
                LegacyAacProfile::LongTermPrediction,
                LegacyAacProfile::LowComplexitySbr,
            ] {
                assert_eq!(select.family(audio, CodecId::Aac, Some(profile)), None);
            }
            // A_AC3, A_AC3/BSID9 and A_AC3/BSID10 are all AC-3.
            assert_eq!(select.family(audio, CodecId::Ac3, None), dolby);
            assert_eq!(select.family(audio, CodecId::Eac3, None), dolby);
            assert_eq!(select.family(MediaKind::Video, CodecId::Aac, None), None);
            assert_eq!(select.family(audio, CodecId::Opus, None), None);
            assert_eq!(select.family(audio, CodecId::Other, None), None);
        }
    }
}
