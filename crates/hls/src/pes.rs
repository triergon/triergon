//! Admission checks every HLS lane makes before accepting a PES.
use triergon_core::{Budget, Error, Result, Time};
use triergon_mpegts::{
    compat::pes::{DemuxPayloadKind, DemuxTimeView, PayloadCursor, PesFacts, PesInput, SpentLists},
    pes::stream_id,
};
use triergon_playback::{TrackKey, compat::pes::AdmittedCarriage};

/// Ticks per second of PES timestamps: the rate of [`triergon_core::TimeBase::HZ_90000`].
pub(crate) const PES_CLOCK_HZ: u32 = 90_000;

/// The accepted PES stream ID and completeness for an elementary reader.
#[derive(Clone, Copy)]
pub(crate) enum PesRule {
    Avc,
    Aac,
    Hevc,
    Dolby,
}

#[inline(always)]
pub(crate) fn admit(
    config: &AdmittedCarriage,
    packet: &PesFacts<'_>,
    pool: &Budget,
    rule: PesRule,
    finite: bool,
) -> Result<()> {
    let (correct_stream, association, damaged) = match rule {
        PesRule::Avc => (
            stream_id::VIDEO.contains(&packet.source_header.stream_id),
            "AVC TS PES track or configuration",
            "AVC TS corrupt or empty PES",
        ),
        PesRule::Aac => (
            packet.stream_id == stream_id::AUDIO_FIRST,
            "HLS AAC PES track or configuration",
            "HLS AAC corrupt or empty PES",
        ),
        PesRule::Hevc => (
            stream_id::VIDEO.contains(&packet.stream_id),
            "HLS HEVC PES track or configuration",
            "HLS HEVC corrupt or empty PES",
        ),
        PesRule::Dolby => (
            packet.stream_id == stream_id::PRIVATE_STREAM_1,
            "HLS Dolby PES track or configuration",
            "HLS Dolby needs a complete clean finite PES",
        ),
    };
    let avc = matches!(rule, PesRule::Avc);
    if config.track
        != (TrackKey::Ts {
            program: packet.program,
            pid: packet.pid,
        })
        || packet.source_epochs.configuration != config.configuration_epoch
        || !correct_stream
        || (!avc && packet.source_header.stream_id != packet.stream_id)
    {
        return Err(Error::Invalid(association));
    }
    let incomplete = if matches!(rule, PesRule::Dolby) {
        !finite || packet.payload_kind != DemuxPayloadKind::DeclaredComplete
    } else {
        packet.payload_kind == DemuxPayloadKind::DeclaredIncomplete
    };
    if packet.is_corrupt() || incomplete || packet.payload_len == 0 || packet.empty {
        return Err(Error::Invalid(damaged));
    }
    if !packet.payload_budget.same_pool(pool) || (!avc && !packet.header_budget.same_pool(pool)) {
        return Err(Error::ForeignPool);
    }
    Ok(())
}

#[inline]
pub(crate) fn available_pes<P>(mailbox: &Option<P>, busy: bool) -> Option<&P> {
    if busy { None } else { mailbox.as_ref() }
}

#[inline]
pub(crate) fn take_payload<P: PesInput>(
    mailbox: &mut Option<P>,
    spent: &mut SpentLists,
) -> Option<PayloadCursor> {
    let (payload, mut header) = mailbox.take()?.into_parts();
    header.clear();
    spent.header = Some(header);
    Some(payload.into_cursor())
}

/// Whether the demux clock view describes this PES and its header's raw stamps.
pub(crate) fn clock_describes(
    clock: &DemuxTimeView,
    packet: &PesFacts<'_>,
    pts_raw33: Option<u64>,
    dts_raw33: Option<u64>,
) -> bool {
    clock.program == packet.program
        && clock.pid == packet.pid
        && clock.source_epochs == packet.source_epochs
        && clock.source_pts_raw33 == pts_raw33
        && clock.source_dts_raw33 == dts_raw33
}

/// The 90 kHz time whose ticks match a PES's raw 33-bit stamp. A PTS-only
/// clock projection can mirror PTS into DTS; an absent stamp stays absent.
pub(crate) fn pes_time(
    raw: Option<u64>,
    ticks: Option<i128>,
    mismatch: &'static str,
) -> Result<Option<Time>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let ticks = ticks
        .filter(|value| value.rem_euclid(1 << 33) == i128::from(raw))
        .ok_or(Error::Invalid(mismatch))?;
    Ok(Some(Time::new(ticks, u128::from(PES_CLOCK_HZ))?))
}
