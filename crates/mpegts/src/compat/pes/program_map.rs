//! Bind a compatible PES observer to a stream described by an active program map.
use super::{
    Carriage, DemuxObserver, DemuxScope, DvbSubtitlesDescriptors, PrivateAudioCarriage,
    PrivateAudioDescriptors, RegisteredCarriage,
};
use crate::pes::stream_id;
use crate::psi::{DescriptorNamespace, ElementaryStream, ProgramMap, stream_type};
use crate::{ParseLimits, SourceEpochs};
use triergon_core::{Error, InputCursor, Result};

/// Descriptor rules for choosing a private-audio PES carriage from an active PMT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgramAudio {
    /// Use the signalled TS carriage. Discovering a type 0x06 audio track needs a DVB namespace.
    Signalled,
    /// Use an independent segment's registration rules for private audio.
    Segment,
}

const CARRIAGE_MISMATCH: Error =
    Error::Unsupported("selected PES carriage disagrees with the active PMT");

impl DemuxObserver {
    /// Bind the requested PID and PES carriage to a stream in the active PMT.
    /// The returned carriage is resolved when the request was [`Carriage::AudioFromPmt`].
    /// Unsupported signalling or a PID absent from the map is refused.
    #[inline(always)]
    pub fn for_program_map(
        input: &InputCursor,
        map: &ProgramMap,
        pid: u16,
        requested: Carriage,
        epochs: SourceEpochs,
        limits: ParseLimits,
        audio: ProgramAudio,
    ) -> Result<(Self, Carriage)> {
        let stream = map
            .streams
            .as_slice()
            .iter()
            .find(|stream| stream.pid == pid)
            .ok_or(CARRIAGE_MISMATCH)?;
        Self::for_program_entry(input, map, stream, requested, epochs, limits, audio)
    }

    #[inline(always)]
    pub(super) fn for_program_entry(
        input: &InputCursor,
        map: &ProgramMap,
        stream: &ElementaryStream,
        requested: Carriage,
        epochs: SourceEpochs,
        limits: ParseLimits,
        audio: ProgramAudio,
    ) -> Result<(Self, Carriage)> {
        let mut scope = DemuxScope {
            program: map.header.extension,
            pid: stream.pid,
            stream_type: stream.stream_type,
            stream_id: stream_id::PRIVATE_STREAM_1,
            entity: input.source(),
            epochs,
        };
        let private_audio = PrivateAudioDescriptors {
            program: map.program_descriptors.as_ref(),
            elementary: stream.descriptor_bytes.as_ref(),
        };
        let segment = audio == ProgramAudio::Segment;
        let carriage = match requested {
            Carriage::AudioFromPmt => match stream.stream_type {
                stream_type::PES_PRIVATE_DATA
                    if !segment
                        && !matches!(map.descriptor_namespace, DescriptorNamespace::Dvb) =>
                {
                    return Err(Error::Unsupported(
                        "private PMT audio needs an explicit DVB namespace",
                    ));
                }
                stream_type::PES_PRIVATE_DATA | stream_type::ATSC_AC3 | stream_type::ATSC_EAC3 => {
                    Carriage::PrivateAudio(if segment {
                        PrivateAudioCarriage::from_hls_pmt(
                            stream.stream_type,
                            private_audio,
                            limits,
                        )?
                    } else {
                        PrivateAudioCarriage::from_observed_pmt(
                            stream.stream_type,
                            private_audio,
                            limits,
                        )?
                    })
                }
                other => Carriage::Registered(
                    RegisteredCarriage::from_stream_type(other)
                        .filter(|carriage| carriage.stream_id() == stream_id::AUDIO_FIRST)
                        .ok_or(CARRIAGE_MISMATCH)?,
                ),
            },
            fixed => fixed,
        };
        let pool = input.budget().clone();
        let observer = match carriage {
            Carriage::Registered(carriage) => {
                if stream.stream_type != carriage.stream_type() {
                    return Err(CARRIAGE_MISMATCH);
                }
                scope.stream_id = carriage.stream_id();
                Self::new_registered(scope, carriage, pool, limits)
            }
            Carriage::PrivateAudio(carriage) if segment => {
                Self::new_hls_private_audio(scope, carriage, private_audio, pool, limits)
            }
            Carriage::PrivateAudio(carriage) => {
                Self::new_private_audio(scope, carriage, private_audio, pool, limits)
            }
            Carriage::DvbSubtitles => Self::new_dvb_subtitles(
                scope,
                map.descriptor_namespace,
                DvbSubtitlesDescriptors {
                    program: map.program_descriptors.as_ref(),
                    elementary: stream.descriptor_bytes.as_ref(),
                },
                pool,
                limits,
            ),
            Carriage::AudioFromPmt => Err(CARRIAGE_MISMATCH),
        }?;
        Ok((observer, carriage))
    }
}
