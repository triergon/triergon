//! Bounded admission for a private-audio PES with no syncframe start.
use super::{SpanCursor, Track};
use crate::pes::{Pes, stream_id};
use crate::psi::{DescriptorNamespace, PrivateAudioCarriage, PrivateAudioDescriptors, stream_type};
use crate::reader::{ReaderLimits, UnframedAudioPolicy};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Error, Result, WorkBudget};

pub(super) const NEED_PES: Error = Error::Unsupported("unframed audio requires one finite PES");
const SYNC: Error = Error::Unsupported("unframed audio contains a syncframe start");

pub(super) struct Scan {
    pub(super) carriage: PrivateAudioCarriage,
    cursor: SpanCursor,
    sync_prefix: bool,
}

impl Scan {
    pub(super) fn for_track(track: &Track, limits: ReaderLimits) -> Result<Option<Self>> {
        let stream = track.stream();
        if limits.unframed_audio_policy == UnframedAudioPolicy::Refuse
            || stream.descriptor_namespace() != DescriptorNamespace::Unspecified
            || !matches!(
                stream.stream_type,
                stream_type::PES_PRIVATE_DATA | stream_type::ATSC_AC3 | stream_type::ATSC_EAC3
            )
        {
            return Ok(None);
        }
        let descriptors = PrivateAudioDescriptors {
            program: track.program_map().program_descriptors.as_ref(),
            elementary: stream.descriptor_bytes.as_ref(),
        };
        match PrivateAudioCarriage::from_observed_pmt(
            stream.stream_type,
            descriptors,
            limits.transport,
        ) {
            Ok(carriage) => Ok(Some(Self {
                carriage,
                cursor: SpanCursor::default(),
                sync_prefix: false,
            })),
            Err(Error::Unsupported(_) | Error::Invalid(_) | Error::Truncated) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn check_pes(pes: &Pes, first: bool, maximum: usize) -> Result<()> {
        if !first
            || pes.header.stream_id != stream_id::PRIVATE_STREAM_1
            || pes.header.declared_packet_length == 0
            || pes.payload_len == 0
        {
            return Err(NEED_PES);
        }
        if pes.payload_len > maximum {
            return Err(crate::limit(pes.payload_len, maximum));
        }
        Ok(())
    }

    pub(super) fn step(
        &mut self,
        pes: &Pes,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        while let Some(span) = pes.spans().get(self.cursor.span) {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let bytes = span.as_ref();
            let start = self.cursor.offset;
            let count = work.take((bytes.len() - start).min(4096) as u64) as usize;
            if count == 0 {
                return Ok(false);
            }
            for &byte in &bytes[start..start + count] {
                if self.sync_prefix && byte == 0x77 {
                    return Err(SYNC);
                }
                self.sync_prefix = byte == 0x0b;
            }
            self.cursor.advance(count, bytes.len());
        }
        if self.sync_prefix {
            return Err(SYNC);
        }
        Ok(true)
    }
}
