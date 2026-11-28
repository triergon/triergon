//! Typed AV1 packet delivery with an explicit container configuration binding.
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, Bytes, Error, Result, SourceId, WorkBudget};
use triergon_framing::{
    BuildStep,
    av1::{
        Av1ConfigLimits, Av1ConfigParser, Av1Configuration, Av1TemporalUnitConfig,
        Av1TemporalUnitJob, Av1TemporalUnitLimits,
    },
};
use triergon_isobmff::{Access, Limits, Next, boxes::BoxChildren, movie::EntryLayout};
use triergon_matroska::{Configuration, TypedPacket as MatroskaPacket};
use triergon_playback::mp4::{Mp4Configuration, Mp4Packet};

/// The player or sink keeps the original packet (and its clock) for the lifetime
/// of the receiver view. Bind a new bridge after a source configuration changes.
#[derive(Clone, Copy, Debug)]
pub enum Av1Input<'a> {
    /// A Matroska packet.
    Matroska(&'a MatroskaPacket),
    /// An MP4 packet.
    Mp4(&'a Mp4Packet),
}

#[derive(Debug)]
enum Binding {
    Matroska {
        configuration: Configuration,
        track: usize,
    },
    Mp4 {
        source: SourceId,
        track: u32,
        revision: u64,
        entry: Bytes,
    },
}

/// Reads the AV1 configuration of one track before its first packet.
#[derive(Debug)]
pub struct Av1BridgeSetup {
    pool: Budget,
    binding: Option<Binding>,
    phase: Phase,
    source: SourceId,
    config_limits: Av1ConfigLimits,
    packet_limits: Av1TemporalUnitLimits,
}

/// How far an [`Av1BridgeSetup`] has read.
#[expect(
    clippy::large_enum_variant,
    reason = "one setup per track, stepped in place; a box would be an allocation the pool does not charge"
)]
#[derive(Debug)]
enum Phase {
    /// The MP4 sample entry's boxes, and its `av1C` record once seen.
    Entry {
        children: BoxChildren,
        record: Option<Bytes>,
    },
    /// The configuration record, not yet parsed.
    Record(Bytes),
    /// The configuration record being parsed.
    Parse(Av1ConfigParser),
    /// A Matroska track without CodecPrivate: no record to read.
    Unconfigured,
}

/// Frames the packets of one bound AV1 track as temporal units.
#[derive(Debug)]
pub struct Av1Bridge {
    binding: Binding,
    configuration: Option<Av1Configuration>,
    limits: Av1TemporalUnitLimits,
}

impl Av1BridgeSetup {
    /// The source identifier is the owning player's input identity.
    pub fn new(
        pool: &Budget,
        source: SourceId,
        packet: Av1Input<'_>,
        config_limits: Av1ConfigLimits,
        packet_limits: Av1TemporalUnitLimits,
    ) -> Result<Self> {
        match packet {
            Av1Input::Matroska(packet) => Self::for_matroska(
                pool,
                source,
                &packet.configuration,
                packet.packet.track,
                config_limits,
                packet_limits,
            ),
            Av1Input::Mp4(packet) => {
                if packet.source.source != source {
                    return Err(Error::SourceMismatch);
                }
                Self::for_mp4(
                    pool,
                    source,
                    &packet.configuration,
                    config_limits,
                    packet_limits,
                )
            }
        }
    }

    /// Bind the selected track before the first packet of a Matroska generation.
    pub fn for_matroska(
        pool: &Budget,
        source: SourceId,
        configuration: &Configuration,
        track: usize,
        config_limits: Av1ConfigLimits,
        packet_limits: Av1TemporalUnitLimits,
    ) -> Result<Self> {
        if !configuration.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        if configuration.tracks().get(track).map(|t| t.codec.as_str()) != Some("V_AV1") {
            return Err(Error::Invalid("source track is not AV1"));
        }
        let init = configuration
            .initialization(track)
            .ok_or(Error::Invalid("missing Matroska track configuration"))?;
        if init.data.len() > config_limits.maximum_record_bytes {
            return Err(Error::Limit {
                requested: init.data.len(),
                maximum: config_limits.maximum_record_bytes,
            });
        }
        Ok(Self {
            pool: pool.clone(),
            binding: Some(Binding::Matroska {
                configuration: configuration.clone(),
                track,
            }),
            phase: configuration
                .initialization_bytes(track)
                .map_or(Phase::Unconfigured, Phase::Record),
            source,
            config_limits,
            packet_limits,
        })
    }

