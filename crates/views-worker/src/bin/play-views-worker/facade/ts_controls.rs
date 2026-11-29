//! Original carrier, continuity, PSI and PES records from the neutral facade.

use std::io::{Cursor, Write};

use triergon::mpegts::ReaderEvent;
use triergon::mpegts::reader::{ObservationKind, SourceEventView};
use triergon::mpegts::stream::TraceEvent;
use triergon::mpegts::transport::ContinuityOutcome;
use triergon::{AnyOther, Blocking, Budget, Event};

use super::{Operation, Totals, reader, transport_size};

fn continuity(
    work: &mut Totals,
    trace: &mut Option<&mut dyn Write>,
    pid: u16,
    outcome: ContinuityOutcome,
) -> Result<(), String> {
    let pid = u64::from(pid);
    let code = match outcome {
        ContinuityOutcome::First => 0,
        ContinuityOutcome::Continuous => 1,
        ContinuityOutcome::Duplicate => 2,
        ContinuityOutcome::ExcessDuplicate => 3,
        ContinuityOutcome::SignalledDiscontinuity => 4,
        ContinuityOutcome::Lost { expected, actual } => {
            return work.record_trace(
                trace,
                2,
                &[pid, 5, u64::from(expected), u64::from(actual)],
                &[],
            );
        }
        ContinuityOutcome::Damaged => 6,
        ContinuityOutcome::Null => 7,
    };
    work.record_trace(trace, 2, &[pid, code], &[])
}

fn source_event(
    work: &mut Totals,
    trace: &mut Option<&mut dyn Write>,
    event: SourceEventView<'_>,
) -> Result<(), String> {
    match event {
        SourceEventView::Other(TraceEvent::Continuity { pid, outcome }) => {
            continuity(work, trace, *pid, *outcome)
        }
        SourceEventView::Other(TraceEvent::Section(section)) => work.record_trace(
            trace,
            3,
            &[
                u64::from(section.pid()),
                u64::from(section.crc_remainder().ok_or("PSI control has no CRC")?),
            ],
            section.bytes(),
        ),
        SourceEventView::Pat(table) => {
            let fields: Vec<_> = std::iter::once(u64::from(table.header.extension))
                .chain(table.programs.as_slice().iter().flat_map(|program| {
                    [u64::from(program.program_number), u64::from(program.pid)]
                }))
                .collect();
            work.record_trace(trace, 4, &fields, &[])
        }
        SourceEventView::ProgramMap {
            map,
            active,
            configuration_epoch,
        } => {
            let fields: Vec<_> = [
                u64::from(map.header.extension),
                u64::from(map.pcr_pid),
                u64::from(active),
                configuration_epoch,
            ]
            .into_iter()
            .chain(
                map.streams
                    .as_slice()
                    .iter()
                    .flat_map(|stream| [u64::from(stream.stream_type), u64::from(stream.pid)]),
            )
            .collect();
            work.record_trace(trace, 5, &fields, &map.source)
        }
        SourceEventView::Pes(pes) => {
            let payload: Vec<_> = pes.payload().flatten().copied().collect();
            work.record_trace(trace, 6, &[u64::from(pes.pid)], pes.header.as_bytes())?;
            work.record_trace(
                trace,
                9,
                &[u64::from(pes.pid), pes.elementary_offset],
                &payload,
            )
        }
        SourceEventView::Other(TraceEvent::Finished) => work.record_trace(trace, 7, &[], &[]),
        other => Err(format!(
            "unexpected source event in transport control: {other:?}"
        )),
    }
}

fn fault_fields(fault: &triergon::mpegts::stream::TraceFault) -> Result<[u64; 3], String> {
    use triergon::Error;
    use triergon::mpegts::stream::FaultKind;

    let pid = fault.pid.ok_or("continuity diagnostic has no PID")?;
    if fault.kind != FaultKind::Continuity
        || fault.error != Error::Invalid("TS continuity loss")
        || fault.rejected.is_some()
    {
        return Err(format!("unexpected control diagnostic: {fault:?}"));
    }
    Ok([
        u64::from(pid),
        fault.location.source.0,
        fault.location.offset,
    ])
}

