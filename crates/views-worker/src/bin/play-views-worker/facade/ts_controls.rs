//! Original carrier, continuity, PSI and PES records from the neutral facade.

use std::io::Cursor;

use triergon::mpegts::ReaderEvent;
use triergon::mpegts::pes::Pes;
use triergon::mpegts::reader::{ObservationKind, SourceEventView};
use triergon::mpegts::stream::TraceEvent;
use triergon::mpegts::transport::ContinuityOutcome;
use triergon::{AnyOther, AnyPacket, Blocking, Budget, Event};
use triergon_harness_runner::Operation;
use views_worker::{Result, Rows, view, words};

use super::{reader, transport_size};

fn continuity(rows: &mut Rows<'_>, pid: u16, outcome: ContinuityOutcome) -> Result {
    let pid = u64::from(pid);
    let code = match outcome {
        ContinuityOutcome::First => 0,
        ContinuityOutcome::Continuous => 1,
        ContinuityOutcome::Duplicate => 2,
        ContinuityOutcome::ExcessDuplicate => 3,
        ContinuityOutcome::SignalledDiscontinuity => 4,
        ContinuityOutcome::Lost { expected, actual } => {
            return rows.row(2, &words![pid, 5, expected, actual]);
        }
        ContinuityOutcome::Damaged => 6,
        ContinuityOutcome::Null => 7,
    };
    rows.row(2, &[pid, code])
}

/// The entity and offset of the first source bytes of a PES header.
fn first_span(pes: &Pes) -> Result<[u64; 2]> {
    let spans = pes.header_source_ranges.as_slice();
    let span = spans.first().ok_or("the PES header has no source span")?;
    Ok([span.entity.0, span.offset])
}

/// A row with the header of a PES and one with its payload, each with its kind and words.
fn pes_rows(
    rows: &mut Rows<'_>,
    pes: &Pes,
    (header, header_words): (u64, &[u64]),
    (payload, payload_words): (u64, &[u64]),
) -> Result {
    rows.row_with(header, header_words, pes.header.as_bytes())?;
    let bytes: Vec<_> = pes.payload().flatten().copied().collect();
    rows.row_with(payload, payload_words, &bytes)
}

fn source_event(rows: &mut Rows<'_>, event: SourceEventView<'_>) -> Result {
    match event {
        SourceEventView::Other(TraceEvent::Continuity { pid, outcome }) => {
            continuity(rows, *pid, *outcome)
        }
        SourceEventView::Other(TraceEvent::Section(section)) => rows.row_with(
            3,
            &words![
                section.pid(),
                section.crc_remainder().ok_or("PSI control has no CRC")?
            ],
            section.bytes(),
        ),
        SourceEventView::Pat(table) => {
            let fields: Vec<_> = std::iter::once(u64::from(table.header.extension))
                .chain(table.programs.as_slice().iter().flat_map(|program| {
                    [u64::from(program.program_number), u64::from(program.pid)]
                }))
                .collect();
            rows.row(4, &fields)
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
            rows.row_with(5, &fields, &map.source)
        }
        SourceEventView::Pes(pes) => {
            let payload = words![pes.pid, pes.elementary_offset];
            pes_rows(rows, pes, (6, &words![pes.pid]), (9, &payload))
        }
        SourceEventView::Other(TraceEvent::Finished) => rows.row(7, &[]),
        other => Err(format!("unexpected source event in transport control: {other:?}").into()),
    }
}

fn fault_fields(fault: &triergon::mpegts::stream::TraceFault) -> Result<[u64; 3]> {
    use triergon::Error;
    use triergon::mpegts::stream::FaultKind;

    let pid = fault.pid.ok_or("continuity diagnostic has no PID")?;
    if fault.kind != FaultKind::Continuity
        || fault.error != Error::Invalid("TS continuity loss")
        || fault.rejected.is_some()
    {
        return Err(format!("unexpected control diagnostic: {fault:?}").into());
    }
    Ok([
        u64::from(pid),
        fault.location.source.0,
        fault.location.offset,
    ])
}

fn boundary_source(event: SourceEventView<'_>, rows: &mut Rows<'_>) -> Result {
    match event {
        SourceEventView::Other(TraceEvent::Continuity { pid, outcome }) => {
            continuity(rows, *pid, *outcome)
        }
        SourceEventView::Other(TraceEvent::Timeline {
            program,
            clock_epoch,
        }) => rows.row(10, &words![*program, *clock_epoch]),
        SourceEventView::Other(TraceEvent::Diagnostic(fault)) => {
            rows.row(11, &fault_fields(fault)?)
        }
        SourceEventView::Other(TraceEvent::Finished) => rows.row(7, &[]),
        // Private carriage remains inspectable through its validated source PES
        // even though the reader cannot publish a complete access unit for it.
        SourceEventView::Pes(pes) if pes.header.stream_id == 0xbd => {
            let [source, offset] = first_span(pes)?;
            let header = words![pes.pid, source, offset];
            pes_rows(rows, pes, (19, &header), (20, &[]))
        }
        SourceEventView::Pat(_)
        | SourceEventView::Other(TraceEvent::Section(_))
        | SourceEventView::ProgramMap { .. }
        | SourceEventView::Pes(_) => Ok(()),
        other => Err(format!("unexpected source event at transport boundary: {other:?}").into()),
    }
}