    /// Bind the checked MP4 sample description to the producer's input identity.
    pub fn for_mp4(
        pool: &Budget,
        source: SourceId,
        configuration: &Mp4Configuration,
        config_limits: Av1ConfigLimits,
        packet_limits: Av1TemporalUnitLimits,
    ) -> Result<Self> {
        if !matches!(&configuration.description.format, b"av01" | b"dav1") {
            return Err(Error::Invalid("source entry is not AV1"));
        }
        let entry = configuration.description.raw().bytes();
        if !entry.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        let children = configuration
            .description
            .extensions(EntryLayout::Visual, Limits::default())?;
        Ok(Self {
            pool: pool.clone(),
            binding: Some(Binding::Mp4 {
                source,
                track: configuration.track.track_id,
                revision: configuration.revision,
                entry: entry.clone(),
            }),
            phase: Phase::Entry {
                children,
                record: None,
            },
            source,
            config_limits,
            packet_limits,
        })
    }

    /// Reads the configuration within `work`; `Ready` yields the bridge once. A failure
    /// other than backpressure or allocation is final.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<Av1Bridge>> {
        let result = self.advance(work, cancel);
        if let Err(error) = &result
            && !matches!(error, Error::Backpressure { .. } | Error::Allocation)
        {
            self.binding = None;
            self.phase = Phase::Unconfigured;
        }
        result
    }

    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<Av1Bridge>> {
        if self.binding.is_none() {
            return Ok(BuildStep::Complete);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        loop {
            let configuration = match &mut self.phase {
                Phase::Entry { children, record } => match children.poll(work)? {
                    Next::Yield => return Ok(BuildStep::Yield),
                    Next::End => {
                        let Some(record) = record.take() else {
                            return Err(Error::Invalid("AV1 sample entry has no av1C"));
                        };
                        self.phase = Phase::Record(record);
                        continue;
                    }
                    Next::Item(boxed) => {
                        if boxed.header().kind == *b"av1C" {
                            if record.is_some() {
                                return Err(Error::Invalid("duplicate av1C"));
                            }
                            let bytes = boxed.bytes();
                            *record = Some(
                                bytes
                                    .slice(usize::from(boxed.header().header_size)..bytes.len())?,
                            );
                        }
                        return Ok(BuildStep::Yield);
                    }
                },
                Phase::Record(record) => {
                    let parser = Av1ConfigParser::new(
                        &self.pool,
                        self.source,
                        record.clone(),
                        self.config_limits,
                    )?;
                    self.phase = Phase::Parse(parser);
                    continue;
                }
                Phase::Parse(parser) => match parser.step(work, cancel)? {
                    BuildStep::Yield => return Ok(BuildStep::Yield),
                    BuildStep::Ready(config) => {
                        Av1TemporalUnitConfig::new(&config)?;
                        Some(config)
                    }
                    BuildStep::Complete => {
                        // A configuration parser produces Ready before Complete.
                        return Err(Error::Invalid("AV1 configuration already consumed"));
                    }
                },
                Phase::Unconfigured => None,
            };
            self.phase = Phase::Unconfigured;
            return Ok(match self.binding.take() {
                Some(binding) => BuildStep::Ready(Av1Bridge {
                    binding,
                    configuration,
                    limits: self.packet_limits,
                }),
                None => BuildStep::Complete,
            });
        }
    }
}

impl Av1Bridge {
    /// Starts framing `packet`. Fails with `Invalid` for a packet of another track,
    /// configuration or source.
    pub fn packet<'a>(&'a self, packet: Av1Input<'a>) -> Result<Av1TemporalUnitJob<'a>> {
        let (bytes, random_access) = match (&self.binding, packet) {
            (
                Binding::Matroska {
                    configuration,
                    track,
                },
                Av1Input::Matroska(packet),
            ) if packet.packet.track == *track
                && packet.configuration.revision() == configuration.revision()
                && packet.configuration.generation() == configuration.generation()
                && std::ptr::eq(packet.configuration.tracks(), configuration.tracks()) =>
            {
                (packet.packet.data.as_ref(), packet.packet.keyframe)
            }
            (
                Binding::Mp4 {
                    source,
                    track,
                    revision,
                    entry,
                },
                Av1Input::Mp4(packet),
            ) if packet.source.source == *source
                && packet.configuration.track.track_id == *track
                && packet.configuration.revision == *revision
                && std::ptr::eq(
                    packet.configuration.description.raw().bytes().as_ref(),
                    entry.as_ref(),
                ) =>
            {
                (
                    packet.source.payload.as_ref(),
                    packet.source.sample.access == Access::ContainerSync,
                )
            }
            _ => {
                return Err(Error::Invalid(
                    "source configuration changed; configure AV1 bridge before packet",
                ));
            }
        };
        let configuration = if random_access {
            self.configuration
                .as_ref()
                .map(Av1TemporalUnitConfig::new)
                .transpose()?
        } else {
            None
        };
        Av1TemporalUnitJob::new(bytes, configuration, random_access, self.limits)
    }
}
