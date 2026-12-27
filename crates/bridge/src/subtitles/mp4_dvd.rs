//! DVD subtitles in MP4: a `subp` track whose `mp4s` sample entry declares
//! object type 0xE0 (ISO/IEC 14496-1 Table 5, VobSub).
//!
//! [`Mp4DvdSetup`] reads the colour table from the entry's decoder-specific
//! information ([`ObjectTypeScan`]), as FFmpeg's MP4 demuxer hands it to its
//! decoder ([`compat::dvd::mp4_configuration`]). The [`Mp4DvdTrack`] it
//! makes turns the track's packets into [`BitmapInput`]s for the
//! [`DvdReceiver`](crate::subtitles::bitmap::DvdReceiver).
use crate::subtitles::bitmap::{BitmapInput, BitmapScope, DvdBridgeConfig};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::container::{Delivery, PacketScope};
use triergon_core::{Error, Result, WorkBudget};
use triergon_isobmff::{
    config::{ConfigurationLimits, ObjectTypeScan},
    movie::{SampleDescription, SourceTimeBase},
    payload::SourcePacket,
};
use triergon_subtitles::{compat, pgs::Clock};

/// The MPEG-4 object type of a DVD subpicture (`mp4s`) sample entry.
pub const OBJECT_TYPE_VOBSUB: u8 = 0xe0;

/// Reads one DVD subtitle track's sample entry.
#[derive(Debug)]
pub struct Mp4DvdSetup {
    scan: ObjectTypeScan,
    scope: BitmapScope,
    epoch: u64,
}

impl Mp4DvdSetup {
    /// Starts reading the sample entry selected for a DVD subtitle track.
    /// The handler must be `subp` and the sample entry must be `mp4s`.
    pub fn from_description(
        source: PacketScope<'_>,
        track: u32,
        handler: [u8; 4],
        revision: u64,
        description: &SampleDescription,
        limits: ConfigurationLimits,
    ) -> Result<Self> {
        if handler != *b"subp" || description.format != *b"mp4s" {
            return Err(Error::Unsupported(
                "MP4 DVD track requires a subp mp4s entry",
            ));
        }
        Ok(Self {
            scan: ObjectTypeScan::new(description, limits)?,
            scope: BitmapScope {
                source: source.source,
                track: u64::from(track),
                generation: source.generation,
                configuration: revision,
            },
            epoch: source.epoch,
        })
    }

    /// The track once its entry is read; `None` to yield. `Cancelled` leaves
    /// the setup where it was.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<Mp4DvdTrack>> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let Some((object_type, specific)) = self.scan.poll(work)? else {
            return Ok(None);
        };
        if object_type != OBJECT_TYPE_VOBSUB {
            return Err(Error::Unsupported("MP4 subpicture object type"));
        }
        let settings = specific
            .as_deref()
            .and_then(compat::dvd::mp4_configuration)
            .map_or_else(
                || Ok(compat::dvd::Options::default()),
                |text| compat::dvd::Options::from_configuration(&text),
            )?;
        Ok(Some(Mp4DvdTrack {
            scope: self.scope,
            epoch: self.epoch,
            config: DvdBridgeConfig {
                settings,
                ..DvdBridgeConfig::default()
            },
        }))
    }
}

/// The selection and media clock of an ISO BMFF subtitle sample.
#[derive(Clone, Copy, Debug)]
pub struct SelectedSample {
    /// Track ID of the source sample.
    pub track: u32,
    /// Revision of its sample description.
    pub configuration: u64,
    /// The track's media timescale.
    pub clock: SourceTimeBase,
    /// Whether this packet is delivered and how.
    pub delivery: Delivery,
}

/// One DVD subtitle track of an MP4 movie and its decoder settings.
#[derive(Debug)]
pub struct Mp4DvdTrack {
    scope: BitmapScope,
    epoch: u64,
    config: DvdBridgeConfig,
}

impl Mp4DvdTrack {
    /// The scope every input of the track carries.
    pub fn scope(&self) -> BitmapScope {
        self.scope
    }

    /// The receiver configuration: the track's colour table, if it has one.
    pub fn config(&self) -> DvdBridgeConfig {
        self.config.clone()
    }

    /// The bound track's complete sample with its media times. Returns `None`
    /// for another track or an unselected sample. Refuses a mismatched scope or
    /// missing clock.
    pub fn packet_from_source(
        &self,
        source: PacketScope<'_>,
        selected: SelectedSample,
        packet: &SourcePacket,
        sequence: u64,
    ) -> Result<Option<BitmapInput<SourcePacket>>> {
        if selected.delivery == Delivery::Unselected
            || u64::from(selected.track) != self.scope.track
        {
            return Ok(None);
        }
        if source.source != self.scope.source || packet.source != source.source {
            return Err(Error::SourceMismatch);
        }
        if !packet.payload.belongs_to(source.pool) {
            return Err(Error::ForeignPool);
        }
        if source.generation != self.scope.generation {
            return Err(Error::StaleGeneration {
                expected: self.scope.generation,
                received: source.generation,
            });
        }
        if source.epoch != self.epoch || selected.configuration != self.scope.configuration {
            return Err(Error::Invalid("MP4 DVD configuration changed"));
        }
        let base = selected.clock.require()?;
        let ticks = |t: Option<i128>| {
            t.map(i64::try_from)
                .transpose()
                .map_err(|_| Error::Overflow)
        };
        let sample = &packet.sample;
        Ok(Some(BitmapInput {
            scope: self.scope,
            sequence,
            raw: packet.payload.clone(),
            clock: Clock::timestamps(ticks(sample.cts_ticks)?, ticks(sample.dts_ticks)?, base),
            duration: Some(i64::from(sample.duration_ticks)),
            metadata: packet.clone(),
        }))
    }
}