fn interrupted_access_unit(
    track: &triergon::mpegts::Track,
    range: std::ops::Range<u64>,
    cause: SourceEventView<'_>,
    rows: &mut Rows<'_>,
) -> Result {
    let prefix = [u64::from(track.stream().pid), range.start, range.end];
    match cause {
        SourceEventView::Other(TraceEvent::Diagnostic(fault)) => {
            let [pid, source, offset] = fault_fields(fault)?;
            let [track, from, to] = prefix;
            rows.row(12, &[track, from, to, pid, source, offset])
        }
        SourceEventView::Other(TraceEvent::Timeline {
            program,
            clock_epoch,
        }) => {
            let [track, from, to] = prefix;
            rows.row(13, &words![track, from, to, *program, *clock_epoch])
        }
        other => Err(format!("unexpected access-unit interruption: {other:?}").into()),
    }
}

fn interrupted_pes(
    source: SourceEventView<'_>,
    boundary: SourceEventView<'_>,
    rows: &mut Rows<'_>,
) -> Result {
    let (
        SourceEventView::Pes(pes),
        SourceEventView::ProgramMap {
            map,
            active: true,
            configuration_epoch,
        },
    ) = (source, boundary)
    else {
        return Err(
            format!("expected a PES crossing a current PMT: {source:?} / {boundary:?}").into(),
        );
    };
    let [source, offset] = first_span(pes)?;
    let header = words![
        pes.pid,
        source,
        offset,
        pes.elementary_offset,
        pes.epochs.configuration,
        pes.epochs.clock,
        configuration_epoch,
        map.pcr_pid,
        map.header.version
    ];
    pes_rows(rows, pes, (14, &header), (15, &[]))
}

fn packet_boundary(
    kind: u64,
    packet: &triergon::mpegts::reader::FramedSource,
    rows: &mut Rows<'_>,
) -> Result {
    let range = packet.elementary_range();
    rows.row_with(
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

pub(crate) fn prepare<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let (size, boundary) = match arguments {
        [size] => (size, false),
        [size, "boundary"] => (size, true),
        _ => return Err("expected SIZE [boundary]".into()),
    };
    let (_, format) = transport_size(size)?;
    let pool = Budget::new(64 << 20)?;
    view("facade-mpegts-controls", move |rows| {
        let reader = reader(input, &pool, format)?;
        let mut driver = Blocking::seekable(reader, Cursor::new(input), &pool);
        while let Some(event) = driver.next_event()? {
            match event {
                Event::Other(AnyOther::MpegTs(event)) if boundary => boundary_event(event, rows)?,
                Event::Other(AnyOther::MpegTs(event)) => carrier_event(event, rows)?,
                Event::Packet(AnyPacket::MpegTs(packet)) if boundary => {
                    packet_boundary(18, &packet, rows)?;
                }
                Event::Packet(_) if !boundary => {}
                other => return Err(format!("unexpected facade event: {other:?}").into()),
            }
        }
        Ok(())
    })
}

fn carrier_event(event: ReaderEvent, rows: &mut Rows<'_>) -> Result {
    match event {
        ReaderEvent::Transport(packet) => rows.row_with(
            1,
            &words![
                packet
                    .source_id
                    .ok_or("facade carrier lacks a source identity")?
                    .0,
                packet.source_offset,
                packet.pid,
                packet.continuity_counter,
                packet.payload_unit_start,
                packet.payload_source_offset
            ],
            &packet.source,
        ),
        ReaderEvent::Continuity { pid, outcome } => continuity(rows, pid, outcome),
        ReaderEvent::Source(event) => source_event(rows, event.event()),
        other => Err(format!("unexpected transport control: {other:?}").into()),
    }
}

fn boundary_event(event: ReaderEvent, rows: &mut Rows<'_>) -> Result {
    match event {
        ReaderEvent::Source(source) => boundary_source(source.event(), rows),
        ReaderEvent::Interrupted {
            track,
            elementary_range,
            cause,
        } => interrupted_access_unit(&track, elementary_range, cause.event(), rows),
        ReaderEvent::InterruptedPes { source, boundary } => {
            interrupted_pes(source.event(), boundary.event(), rows)
        }
        ReaderEvent::FramedObservation {
            kind: ObservationKind::VideoHeaders,
            source: packet,
        } => packet_boundary(16, &packet, rows),
        ReaderEvent::Unsupported {
            track,
            error:
                triergon::Error::Unsupported("MPEG-TS carriage has no admitted access-unit framer"),
        } => {
            let stream = track.stream();
            rows.row_with(
                17,
                &words![stream.pid, stream.stream_type],
                &stream.descriptor_bytes,
            )
        }
        ReaderEvent::Transport(_) | ReaderEvent::Continuity { .. } => Ok(()),
        other => Err(format!("unexpected transport boundary event: {other:?}").into()),
    }
}