fn boundary_source(
    event: SourceEventView<'_>,
    work: &mut Totals,
    trace: &mut Option<&mut dyn Write>,
) -> Result<(), String> {
    match event {
        SourceEventView::Other(TraceEvent::Continuity { pid, outcome }) => {
            continuity(work, trace, *pid, *outcome)
        }
        SourceEventView::Other(TraceEvent::Timeline {
            program,
            clock_epoch,
        }) => work.record_trace(trace, 10, &[u64::from(*program), *clock_epoch], &[]),
        SourceEventView::Other(TraceEvent::Diagnostic(fault)) => {
            work.record_trace(trace, 11, &fault_fields(fault)?, &[])
        }
        SourceEventView::Other(TraceEvent::Finished) => work.record_trace(trace, 7, &[], &[]),
        // Private carriage remains inspectable through its validated source PES
        // even though the reader cannot publish a complete access unit for it.
        SourceEventView::Pes(pes) if pes.header.stream_id == 0xbd => {
            let span = pes
                .header_source_ranges
                .as_slice()
                .first()
                .ok_or("private PES has no span")?;
            work.record_trace(
                trace,
                19,
                &[u64::from(pes.pid), span.entity.0, span.offset],
                pes.header.as_bytes(),
            )?;
            let payload: Vec<_> = pes.payload().flatten().copied().collect();
            work.record_trace(trace, 20, &[], &payload)
        }
        SourceEventView::Pat(_)
        | SourceEventView::Other(TraceEvent::Section(_))
        | SourceEventView::ProgramMap { .. }
        | SourceEventView::Pes(_) => Ok(()),
        other => Err(format!(
            "unexpected source event at transport boundary: {other:?}"
        )),
    }
}

fn interrupted_access_unit(
    track: &triergon::mpegts::Track,
    range: std::ops::Range<u64>,
    cause: SourceEventView<'_>,
    work: &mut Totals,
    trace: &mut Option<&mut dyn Write>,
) -> Result<(), String> {
    let prefix = [u64::from(track.stream().pid), range.start, range.end];
    match cause {
        SourceEventView::Other(TraceEvent::Diagnostic(fault)) => {
            let [pid, source, offset] = fault_fields(fault)?;
            let [track, from, to] = prefix;
            work.record_trace(trace, 12, &[track, from, to, pid, source, offset], &[])
        }
        SourceEventView::Other(TraceEvent::Timeline {
            program,
            clock_epoch,
        }) => {
            let [track, from, to] = prefix;
            work.record_trace(
                trace,
                13,
                &[track, from, to, u64::from(*program), *clock_epoch],
                &[],
            )
        }
        other => Err(format!("unexpected access-unit interruption: {other:?}")),
    }
}

fn interrupted_pes(
    source: SourceEventView<'_>,
    boundary: SourceEventView<'_>,
    work: &mut Totals,
    trace: &mut Option<&mut dyn Write>,
) -> Result<(), String> {
    let (
        SourceEventView::Pes(pes),
        SourceEventView::ProgramMap {
            map,
            active: true,
            configuration_epoch,
        },
    ) = (source, boundary)
    else {
        return Err(format!(
            "expected a PES crossing a current PMT: {source:?} / {boundary:?}"
        ));
    };
    let span = pes
        .header_source_ranges
        .as_slice()
        .first()
        .ok_or("interrupted PES has no span")?;
    work.record_trace(
        trace,
        14,
        &[
            u64::from(pes.pid),
            span.entity.0,
            span.offset,
            pes.elementary_offset,
            pes.epochs.configuration,
            pes.epochs.clock,
            configuration_epoch,
            u64::from(map.pcr_pid),
            u64::from(map.header.version),
        ],
        pes.header.as_bytes(),
    )?;
    let payload: Vec<_> = pes.payload().flatten().copied().collect();
    work.record_trace(trace, 15, &[], &payload)
}

