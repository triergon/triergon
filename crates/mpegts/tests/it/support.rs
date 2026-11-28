//! Helpers the test modules share.

/// The CRC-32 of H.222.0 Annex A over `data`, by polynomial long division rather than the
/// production CRC's table update.
pub fn crc(data: &[u8]) -> u32 {
    let mut value = 0xffff_ffff_u64;
    for byte in data {
        value = (value << 8) ^ (u64::from(*byte) << 32);
        for shift in (0..8).rev() {
            if value & (1_u64 << (32 + shift)) != 0 {
                value ^= 0x1_04c1_1db7_u64 << shift;
            }
        }
    }
    value as u32
}

/// Context for an ordered carrier in a fixture with a fixed source epoch.
pub fn context(
    ordinal: u64,
    epochs: triergon_mpegts::SourceEpochs,
) -> triergon_mpegts::compat::pes::SourceContext {
    triergon_mpegts::compat::pes::SourceContext {
        source_event_ordinal: ordinal,
        epochs,
        byte_run_epoch: None,
    }
}

/// Scope used by the AVC fixture's ordinary and fault-aware observers.
pub fn avc_scope(
    epochs: triergon_mpegts::SourceEpochs,
) -> triergon_mpegts::compat::pes::DemuxScope {
    triergon_mpegts::compat::pes::DemuxScope {
        program: 1,
        pid: 256,
        stream_type: triergon_mpegts::psi::stream_type::H264,
        stream_id: triergon_mpegts::pes::stream_id::VIDEO_FIRST,
        entity: triergon_core::SourceId(1),
        epochs,
    }
}

/// The scope used by a fixture's seek.
pub fn seek_options(
    epochs: Option<triergon_mpegts::SourceEpochs>,
    entities: Option<&[triergon_mpegts::reader::SeekEntity]>,
    index_entries: Option<std::num::NonZeroUsize>,
) -> triergon_mpegts::reader::SeekOptions<'_> {
    triergon_mpegts::reader::SeekOptions {
        epochs,
        entities,
        index_entries,
    }
}