fn packet_boundary(
    kind: u64,
    packet: &triergon::mpegts::reader::FramedSource,
    work: &mut Totals,
    trace: &mut Option<&mut dyn Write>,
) -> Result<(), String> {
    let range = packet.elementary_range();
    work.record_trace(
        trace,
        kind,
        &[
            packet.track().0,
            range.start,
            range.end,
            packet.epochs().clock,
        ],
        packet.payload(),
    )
}

pub(super) fn prepare<'a>(
    input: &'a [u8],
    size: &str,
    boundary: bool,
) -> Result<Operation<'a>, String> {
    let (_, format) = transport_size(size)?;
    let pool = Budget::new(64 << 20).map_err(|error| error.to_string())?;
    Ok(Operation {
        name: "facade-mpegts-controls",
        run: Box::new(move |work, mut trace| {
            let reader = reader(input, &pool, format)?;
            let mut driver = Blocking::seekable(reader, Cursor::new(input), &pool);
            while let Some(event) = driver.next_event().map_err(|error| error.to_string())? {
                if boundary {
                    match event {
                        Event::Other(AnyOther::MpegTs(event)) => {
                            boundary_event(event, work, &mut trace)?;
                        }
                        Event::Packet(triergon::AnyPacket::MpegTs(packet)) => {
                            packet_boundary(18, &packet, work, &mut trace)?;
                        }
                        other => {
                            return Err(format!(
                                "unexpected facade event at transport boundary: {other:?}"
                            ));
                        }
                    }
                } else {
                    match event {
                        Event::Other(AnyOther::MpegTs(event)) => {
                            carrier_event(event, work, &mut trace)?;
                        }
                        Event::Packet(_) => {}
                        other => return Err(format!("unexpected transport control: {other:?}")),
                    }
                }
            }
            Ok(())
        }),
    })
}

fn carrier_event(
    event: ReaderEvent,
    work: &mut Totals,
    trace: &mut Option<&mut dyn Write>,
) -> Result<(), String> {
    match event {
        ReaderEvent::Transport(packet) => work.record_trace(
            trace,
            1,
            &[
                packet
                    .source_id
                    .ok_or("facade carrier lacks a source identity")?
                    .0,
                packet.source_offset,
                u64::from(packet.pid),
                u64::from(packet.continuity_counter),
                u64::from(packet.payload_unit_start),
                packet.payload_source_offset,
            ],
            &packet.source,
        ),
        ReaderEvent::Continuity { pid, outcome } => continuity(work, trace, pid, outcome),
        ReaderEvent::Source(event) => source_event(work, trace, event.event()),
        other => Err(format!("unexpected transport control: {other:?}")),
    }
}

fn boundary_event(
    event: ReaderEvent,
    work: &mut Totals,
    trace: &mut Option<&mut dyn Write>,
) -> Result<(), String> {
    match event {
        ReaderEvent::Source(source) => boundary_source(source.event(), work, trace),
        ReaderEvent::Interrupted {
            track,
            elementary_range,
            cause,
        } => interrupted_access_unit(&track, elementary_range, cause.event(), work, trace),
        ReaderEvent::InterruptedPes { source, boundary } => {
            interrupted_pes(source.event(), boundary.event(), work, trace)
        }
        ReaderEvent::FramedObservation {
            kind: ObservationKind::VideoHeaders,
            source: packet,
        } => packet_boundary(16, &packet, work, trace),
        ReaderEvent::Unsupported {
            track,
            error:
                triergon::Error::Unsupported("MPEG-TS carriage has no admitted access-unit framer"),
        } => {
            let stream = track.stream();
            work.record_trace(
                trace,
                17,
                &[u64::from(stream.pid), u64::from(stream.stream_type)],
                &stream.descriptor_bytes,
            )
        }
        ReaderEvent::Transport(_) | ReaderEvent::Continuity { .. } => Ok(()),
        other => Err(format!("unexpected transport boundary event: {other:?}")),
    }
}
