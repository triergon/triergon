//! AU composition against frozen raw-AU boundaries and literal source clocks.
mod adts_fragments;
mod adts_header_growth;
mod adts_unbounded;
mod direct_audio;
mod dts;
mod dts_hd;
mod dvb;
mod eac3;
mod entities;
mod latm;
mod mpeg_audio;
mod mpeg_video;
mod opaque_video;
mod physical_seek;
mod seek;
mod unframed_audio;

use std::sync::atomic::AtomicBool;
use triergon_core::container::{
    CodecId, ContainerReader, Event, MediaKind, PacketInfo, TrackId, TrackInfo,
};
use triergon_core::{
    Budget, Bytes, Error, InputWindow, SourceCapabilities, SourceFailure, SourceId, Step, Time,
    WorkBudget,
};
use triergon_mpegts::reader::AudioEofPolicy;
use triergon_mpegts::reader::ObservationKind;
use triergon_mpegts::reader::SourceEventView;
use triergon_mpegts::stream::TraceEvent;
use triergon_mpegts::{AccessUnit, Packet, PacketFormat, Reader, ReaderConfig, ReaderEvent};

const ID: SourceId = SourceId(77);
const PROGRAM: u16 = 7;
const PID: u16 = 256;
static OFF: AtomicBool = AtomicBool::new(false);

struct Transport {
    bytes: Vec<u8>,
    counters: [u8; 8192],
}
impl Transport {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            counters: [0; 8192],
        }
    }
    fn payload(&mut self, pid: u16, raw: &[u8]) {
        for (index, chunk) in raw.chunks(184).enumerate() {
            let mut packet = [0xff; 188];
            let cc = &mut self.counters[usize::from(pid)];
            packet[..4].copy_from_slice(&[
                0x47,
                ((pid >> 8) as u8) | if index == 0 { 0x40 } else { 0 },
                pid as u8,
                0x10 | *cc,
            ]);
            *cc = (*cc + 1) & 15;
            let at = if chunk.len() == 184 {
                4
            } else {
                packet[3] |= 0x20;
                packet[4] = (183 - chunk.len()) as u8;
                if packet[4] != 0 {
                    packet[5] = 0;
                }
                188 - chunk.len()
            };
            packet[at..].copy_from_slice(chunk);
            self.bytes.extend_from_slice(&packet);
        }
    }
    fn section(&mut self, pid: u16, mut section: Vec<u8>) {
        let crc = crate::support::crc(&section);
        section.extend_from_slice(&crc.to_be_bytes());
        section.insert(0, 0);
        self.payload(pid, &section);
    }
    fn tables(&mut self, streams: &[(u8, u16, &[u8])], version: u8) {
        if self.bytes.is_empty() {
            self.section(
                0,
                vec![0, 0xb0, 13, 0, 9, 0xc1, 0, 0, 0, PROGRAM as u8, 0xf0, 0],
            );
        }
        let length = 13 + streams.iter().map(|(_, _, d)| 5 + d.len()).sum::<usize>();
        let mut pmt = vec![
            2,
            0xb0 | (length >> 8) as u8,
            length as u8,
            0,
            PROGRAM as u8,
            0xc1 | (version << 1),
            0,
            0,
            0xe1,
            0,
            0xf0,
            0,
        ];
        for (kind, pid, descriptors) in streams {
            pmt.extend_from_slice(&[
                *kind,
                0xe0 | (pid >> 8) as u8,
                *pid as u8,
                0xf0 | (descriptors.len() >> 8) as u8,
                descriptors.len() as u8,
            ]);
            pmt.extend_from_slice(descriptors);
        }
        self.section(4096, pmt);
    }
    fn pes(&mut self, pid: u16, stream_id: u8, body: &[u8], pts: Option<u64>, dts: Option<u64>) {
        let mut optional = Vec::new();
        if let Some(pts) = pts {
            timestamp(&mut optional, if dts.is_some() { 3 } else { 2 }, pts);
        }
        if let Some(dts) = dts {
            timestamp(&mut optional, 1, dts);
        }
        let length = u16::try_from(body.len() + optional.len() + 3).unwrap();
        let mut pes = vec![
            0,
            0,
            1,
            stream_id,
            (length >> 8) as u8,
            length as u8,
            0x80,
            if dts.is_some() {
                0xc0
            } else if pts.is_some() {
                0x80
            } else {
                0
            },
            optional.len() as u8,
        ];
        pes.extend(optional);
        pes.extend_from_slice(body);
        self.payload(pid, &pes);
    }
    fn m2ts(&self) -> Vec<u8> {
        self.bytes
            .chunks(188)
            .enumerate()
            .flat_map(|(i, packet)| {
                let mut out = (0x8000_0000 | i as u32).to_be_bytes().to_vec();
                out.extend_from_slice(packet);
                out
            })
            .collect()
    }
    fn pcr(&mut self, base: u64, discontinuity: bool) {
        let mut packet = [0xff; 188];
        let cc = self.counters[usize::from(PID)].wrapping_sub(1) & 15;
        packet[..6].copy_from_slice(&[
            0x47,
            (PID >> 8) as u8,
            PID as u8,
            0x20 | cc,
            183,
            0x10 | if discontinuity { 0x80 } else { 0 },
        ]);
        packet[6..12].copy_from_slice(&[
            (base >> 25) as u8,
            (base >> 17) as u8,
            (base >> 9) as u8,
            (base >> 1) as u8,
            ((base & 1) as u8) << 7 | 0x7e,
            0,
        ]);
        self.bytes.extend_from_slice(&packet);
    }
}
fn timestamp(out: &mut Vec<u8>, prefix: u8, value: u64) {
    out.extend_from_slice(&[
        (prefix << 4) | ((value >> 29) as u8 & 0x0e) | 1,
        (value >> 22) as u8,
        ((value >> 14) as u8 & 0xfe) | 1,
        (value >> 7) as u8,
        ((value << 1) as u8 & 0xfe) | 1,
    ]);
}

struct Drive<'a> {
    reader: Reader,
    pool: Budget,
    raw: &'a [u8],
    chunk: usize,
    work: u64,
    catalogue: Vec<(u16, u64)>,
    catalogue_epoch_override: Option<u64>,
}
impl<'a> Drive<'a> {
    fn new(raw: &'a [u8], limits: ReaderConfig, chunk: usize, work: u64) -> Self {
        let pool = Budget::new(32 << 20).unwrap();
        let reader = Reader::new(
            &pool,
            ID,
            SourceCapabilities {
                length: None,
                random_access: false,
            },
            limits,
            4096,
        )
        .unwrap();
        Self {
            reader,
            pool,
            raw,
            chunk,
            work,
            catalogue: Vec::new(),
            catalogue_epoch_override: None,
        }
    }
    fn next(&mut self) -> Result<Option<Event<Packet, ReaderEvent>>, Error> {
        for _ in 0..2_000_000 {
            let mut work = WorkBudget::new(self.work);
            let step = self.reader.step(&mut work, &OFF)?;
            assert!(work.spent() <= self.work);
            match step {
                Step::Ready(event) => {
                    if let Event::Other(ReaderEvent::Source(source)) = &event
                        && let SourceEventView::ProgramMap {
                            map,
                            active: true,
                            configuration_epoch,
                        } = source.event()
                    {
                        self.catalogue = map
                            .streams
                            .as_slice()
                            .iter()
                            .map(|stream| {
                                (
                                    stream.pid,
                                    self.catalogue_epoch_override
                                        .filter(|_| stream.pid == PID)
                                        .unwrap_or(configuration_epoch),
                                )
                            })
                            .collect();
                    } else if matches!(&event, Event::Other(ReaderEvent::Source(source))
                        if matches!(source.event(), SourceEventView::Pat(_)))
                        && self.reader.tracks().is_empty()
                    {
                        self.catalogue.clear();
                    }
                    self.assert_catalogue();
                    return Ok(Some(event));
                }
                Step::Yield => self.assert_catalogue(),
                Step::Backpressure(p) => {
                    return Err(Error::Backpressure(p));
                }
                Step::NeedInput(r) => {
                    let at = usize::try_from(r.offset).unwrap();
                    if at == self.raw.len() {
                        self.reader.finish(r.source, r.token)?;
                    } else {
                        let end = self.raw.len().min(at + self.chunk.min(r.maximum));
                        let bytes = Bytes::copy_from_slice(&self.pool, &self.raw[at..end])?;
                        self.reader
                            .provide(&InputWindow::new(r.source, r.token, r.offset, bytes)?)?;
                    }
                }
                Step::End(end) => {
                    assert_eq!(end.source, ID);
                    assert_eq!(end.offset, self.raw.len() as u64);
                    return Ok(None);
                }
            }
        }
        panic!("AU reader made no bounded progress");
    }
    fn assert_catalogue(&self) {
        assert_eq!(
            self.reader
                .tracks()
                .iter()
                .map(|track| (track.stream().pid, track.configuration_epoch()))
                .collect::<Vec<_>>(),
            self.catalogue
        );
    }
}

#[test]
fn avc_and_hevc_are_full_source_aus_across_pes_and_carriers() {
    for (kind, raw, golden) in [
        (
            0x1b,
            include_bytes!("../../../framing/fixtures/raw-annex-b/avc-aud0.h264").as_slice(),
            include_str!("../../../framing/fixtures/raw-annex-b/avc-aud0.packets"),
        ),
        (
            0x24,
            include_bytes!("../../../framing/fixtures/raw-annex-b/hevc-aud0.hevc").as_slice(),
            include_str!("../../../framing/fixtures/raw-annex-b/hevc-aud0.packets"),
        ),
    ] {
        let mut ts = Transport::new();
        ts.tables(&[(kind, PID, &[])], 0);
        // Split a start code and a large coded picture between finite PES.
        let cut = 2;
        ts.pes(PID, 0xe0, &raw[..cut], Some(90_000), None);
        ts.pes(PID, 0xe0, &raw[cut..], Some(180_000), Some(170_000));
        for (chunk, work, format) in [
            (1, 1, PacketFormat::Ts188),
            (4096, 8192, PacketFormat::M2ts192),
        ] {
            let m2ts = ts.m2ts();
            let input = if format == PacketFormat::Ts188 {
                &ts.bytes
            } else {
                &m2ts
            };
            let mut drive = Drive::new(
                input,
                ReaderConfig {
                    format,
                    ..ReaderConfig::default()
                },
                chunk,
                work,
            );
            let mut packets = Vec::new();
            let mut transports = 0;
            let mut pes_count = 0;
            let mut finished = false;
            while let Some(event) = drive.next().unwrap() {
                match event {
                    Event::Packet(packet) => {
                        assert!(!finished);
                        packets.push(packet);
                    }
                    Event::Other(ReaderEvent::Transport(_)) => transports += 1,
                    Event::Other(ReaderEvent::Source(source)) => match source.event() {
                        SourceEventView::Pes(_) => pes_count += 1,
                        SourceEventView::Other(TraceEvent::Finished) => finished = true,
                        SourceEventView::Other(TraceEvent::Diagnostic(fault)) => {
                            panic!("unexpected source fault: {fault:?}")
                        }
                        _ => (),
                    },
                    Event::Other(ReaderEvent::Unsupported { error, .. }) => panic!("{error:?}"),
                    Event::Other(ReaderEvent::Interrupted { .. }) => panic!("uninterrupted source"),
                    _ => (),
                }
            }
            assert!(finished);
            assert_eq!(pes_count, 2);
            assert_eq!(transports, input.len() / format.bytes());
            assert_eq!(packets.len(), 12);
            for (packet, line) in packets.iter().zip(golden.lines()) {
                let fields: Vec<u64> = line
                    .split_ascii_whitespace()
                    .map(|s| s.parse().unwrap())
                    .collect();
                let range = fields[0] as usize..(fields[0] + fields[1]) as usize;
                assert_eq!(packet.payload(), &raw[range.clone()]);
                let mut from_pes = Vec::new();
                for source in packet.sources() {
                    let SourceEventView::Pes(pes) = source.pes.event() else {
                        unreachable!()
                    };
                    let bytes: Vec<_> = pes.payload().flatten().copied().collect();
                    from_pes.extend_from_slice(&bytes[source.payload_range.clone()]);
                }
                assert_eq!(from_pes, packet.payload());
                assert_eq!(
                    packet.elementary_range(),
                    range.start as u64..range.end as u64
                );
                assert!(matches!(packet.access_unit(), AccessUnit::Video(unit) if unit.has_vcl));
                assert_eq!(
                    packet
                        .sources()
                        .iter()
                        .map(|source| source.elementary_range.end - source.elementary_range.start)
                        .sum::<u64>(),
                    packet.payload().len() as u64
                );
                assert_eq!(packet.track(), TrackId(u64::from(PID)));
                assert_eq!(packet.track_info().program(), PROGRAM);
                assert_eq!(packet.track_info().stream().stream_type, kind);
            }
            assert_eq!(packets[0].pts(), Some(90_000));
            assert_eq!(packets[0].dts(), None);
            assert_eq!(packets[1].pts(), Some(180_000));
            assert_eq!(packets[1].dts(), Some(170_000));
            assert!(
                packets[2..]
                    .iter()
                    .all(|packet| packet.pts().is_none() && packet.dts().is_none())
            );
            assert_eq!(drive.reader.track_count(), 1);
            let used = drive.pool.used();
            let retained = packets[0].clone();
            assert_eq!(used, drive.pool.used());
            drive.reader.close();
            assert_eq!(retained.payload(), packets[0].payload());
            drop(packets);
            drop(retained);
            assert_eq!(drive.pool.used(), Budget::control_storage_bytes());
        }
    }
}

#[test]
fn tables_are_read_whatever_their_reserved_bits() {
    // H.222.0 §2.1 asks an encoder to set reserved bits to '1'; a reader ignores them.
    let raw = include_bytes!("../../../framing/fixtures/raw-annex-b/avc-aud0.h264");
    let read = |reserved: u8| {
        let mut ts = Transport::new();
        let syntax = 0x80 | (reserved & 0x30);
        let version = (reserved & 0xc0) | 1;
        let pid = |pid: u16| [(reserved & 0xe0) | (pid >> 8) as u8, pid as u8];
        let length = |bytes: usize| [(reserved & 0xf0) | (bytes >> 8) as u8, bytes as u8];
        let mut pat = vec![0, syntax, 13, 0, 9, version, 0, 0, 0, PROGRAM as u8];
        pat.extend(pid(4096));
        ts.section(0, pat);
        // An AVC video descriptor whose five reserved bits follow the same pattern.
        let avc = [0x28, 4, 100, 0, 42, 0xe0 | (reserved & 0x1f)];
        let mut pmt = vec![2, syntax, 24, 0, PROGRAM as u8, version, 0, 0];
        pmt.extend(pid(PID));
        pmt.extend(length(0));
        pmt.push(0x1b);
        pmt.extend(pid(PID));
        pmt.extend(length(avc.len()));
        pmt.extend(avc);
        ts.section(4096, pmt);
        ts.pes(PID, 0xe0, raw, Some(90_000), None);
        let mut drive = Drive::new(&ts.bytes, ReaderConfig::default(), 4096, 8192);
        let mut packets = Vec::new();
        while let Some(event) = drive.next().unwrap() {
            if let Event::Packet(packet) = event {
                let stream = packet.track_info().stream();
                packets.push((
                    packet.payload().to_vec(),
                    packet.pts(),
                    (stream.pid, stream.stream_type),
                    stream.descriptor_bytes.as_ref()[..5].to_vec(),
                ));
            }
        }
        packets
    };
    let set = read(0xff);
    assert_eq!(set.len(), 12);
    assert_eq!(set[0].2, (PID, 0x1b));
    assert_eq!(read(0), set);
}

fn adts(body: &[u8]) -> Vec<u8> {
    let length = body.len() + 7;
    let mut frame = vec![
        0xff,
        0xf1,
        0x4c,
        0x80 | (length >> 11) as u8,
        (length >> 3) as u8,
        ((length & 7) << 5) as u8 | 0x1f,
        0xfc,
    ];
    frame.extend_from_slice(body);
    frame
}

#[test]
fn complete_carriers_share_only_bounded_input_storage() {
    use triergon_core::BudgetVec;

    let frame = adts(&[0x32; 321]);
    let mut ts = Transport::new();
    ts.tables(&[(0x0f, PID, &[])], 0);
    ts.pes(PID, 0xc0, &frame, Some(90_000), None);
    for (capacity, shares) in [(ts.bytes.len(), true), (129 * 1024, false)] {
        let pool = Budget::new(8 << 20).unwrap();
        let mut bytes = BudgetVec::new(&pool);
        bytes.try_reserve_exact(capacity).unwrap();
        bytes.try_extend_from_slice(&ts.bytes).unwrap();
        let input = bytes.freeze().unwrap();
        let mut reader = Reader::new(
            &pool,
            ID,
            SourceCapabilities {
                length: None,
                random_access: false,
            },
            ReaderConfig::default(),
            ts.bytes.len(),
        )
        .unwrap();
        let request = reader.request().unwrap();
        reader
            .provide(&InputWindow::new(ID, request.token, 0, input.clone()).unwrap())
            .unwrap();
        let mut found = false;
        for _ in 0..2_000 {
            match reader.step(&mut WorkBudget::new(4096), &OFF).unwrap() {
                Step::Ready(Event::Packet(packet)) => {
                    assert_eq!(packet.payload(), frame);
                    let SourceEventView::Pes(pes) = packet.sources()[0].pes.event() else {
                        panic!("expected original PES");
                    };
                    assert!(pes.spans().len() > 1);
                    for span in pes.spans() {
                        assert_eq!(span.backing_bytes().shares_storage_with(&input), shares);
                    }
                    found = true;
                }
                Step::NeedInput(request) => reader.finish(ID, request.token).unwrap(),
                Step::End(_) => break,
                _ => (),
            }
        }
        assert!(found);
    }
}

#[test]
fn audio_anchors_wait_for_the_next_frame_start_and_missing_dts_stays_absent() {
    let frames = [adts(b"first"), adts(b"second"), adts(b"third")];
    let body = frames.concat();
    let second_cut = frames[0].len() + frames[1].len() + 2;
    let mut ts = Transport::new();
    ts.tables(&[(0x0f, PID, &[])], 0);
    ts.pes(PID, 0xc0, &body[..5], Some(90_000), None);
    ts.pes(PID, 0xc0, &body[5..second_cut], Some(180_000), None);
    ts.pes(PID, 0xc0, &body[second_cut..], Some(270_000), None);
    let mut drive = Drive::new(&ts.bytes, ReaderConfig::default(), 1, 1);
    let mut packets = Vec::new();
    let mut pressure = None;
    let mut refused = 0;
    loop {
        match drive.next() {
            Ok(Some(Event::Packet(packet))) => packets.push(packet),
            Ok(Some(Event::Other(ReaderEvent::Source(event))))
                if matches!(event.event(), SourceEventView::Pes(_)) =>
            {
                pressure = Some(drive.pool.reserve(drive.pool.available()).unwrap());
            }
            Err(Error::Backpressure { .. }) if pressure.is_some() => {
                drop(pressure.take());
                refused += 1;
            }
            Ok(Some(_)) => (),
            Ok(None) => break,
            Err(error) => panic!("{error:?}"),
        }
    }
    assert_eq!(refused, 3);
    assert_eq!(packets.len(), frames.len());
    assert_eq!(
        packets.iter().map(PacketInfo::pts).collect::<Vec<_>>(),
        [Some(90_000), Some(180_000), None]
    );
    for (packet, frame) in packets.iter().zip(frames) {
        assert_eq!(packet.payload(), frame);
        assert_eq!(packet.dts(), None);
        assert_eq!(
            packet.sample_duration(),
            Some(Time::new(1024, 48_000).unwrap())
        );
        assert_eq!(packet.duration(), Some(1920));
    }
}

#[test]
fn retained_carrier_keeps_only_its_source_storage_after_close() {
    let mut ts = Transport::new();
    ts.payload(PID, b"payload");
    let raw = ts.m2ts();
    let limits = ReaderConfig {
        format: PacketFormat::M2ts192,
        ..ReaderConfig::default()
    };
    let mut drive = Drive::new(&raw, limits, 7, 1);
    let Some(Event::Other(ReaderEvent::Transport(packet))) = drive.next().unwrap() else {
        panic!("expected the complete carrier");
    };
    let charge = packet.source.retained_storage_bytes();
    let retained = packet.clone();
    drive.reader.close();
    drop(packet);

    let baseline = Budget::control_storage_bytes();
    assert_eq!(drive.pool.used(), baseline + charge);
    assert_eq!(retained.source_id, Some(ID));
    assert_eq!(retained.source_offset, 0);
    assert_eq!(retained.source.as_ref(), raw);
    assert_eq!(retained.prefix.as_ref().unwrap().as_ref(), &raw[..4]);
    assert_eq!(retained.payload.as_ref().unwrap().as_ref(), b"payload");
    drop(retained);
    assert_eq!(drive.pool.used(), baseline);
}

#[test]
fn unknown_and_private_carriages_keep_every_source_fact_and_report_a_gap() {
    let descriptors = [0xee, 1, 7, 0xee, 1, 7];
    let mut ts = Transport::new();
    ts.tables(&[(0x99, PID, &descriptors), (0x81, PID + 1, &[])], 0);
    ts.pes(PID, 0xbd, b"opaque private body", None, None);
    let mut drive = Drive::new(&ts.bytes, ReaderConfig::default(), 7, 3);
    let mut gaps = 0;
    let mut pes = None;
    while let Some(event) = drive.next().unwrap() {
        match event {
            Event::Packet(_) => panic!("PES must not be exposed as an AU"),
            Event::Other(ReaderEvent::Unsupported { track, .. }) => {
                assert_eq!(track.codec(), CodecId::Other);
                gaps += 1;
            }
            Event::Other(ReaderEvent::Source(source))
                if matches!(source.event(), SourceEventView::Pes(_)) =>
            {
                pes = Some(source);
            }
            _ => (),
        }
    }
    assert_eq!(gaps, 2);
    let track = drive.reader.track(0).unwrap();
    assert_eq!(track.stream().descriptor_bytes.as_ref(), descriptors);
    assert_eq!(track.kind(), MediaKind::Unknown);
    assert_eq!(
        (track.codec(), track.codec_tag()),
        (CodecId::Other, &[0x99][..])
    );
    let pes = pes.unwrap();
    let SourceEventView::Pes(body) = pes.event() else {
        unreachable!()
    };
    assert_eq!(
        body.payload().flatten().copied().collect::<Vec<_>>(),
        b"opaque private body"
    );
    assert_eq!(body.pid, PID);
    let used = drive.pool.used();
    let alias = pes.clone();
    assert_eq!(used, drive.pool.used());
    drive.reader.close();
    assert!(matches!(alias.event(), SourceEventView::Pes(_)));
}

#[test]
fn zero_work_cancel_reset_and_old_completions_preserve_input_identity() {
    let pool = Budget::new(1 << 20).unwrap();
    let mut reader = Reader::new(
        &pool,
        ID,
        SourceCapabilities {
            length: None,
            random_access: false,
        },
        ReaderConfig::default(),
        4096,
    )
    .unwrap();
    let old = reader.request().unwrap();
    let baseline = pool.used();
    assert!(matches!(
        reader.step(&mut WorkBudget::new(0), &OFF).unwrap(),
        Step::Yield
    ));
    assert_eq!(pool.used(), baseline);
    let new = reader.reset().unwrap();
    assert_ne!(old.token, new.token);
    assert!(reader.finish(old.source, old.token).is_err());
    let cancelled = AtomicBool::new(true);
    assert_eq!(
        reader
            .step(&mut WorkBudget::new(0), &cancelled)
            .unwrap_err(),
        Error::Cancelled
    );
    assert_eq!(reader.request().unwrap_err(), Error::Cancelled);
    let request = reader.reset().unwrap();
    reader
        .fail(request.source, request.token, SourceFailure::Transport)
        .unwrap();
    assert_eq!(
        reader.step(&mut WorkBudget::new(100), &OFF).unwrap_err(),
        Error::Transport
    );
    reader.reset().unwrap();
    reader.close();
    assert_eq!(reader.request().unwrap_err(), Error::Closed);
    assert_eq!(reader.reset().unwrap_err(), Error::Closed);
    assert_eq!(pool.used(), Budget::control_storage_bytes());
}

#[test]
fn a_partial_audio_frame_at_eof_is_an_error_and_is_never_a_packet() {
    let frame = adts(b"incomplete");
    let mut ts = Transport::new();
    ts.tables(&[(0x0f, PID, &[])], 0);
    ts.pes(PID, 0xc0, &frame[..frame.len() - 1], Some(0), None);
    let mut drive = Drive::new(&ts.bytes, ReaderConfig::default(), 7, 1);
    loop {
        match drive.next() {
            Ok(Some(Event::Packet(_)) | None) => panic!("partial AU certified at EOF"),
            Ok(Some(_)) => (),
            Err(error) => {
                assert_eq!(error, Error::Truncated);
                break;
            }
        }
    }
    assert_eq!(drive.next().unwrap_err(), Error::Truncated);
}

fn audio_eof_frame(ac3: bool) -> Vec<u8> {
    if ac3 {
        let mut frame = vec![0; 192];
        frame[..8].copy_from_slice(&[0x0b, 0x77, 0, 0, 4, 0x40, 0x40, 0x1f]);
        frame
    } else {
        adts(b"original audio frame")
    }
}

fn audio_eof_transport(ac3: bool) -> (Transport, ReaderConfig) {
    let mut ts = Transport::new();
    ts.tables(
        &[(
            if ac3 { 6 } else { 0x0f },
            PID,
            if ac3 { &[0x6a, 1, 0] } else { &[] },
        )],
        0,
    );
    let limits = ReaderConfig {
        audio_eof_policy: AudioEofPolicy::Report,
        descriptor_namespace: if ac3 {
            audio_eof_namespace()
        } else {
            triergon_mpegts::psi::DescriptorNamespace::Unspecified
        },
        ..ReaderConfig::default()
    };
    (ts, limits)
}

fn audio_eof_limits() -> ReaderConfig {
    ReaderConfig {
        descriptor_namespace: audio_eof_namespace(),
        ..ReaderConfig::default()
    }
}

fn audio_eof_namespace() -> triergon_mpegts::psi::DescriptorNamespace {
    use triergon_mpegts::psi::DescriptorNamespace;
    DescriptorNamespace::Dvb
}

#[test]
fn audio_eof_reports_only_original_fragments_and_keeps_them_after_reset_and_drop() {
    for ac3 in [false, true] {
        let frame = audio_eof_frame(ac3);
        for tail in [&frame[..7], &frame[..frame.len() - 1]] {
            for complete in [false, true] {
                let (mut ts, limits) = audio_eof_transport(ac3);
                let mut body = Vec::new();
                if complete {
                    body.extend_from_slice(&frame);
                }
                body.extend_from_slice(tail);
                ts.pes(
                    PID,
                    if ac3 { 0xbd } else { 0xc0 },
                    &body,
                    Some(90_000),
                    None,
                );
                for (chunk, quantum) in [(1, 1), (4096, 8192)] {
                    let mut drive = Drive::new(&ts.bytes, limits, chunk, quantum);
                    let pool = drive.pool.clone();
                    let mut packets = 0;
                    let mut fragment = None;
                    let mut source_bytes = Vec::new();
                    while let Some(event) = drive.next().unwrap() {
                        match event {
                            Event::Packet(packet) => {
                                assert_eq!(packet.payload(), frame);
                                assert!(!matches!(
                                    packet.access_unit(),
                                    AccessUnit::IncompleteAudio { .. }
                                ));
                                packets += 1;
                            }
                            Event::Other(ReaderEvent::FramedObservation {
                                kind: ObservationKind::IncompleteAudio,
                                source: packet,
                            }) => {
                                assert!(fragment.is_none());
                                assert_eq!(packet.payload(), tail);
                                assert_eq!(
                                    packet.elementary_range(),
                                    if complete { frame.len() as u64 } else { 0 }
                                        ..body.len() as u64
                                );
                                assert!(
                                    matches!(packet.access_unit(), AccessUnit::IncompleteAudio { bytes, reason: Error::Truncated, .. } if bytes.as_ref() == tail)
                                );
                                assert_eq!(packet.duration(), None);
                                assert_eq!(packet.sample_duration(), None);
                                assert_eq!(
                                    packet.random_access(),
                                    triergon_core::container::RandomAccess::Unknown
                                );
                                assert_eq!(packet.pts(), (!complete).then_some(90_000));
                                assert_eq!(packet.dts(), None);
                                let mut recovered = Vec::new();
                                for origin in packet.sources() {
                                    let SourceEventView::Pes(pes) = origin.pes.event() else {
                                        panic!("original PES missing");
                                    };
                                    let raw: Vec<u8> = pes.payload().flatten().copied().collect();
                                    recovered.extend_from_slice(&raw[origin.payload_range.clone()]);
                                }
                                assert_eq!(recovered, tail);
                                fragment = Some(packet);
                            }
                            Event::Other(ReaderEvent::Source(source)) => {
                                if let SourceEventView::Pes(pes) = source.event() {
                                    source_bytes.extend(pes.payload().flatten().copied());
                                }
                            }
                            Event::Other(
                                ReaderEvent::Interrupted { .. }
                                | ReaderEvent::InterruptedPes { .. }
                                | ReaderEvent::Unsupported { .. },
                            ) => panic!("unexpected source interruption"),
                            _ => (),
                        }
                    }
                    assert_eq!(source_bytes, body);
                    assert_eq!(packets, usize::from(complete));
                    let fragment = fragment.unwrap();
                    drive.reader.reset().unwrap();
                    drive.reader.close();
                    drop(drive);
                    assert_eq!(fragment.payload(), tail);
                    assert_eq!(fragment.track_info().stream().pid, PID);
                    assert!(pool.used() > Budget::control_storage_bytes());
                    drop(fragment);
                    assert_eq!(pool.used(), Budget::control_storage_bytes());
                }
            }
        }
    }
}

#[test]
fn audio_eof_copy_spans_every_validated_pes_and_uses_each_anchor_once() {
    for ac3 in [false, true] {
        let frame = audio_eof_frame(ac3);
        let (mut ts, limits) = audio_eof_transport(ac3);
        let tail = &frame[..frame.len() - 1];
        let body = [frame.as_slice(), tail].concat();
        let id = if ac3 { 0xbd } else { 0xc0 };
        ts.pes(PID, id, &body[..2], Some(90_000), None);
        ts.pes(PID, id, &body[2..frame.len() + 2], Some(180_000), None);
        ts.pes(PID, id, &body[frame.len() + 2..], Some(270_000), None);
        let mut drive = Drive::new(&ts.bytes, limits, 1, 1);
        let mut source_bytes = Vec::new();
        let mut fragment = None;
        let mut completed = 0;
        while let Some(event) = drive.next().unwrap() {
            match event {
                Event::Packet(packet) => {
                    assert_eq!(packet.pts(), Some(90_000));
                    completed += 1;
                }
                Event::Other(ReaderEvent::FramedObservation {
                    kind: ObservationKind::IncompleteAudio,
                    source: packet,
                }) => fragment = Some(packet),
                Event::Other(ReaderEvent::Source(source)) => {
                    if let SourceEventView::Pes(pes) = source.event() {
                        source_bytes.extend(pes.payload().flatten().copied());
                    }
                }
                _ => (),
            }
        }
        assert_eq!(completed, 1);
        assert_eq!(source_bytes, body);
        let fragment = fragment.unwrap();
        assert_eq!(fragment.payload(), tail);
        assert_eq!(fragment.sources().len(), 2);
        assert_eq!(fragment.pts(), Some(180_000));
        assert_eq!(fragment.dts(), None);
        assert_eq!(
            fragment.sources()[0].payload_range,
            frame.len() - 2..frame.len()
        );
    }
}

#[test]
fn audio_eof_policy_never_reports_a_clock_program_or_loss_boundary_as_eof() {
    for boundary in 0..3 {
        let frame = audio_eof_frame(false);
        let (mut ts, limits) = audio_eof_transport(false);
        ts.pes(PID, 0xc0, &frame[..7], Some(90_000), None);
        match boundary {
            0 => ts.pcr(90_000, true),
            1 => ts.tables(&[(0x0f, PID, &[])], 1),
            _ => ts.counters[usize::from(PID)] = (ts.counters[usize::from(PID)] + 2) & 15,
        }
        ts.pes(PID, 0xc0, &frame, Some(180_000), None);
        let mut drive = Drive::new(&ts.bytes, limits, 1, 1);
        // An unchanged elementary route retains epoch2 across the PMT update.
        if boundary == 1 {
            drive.catalogue_epoch_override = Some(2);
        }
        let mut interrupted = 0;
        let mut complete = 0;
        while let Some(event) = drive.next().unwrap() {
            match event {
                Event::Packet(packet) => {
                    assert_eq!(packet.payload(), frame);
                    complete += 1;
                }
                Event::Other(ReaderEvent::FramedObservation {
                    kind: ObservationKind::IncompleteAudio,
                    source: _,
                }) => panic!("boundary treated as EOF"),
                Event::Other(ReaderEvent::Interrupted { .. }) => interrupted += 1,
                _ => (),
            }
        }
        assert_eq!(complete, 1);
        assert!(interrupted > 0);
    }
}

#[test]
fn audio_eof_default_stays_truncated_and_reporting_retries_after_pressure() {
    for ac3 in [false, true] {
        let frame = audio_eof_frame(ac3);
        let (mut ts, limits) = audio_eof_transport(ac3);
        ts.pes(
            PID,
            if ac3 { 0xbd } else { 0xc0 },
            &frame[..7],
            Some(90_000),
            None,
        );
        let mut strict = Drive::new(
            &ts.bytes,
            ReaderConfig {
                audio_eof_policy: AudioEofPolicy::Refuse,
                ..limits
            },
            1,
            1,
        );
        loop {
            match strict.next() {
                Err(error) => {
                    assert_eq!(error, Error::Truncated);
                    break;
                }
                Ok(
                    Some(Event::Other(ReaderEvent::FramedObservation {
                        kind: ObservationKind::IncompleteAudio,
                        source: _,
                    }))
                    | None,
                ) => {
                    panic!("default accepted a fragment")
                }
                Ok(_) => (),
            }
        }
        let mut drive = Drive::new(&ts.bytes, limits, 4096, 1);
        let mut pressure = None;
        let mut retried = false;
        let mut reported = 0;
        loop {
            match drive.next() {
                Ok(Some(Event::Other(ReaderEvent::Source(source))))
                    if matches!(source.event(), SourceEventView::Pes(_)) =>
                {
                    pressure = Some(drive.pool.reserve(drive.pool.available()).unwrap());
                }
                Err(Error::Backpressure { .. }) if pressure.is_some() => {
                    drop(pressure.take());
                    retried = true;
                }
                Ok(Some(Event::Other(ReaderEvent::FramedObservation {
                    kind: ObservationKind::IncompleteAudio,
                    source: packet,
                }))) => {
                    assert_eq!(packet.payload(), &frame[..7]);
                    reported += 1;
                }
                Ok(None) => break,
                Ok(_) => (),
                Err(error) => panic!("fragment retry failed: {error:?}"),
            }
        }
        assert!(retried);
        assert_eq!(reported, 1);
    }
}

#[test]
fn audio_eof_reporting_preserves_frame_and_count_limits() {
    for ac3 in [false, true] {
        let frame = audio_eof_frame(ac3);
        for tail in [&frame[..3], &frame[..7]] {
            let (mut ts, mut limits) = audio_eof_transport(ac3);
            limits.maximum_access_units = std::num::NonZeroUsize::new(1);
            let body = [frame.as_slice(), tail].concat();
            ts.pes(PID, if ac3 { 0xbd } else { 0xc0 }, &body, None, None);
            let mut drive = Drive::new(&ts.bytes, limits, 1, 1);
            let mut completed = 0;
            loop {
                match drive.next() {
                    Ok(Some(Event::Packet(_))) => completed += 1,
                    Ok(
                        Some(Event::Other(ReaderEvent::FramedObservation {
                            kind: ObservationKind::IncompleteAudio,
                            source: _,
                        }))
                        | None,
                    ) => {
                        panic!("fragment exceeded the output count limit")
                    }
                    Ok(_) => (),
                    Err(error) => {
                        let expected = match (ac3, tail.len()) {
                            (false, 7) => Error::Policy("ADTS frame count"),
                            (true, 7) => Error::Policy("AC-3 frame count"),
                            _ => Error::Policy("MPEG-TS access unit count"),
                        };
                        assert_eq!(error, expected);
                        assert_eq!(drive.next().unwrap_err(), error);
                        break;
                    }
                }
            }
            assert_eq!(completed, 1);
        }
        let (mut ts, mut limits) = audio_eof_transport(ac3);
        limits.maximum_audio_frame_bytes = frame.len() - 1;
        ts.pes(PID, if ac3 { 0xbd } else { 0xc0 }, &frame[..7], None, None);
        let mut drive = Drive::new(&ts.bytes, limits, 1, 1);
        loop {
            match drive.next() {
                Ok(
                    Some(
                        Event::Packet(_)
                        | Event::Other(ReaderEvent::FramedObservation {
                            kind: ObservationKind::IncompleteAudio,
                            source: _,
                        }),
                    )
                    | None,
                ) => {
                    panic!("oversized frame was reported")
                }
                Ok(_) => (),
                Err(error) => {
                    assert_eq!(
                        error,
                        Error::Limit {
                            requested: frame.len(),
                            maximum: frame.len() - 1,
                        }
                    );
                    break;
                }
            }
        }
    }
}

#[test]
fn audio_eof_reporting_never_converts_source_failure_into_a_fragment() {
    for failure in [SourceFailure::Transport, SourceFailure::Cancelled] {
        let frame = audio_eof_frame(false);
        let (mut ts, limits) = audio_eof_transport(false);
        ts.pes(PID, 0xc0, &frame[..7], Some(90_000), None);
        let mut drive = Drive::new(&ts.bytes, limits, 1, 1);
        let mut failed = false;
        for _ in 0..2_000_000 {
            match drive.reader.step(&mut WorkBudget::new(1), &OFF).unwrap() {
                Step::NeedInput(request) => {
                    let at = usize::try_from(request.offset).unwrap();
                    if at == ts.bytes.len() {
                        drive
                            .reader
                            .fail(request.source, request.token, failure)
                            .unwrap();
                        failed = true;
                        break;
                    }
                    let bytes = Bytes::copy_from_slice(&drive.pool, &ts.bytes[at..at + 1]).unwrap();
                    drive
                        .reader
                        .provide(
                            &InputWindow::new(request.source, request.token, request.offset, bytes)
                                .unwrap(),
                        )
                        .unwrap();
                }
                Step::Ready(
                    Event::Packet(_)
                    | Event::Other(ReaderEvent::FramedObservation {
                        kind: ObservationKind::IncompleteAudio,
                        source: _,
                    }),
                )
                | Step::End(_) => panic!("interrupted source treated as logical EOF"),
                Step::Yield | Step::Ready(_) => (),
                Step::Backpressure(pressure) => panic!("unexpected pressure: {pressure:?}"),
            }
        }
        assert!(failed);
        assert_eq!(
            drive
                .reader
                .step(&mut WorkBudget::new(1), &OFF)
                .unwrap_err(),
            match failure {
                SourceFailure::Transport => Error::Transport,
                SourceFailure::Cancelled => Error::Cancelled,
            }
        );
    }
}

#[test]
fn audio_eof_reports_each_track_before_finished_and_preserves_retained_fragments() {
    let frame = audio_eof_frame(false);
    let mut ts = Transport::new();
    ts.tables(&[(0x0f, PID, &[]), (0x0f, PID + 1, &[])], 0);
    ts.pes(PID, 0xc0, &frame[..7], Some(90_000), None);
    ts.pes(PID + 1, 0xc1, &frame[..7], Some(180_000), None);
    let mut drive = Drive::new(
        &ts.bytes,
        ReaderConfig {
            audio_eof_policy: AudioEofPolicy::Report,
            ..ReaderConfig::default()
        },
        1,
        1,
    );
    let mut fragments = Vec::new();
    let mut finished = false;
    while let Some(event) = drive.next().unwrap() {
        match event {
            Event::Other(ReaderEvent::FramedObservation {
                kind: ObservationKind::IncompleteAudio,
                source: packet,
            }) => {
                assert!(!finished);
                assert_eq!(packet.payload(), &frame[..7]);
                fragments.push(packet);
            }
            Event::Other(ReaderEvent::Source(source))
                if matches!(source.event(), SourceEventView::Other(TraceEvent::Finished)) =>
            {
                assert_eq!(fragments.len(), 2);
                finished = true;
            }
            Event::Packet(_) => panic!("unfinished audio is not an AU"),
            _ => (),
        }
    }
    assert!(finished);
    assert_eq!(fragments[0].track_info().stream().pid, PID);
    assert_eq!(fragments[1].track_info().stream().pid, PID + 1);
    assert_eq!(fragments[0].pts(), Some(90_000));
    assert_eq!(fragments[1].pts(), Some(180_000));
    drive.reader.close();
    assert!(
        fragments
            .iter()
            .all(|packet| packet.payload() == &frame[..7])
    );
}

#[test]
fn pmt_change_reports_interrupted_bytes_and_publishes_an_atomic_new_catalogue() {
    let frame = adts(b"whole frame");
    let mut ts = Transport::new();
    ts.tables(&[(0x0f, PID, &[])], 0);
    ts.pes(PID, 0xc0, &frame[..4], Some(90_000), None);
    ts.tables(&[(0x0f, PID + 1, &[])], 1);
    ts.pes(PID + 1, 0xc0, &frame, Some(180_000), None);
    let mut drive = Drive::new(&ts.bytes, ReaderConfig::default(), 1, 1);
    let mut interrupted = false;
    let mut maps = 0;
    let mut packet = None;
    while let Some(event) = drive.next().unwrap() {
        match event {
            Event::Other(ReaderEvent::Source(source))
                if matches!(
                    source.event(),
                    SourceEventView::ProgramMap { active: true, .. }
                ) =>
            {
                maps += 1;
                assert_eq!(drive.reader.track_count(), 1);
                assert_eq!(
                    drive.reader.track(0).unwrap().stream().pid,
                    PID + (maps - 1)
                );
            }
            Event::Other(ReaderEvent::Interrupted {
                track,
                elementary_range,
                ..
            }) => {
                assert_eq!(track.stream().pid, PID);
                assert_eq!(elementary_range, 0..4);
                interrupted = true;
            }
            Event::Packet(value) => {
                assert!(interrupted);
                assert!(packet.is_none());
                packet = Some(value);
            }
            _ => (),
        }
    }
    let packet = packet.unwrap();
    assert_eq!(maps, 2);
    assert_eq!(packet.track_info().stream().pid, PID + 1);
    assert_eq!(packet.payload(), frame);
    assert_eq!(packet.pts(), Some(180_000));
    assert!(packet.track_info().configuration_epoch() > 0);
}

#[test]
fn adding_audio_to_a_pmt_keeps_the_existing_avc_access_units() {
    let raw = include_bytes!("../../../framing/fixtures/raw-annex-b/avc-aud0.h264");
    let golden = include_str!("../../../framing/fixtures/raw-annex-b/avc-aud0.packets");
    let first_end = 2045;
    let mut ts = Transport::new();
    ts.tables(&[(0x1b, PID, &[])], 0);
    ts.pes(PID, 0xe0, &raw[..first_end], Some(90_000), None);
    ts.tables(&[(0x0f, PID + 1, &[]), (0x1b, PID, &[])], 1);
    let frame = adts(b"added audio");
    ts.pes(PID + 1, 0xc0, &frame, Some(100_000), None);
    ts.pes(PID, 0xe0, &raw[first_end..], Some(180_000), None);

    let mut drive = Drive::new(&ts.bytes, ReaderConfig::default(), 7, 1);
    drive.catalogue_epoch_override = Some(2);
    let mut video = Vec::new();
    let mut audio = 0;
    while let Some(event) = drive.next().unwrap() {
        match event {
            Event::Packet(packet) if packet.track_info().stream().pid == PID => {
                assert_eq!(packet.track_info().configuration_epoch(), 2);
                video.push(packet.payload().to_vec());
            }
            Event::Packet(packet) => {
                assert_eq!(packet.payload(), frame);
                audio += 1;
            }
            Event::Other(ReaderEvent::Interrupted { .. }) => {
                panic!("unrelated PMT entry interrupted video")
            }
            _ => (),
        }
    }
    assert_eq!(audio, 1);
    assert_eq!(video.concat(), raw);
    assert_eq!(
        video.iter().map(Vec::len).collect::<Vec<_>>(),
        golden
            .lines()
            .map(|row| row
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse::<usize>()
                .unwrap())
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_pat_route_change_interrupts_pending_audio_and_clears_tracks() {
    for (program, pmt_pid) in [(PROGRAM, 4097u16), (PROGRAM + 1, 4096)] {
        let mut ts = Transport::new();
        ts.tables(&[(0x0f, PID, &[])], 0);
        let frame = adts(b"pending audio");
        ts.pes(PID, 0xc0, &frame[..7], Some(90_000), None);
        ts.section(
            0,
            vec![
                0,
                0xb0,
                13,
                0,
                9,
                0xc3,
                0,
                0,
                0,
                program as u8,
                0xe0 | (pmt_pid >> 8) as u8,
                pmt_pid as u8,
            ],
        );

        let limits = ReaderConfig {
            program: Some(PROGRAM),
            audio_eof_policy: AudioEofPolicy::Report,
            ..ReaderConfig::default()
        };
        let mut drive = Drive::new(&ts.bytes, limits, 7, 1);
        let mut interrupted = false;
        let mut invalidated = false;
        while let Some(event) = drive.next().unwrap() {
            match event {
                Event::Other(ReaderEvent::Interrupted {
                    cause,
                    elementary_range,
                    ..
                }) => {
                    assert!(matches!(cause.event(), SourceEventView::Pat(_)));
                    assert_eq!(elementary_range, 0..7);
                    assert_eq!(drive.reader.tracks().len(), 1);
                    interrupted = true;
                }
                Event::Other(ReaderEvent::Source(source))
                    if matches!(source.event(), SourceEventView::Pat(table)
                        if table.header.version == 1) =>
                {
                    assert!(interrupted);
                    assert!(drive.reader.tracks().is_empty());
                    invalidated = true;
                }
                Event::Packet(_)
                | Event::Other(ReaderEvent::FramedObservation {
                    kind: ObservationKind::IncompleteAudio,
                    source: _,
                }) => {
                    panic!("invalidated route emitted a packet")
                }
                _ => (),
            }
        }
        assert!(invalidated);
    }
}

#[test]
fn retained_pes_and_au_limits_are_enforced_without_pes_fallback() {
    let mut ts = Transport::new();
    ts.tables(&[(0x0f, PID, &[])], 0);
    let frame = adts(b"split");
    ts.pes(PID, 0xc0, &frame[..3], Some(0), None);
    ts.pes(PID, 0xc0, &frame[3..], None, None);
    let mut drive = Drive::new(
        &ts.bytes,
        ReaderConfig {
            maximum_pes_per_access_unit: 1,
            ..ReaderConfig::default()
        },
        7,
        1,
    );
    loop {
        match drive.next() {
            Ok(Some(Event::Packet(_)) | None) => panic!("limit bypass"),
            Ok(Some(_)) => (),
            Err(error) => {
                assert_eq!(error, Error::Policy("MPEG-TS PES per access unit"));
                break;
            }
        }
    }
}

#[test]
fn corroborated_dvb_ac3_reports_the_signalled_codec_and_preserves_the_private_tag() {
    use triergon_mpegts::psi::DescriptorNamespace;
    let mut frame = [0; 192];
    // Authored AC-3 envelope: 48 kHz, stereo, 48 kbit/s; opaque coded body.
    frame[..8].copy_from_slice(&[0x0b, 0x77, 0, 0, 4, 0x40, 0x40, 0x1f]);
    let mut ts = Transport::new();
    ts.tables(
        &[(6, PID, &[0x6a, 1, 0, 0x05, 4, b'A', b'C', b'-', b'3'])],
        0,
    );
    ts.pes(PID, 0xbd, &frame[..17], Some(90_000), None);
    ts.pes(PID, 0xbd, &frame[17..], None, None);
    let mut drive = Drive::new(
        &ts.bytes,
        ReaderConfig {
            descriptor_namespace: DescriptorNamespace::Dvb,
            ..ReaderConfig::default()
        },
        1,
        1,
    );
    let mut packets = Vec::new();
    while let Some(event) = drive.next().unwrap() {
        if let Event::Packet(packet) = event {
            packets.push(packet);
        }
    }
    assert_eq!(packets.len(), 1);
    let packet = &packets[0];
    assert!(matches!(packet.access_unit(), AccessUnit::Ac3(_)));
    assert_eq!(packet.payload(), frame);
    assert_eq!(packet.pts(), Some(90_000));
    assert_eq!(packet.dts(), None);
    assert_eq!(packet.duration(), Some(2880));
    assert_eq!(packet.track_info().codec_tag(), [6]);
    assert_eq!(packet.track_info().codec(), CodecId::Ac3);
    assert_eq!(packet.track_info().kind(), MediaKind::Audio);
    assert_eq!(packet.sources().len(), 2);

    let mut opaque = Drive::new(&ts.bytes, ReaderConfig::default(), 7, 7);
    let mut refused = false;
    while let Some(event) = opaque.next().unwrap() {
        match event {
            Event::Packet(_) => panic!("private namespace inferred from a tag"),
            Event::Other(ReaderEvent::Unsupported { .. }) => refused = true,
            _ => (),
        }
    }
    assert!(refused);
}

#[test]
fn fractional_audio_duration_and_unanchored_source_time_remain_explicit() {
    use triergon_mpegts::clock::{SourceTimePolicy, SourceTimeStatus};
    let mut frame = adts(b"44100");
    frame[2] = 0x50;
    let mut ts = Transport::new();
    ts.tables(&[(0x0f, PID, &[])], 0);
    ts.pes(PID, 0xc0, &frame, Some((1 << 33) - 1), None);
    let mut drive = Drive::new(
        &ts.bytes,
        ReaderConfig {
            time_policy: SourceTimePolicy::Unanchored,
            ..ReaderConfig::default()
        },
        7,
        1,
    );
    let mut packets = Vec::new();
    while let Some(event) = drive.next().unwrap() {
        if let Event::Packet(packet) = event {
            packets.push(packet);
        }
    }
    assert_eq!(packets.len(), 1);
    let packet = &packets[0];
    assert_eq!(packet.pts(), None);
    assert_eq!(packet.dts(), None);
    assert_eq!(packet.duration(), None);
    assert_eq!(
        packet.sample_duration(),
        Some(Time::new(1024, 44_100).unwrap())
    );
    assert_eq!(packet.clock().unwrap().pts.raw33, Some((1 << 33) - 1));
    assert_eq!(
        packet.clock().unwrap().pts.status,
        SourceTimeStatus::AnchorBoundMissing
    );
}

#[test]
fn clock_and_continuity_boundaries_never_flush_an_interrupted_frame_as_complete() {
    let frame = adts(b"new complete frame");
    for clock_change in [true, false] {
        let mut ts = Transport::new();
        ts.tables(&[(0x0f, PID, &[])], 0);
        ts.pes(PID, 0xc0, &frame[..4], Some(90_000), None);
        if clock_change {
            ts.pcr(180_000, true);
        } else {
            ts.counters[usize::from(PID)] += 2;
        }
        ts.pes(PID, 0xc0, &frame, Some(180_000), None);
        let mut drive = Drive::new(&ts.bytes, ReaderConfig::default(), 1, 1);
        let mut interrupted = 0;
        let mut packet = None;
        let mut timeline = false;
        while let Some(event) = drive.next().unwrap() {
            match event {
                Event::Other(ReaderEvent::Interrupted {
                    elementary_range, ..
                }) => {
                    assert_eq!(elementary_range, 0..4);
                    interrupted += 1;
                }
                Event::Other(ReaderEvent::Source(source))
                    if matches!(
                        source.event(),
                        SourceEventView::Other(TraceEvent::Timeline { .. })
                    ) =>
                {
                    timeline = true;
                }
                Event::Packet(value) => {
                    assert!(packet.is_none());
                    packet = Some(value);
                }
                _ => (),
            }
        }
        assert_eq!(interrupted, 1);
        assert_eq!(timeline, clock_change);
        let packet = packet.unwrap();
        assert_eq!(packet.payload(), frame);
        let clock = packet.clock().unwrap();
        assert_eq!(clock.pts.raw33, Some(180_000));
        assert_eq!(
            packet.pts(),
            if clock.quarantined {
                None
            } else {
                Some(180_000)
            }
        );
        assert_eq!(packet.dts(), None);
        assert_eq!(packet.epochs().clock, u64::from(clock_change));
        assert_eq!(packet.clock().unwrap().key.epoch, packet.epochs().clock);
    }
}

#[test]
fn quarantined_clock_retains_raw_fields_but_never_uses_a_matching_bound() {
    use triergon_mpegts::clock::{
        ClockKey, SourceClockAnchor, SourceClockSample, SourceTimePolicy, SourceTimeStatus,
    };
    let frame = adts(b"clock quarantine");
    let mut ts = Transport::new();
    ts.tables(&[(0x0f, PID, &[])], 0);
    ts.pcr(0, true);
    ts.pes(PID, 0xc0, &frame[..4], Some(90_000), None);
    // A second discontinuity before a second ordinary PCR sample is invalid.
    ts.pcr(9000, true);
    ts.pes(PID, 0xc0, &frame, Some(180_000), None);
    let key = ClockKey {
        tsid: 9,
        program: PROGRAM,
        pcr_pid: PID,
        epoch: 1,
    };
    let mut drive = Drive::new(
        &ts.bytes,
        ReaderConfig {
            time_policy: SourceTimePolicy::Bounded(SourceClockAnchor {
                key,
                sample: SourceClockSample::Pts90(180_000),
                maximum_distance27: 0,
            }),
            ..ReaderConfig::default()
        },
        1,
        1,
    );
    let mut packet = None;
    let mut fault = false;
    while let Some(event) = drive.next().unwrap() {
        match event {
            Event::Other(ReaderEvent::Source(source))
                if matches!(source.event(), SourceEventView::Other(TraceEvent::Diagnostic(d))
                if d.error == Error::Invalid("clock discontinuity before two PCR samples")) =>
            {
                fault = true;
            }
            Event::Packet(value) => {
                assert!(packet.is_none());
                packet = Some(value);
            }
            _ => (),
        }
    }
    assert!(fault);
    let packet = packet.unwrap();
    let clock = packet.clock().unwrap();
    assert!(clock.quarantined);
    assert_eq!(clock.key, key);
    assert_eq!(clock.pts.raw33, Some(180_000));
    assert_eq!(clock.pts.status, SourceTimeStatus::AnchorBoundMissing);
    assert_eq!(packet.pts(), None);
    assert_eq!(packet.dts(), None);
}

#[test]
fn header_only_video_is_retained_outside_the_neutral_packet_stream() {
    let headers = [0, 0, 0, 1, 0x46, 1, 0x50];
    let mut ts = Transport::new();
    ts.tables(&[(0x24, PID, &[])], 0);
    ts.pes(PID, 0xe0, &headers, Some(90_000), None);
    let mut drive = Drive::new(&ts.bytes, ReaderConfig::default(), 1, 1);
    let mut retained = None;
    while let Some(event) = drive.next().unwrap() {
        match event {
            Event::Packet(_) => panic!("headers are not a coded picture"),
            Event::Other(ReaderEvent::FramedObservation {
                kind: ObservationKind::VideoHeaders,
                source: unit,
            }) => {
                assert_eq!(unit.payload(), headers);
                retained = Some(unit);
            }
            _ => (),
        }
    }
    drive.reader.close();
    assert_eq!(retained.unwrap().payload(), headers);
}

#[test]
fn in_band_sps_changes_do_not_advance_the_pmt_source_configuration_epoch() {
    let first = include_bytes!("../../../playback/tests/fixtures/raw-video/avc-short.h264");
    let second = include_bytes!("../../../playback/tests/fixtures/raw-video/avc-80x48.h264");
    let mut ts = Transport::new();
    ts.tables(&[(0x1b, PID, &[])], 0);
    ts.pes(PID, 0xe0, first, Some(90_000), None);
    ts.pes(PID, 0xe0, second, Some(180_000), None);
    let mut drive = Drive::new(&ts.bytes, ReaderConfig::default(), 7, 1);
    let mut sps = std::collections::BTreeSet::new();
    let mut epoch = None;
    let mut bytes = Vec::new();
    while let Some(event) = drive.next().unwrap() {
        let packet = match event {
            Event::Packet(packet) => packet.into_framed_source(),
            Event::Other(ReaderEvent::FramedObservation {
                kind: ObservationKind::VideoHeaders,
                source,
            }) => source,
            _ => continue,
        };
        let config = packet.track_info().configuration_epoch();
        assert_eq!(*epoch.get_or_insert(config), config);
        assert_eq!(packet.epochs().configuration, config);
        assert!(packet.track_info().configuration().is_empty());
        let AccessUnit::Video(unit) = packet.access_unit() else {
            unreachable!()
        };
        for nal in unit.nals() {
            if nal.facts().header.nal_unit_type() == 7 {
                sps.insert(nal.bytes().as_ref().to_vec());
            }
        }
        bytes.extend_from_slice(packet.payload());
    }
    assert!(sps.len() >= 2, "fixtures must change the in-band SPS");
    assert_eq!(bytes, [first.as_slice(), second.as_slice()].concat());
}

#[test]
fn signalled_counter_break_before_eof_interrupts_an_incomplete_avc_au() {
    let raw = include_bytes!("../../../framing/fixtures/raw-annex-b/avc-aud0.h264");
    // The first literal AU is 2045 bytes; omit its final ten bytes.
    let partial = &raw[..2035];
    let mut ts = Transport::new();
    ts.tables(&[(0x1b, PID, &[])], 0);
    ts.pes(PID, 0xe0, partial, Some(90_000), None);
    let mut boundary = [0xff; 188];
    // Adaptation only, counter 8 instead of 11, discontinuity flag, no PCR.
    boundary[..6].copy_from_slice(&[0x47, (PID >> 8) as u8, PID as u8, 0x28, 183, 0x80]);
    ts.bytes.extend_from_slice(&boundary);

    let mut drive = Drive::new(&ts.bytes, ReaderConfig::default(), 7, 1);
    let mut interruption = None;
    let mut counter_break = false;
    let mut finished = false;
    while let Some(event) = drive.next().unwrap() {
        match event {
            Event::Packet(_) => panic!("counter break certified an incomplete AVC AU at EOF"),
            Event::Other(ReaderEvent::Interrupted {
                track,
                elementary_range,
                cause,
            }) => {
                assert_eq!(track.stream().pid, PID);
                assert_eq!(elementary_range, 0..partial.len() as u64);
                assert!(
                    matches!(cause.event(), SourceEventView::Other(TraceEvent::Continuity { pid, outcome })
                    if *pid == PID
                        && *outcome == triergon_mpegts::transport::ContinuityOutcome::SignalledDiscontinuity)
                );
                assert!(interruption.replace(cause).is_none());
            }
            Event::Other(ReaderEvent::Source(source)) => match source.event() {
                SourceEventView::Other(TraceEvent::Continuity { pid, outcome })
                    if *pid == PID
                        && *outcome
                            == triergon_mpegts::transport::ContinuityOutcome::SignalledDiscontinuity =>
                {
                    let cause = interruption
                        .as_ref()
                        .expect("interruption before source event");
                    assert!(crate::support::same_event(cause.event(), source.event()));
                    counter_break = true;
                }
                SourceEventView::Other(TraceEvent::Finished) => finished = true,
                _ => (),
            },
            _ => (),
        }
    }
    assert!(counter_break);
    assert!(finished);
    assert!(interruption.is_some());
}

#[test]
fn pmt_pcr_rebind_interrupts_old_pes_and_admits_a_fresh_pes() {
    use triergon_mpegts::clock::{
        ClockKey, SourceClockAnchor, SourceClockSample, SourceTimePolicy, SourceTimeStatus,
    };

    let frame = adts(&[0x55; 500]);
    let mut ts = Transport::new();
    ts.tables(&[(0x0f, PID, &[])], 0);
    let mut body = Transport::new();
    body.counters = ts.counters;
    body.pes(PID, 0xc0, &frame, Some(90_000), None);
    ts.bytes.extend_from_slice(&body.bytes[..188]);
    // Version 1 retains the ADTS stream but rebinds PCR from PID 256 to 257.
    ts.section(
        4096,
        vec![
            2,
            0xb0,
            18,
            0,
            PROGRAM as u8,
            0xc3,
            0,
            0,
            0xe1,
            1,
            0xf0,
            0,
            0x0f,
            0xe1,
            0,
            0xf0,
            0,
        ],
    );
    ts.bytes.extend_from_slice(&body.bytes[188..]);
    let fresh_frame = adts(b"fresh PES after PCR rebind");
    ts.counters[usize::from(PID)] = body.counters[usize::from(PID)];
    ts.pes(PID, 0xc0, &fresh_frame, Some(180_000), None);
    let key = ClockKey {
        tsid: 9,
        program: PROGRAM,
        pcr_pid: PID + 1,
        epoch: 0,
    };
    let mut drive = Drive::new(
        &ts.bytes,
        ReaderConfig {
            time_policy: SourceTimePolicy::Bounded(SourceClockAnchor {
                key,
                sample: SourceClockSample::Pts90(180_000),
                maximum_distance27: 0,
            }),
            ..ReaderConfig::default()
        },
        7,
        1,
    );
    // This unchanged route keeps epoch 2 while the PMT's global epoch becomes 3.
    drive.catalogue_epoch_override = Some(2);
    let mut original_epoch = None;
    let mut rebound = false;
    let mut source_pes = Vec::new();
    let mut interrupted = None;
    let mut retained = None;
    while let Some(event) = drive.next().unwrap() {
        match event {
            Event::Other(ReaderEvent::Source(source)) => {
                if let SourceEventView::ProgramMap {
                    map,
                    active: true,
                    configuration_epoch,
                } = source.event()
                {
                    if map.header.version == 0 {
                        original_epoch = Some(configuration_epoch);
                    } else {
                        assert_eq!(map.header.version, 1);
                        assert_eq!(map.pcr_pid, PID + 1);
                        assert_eq!(configuration_epoch, 3);
                        rebound = true;
                    }
                } else if matches!(source.event(), SourceEventView::Pes(_)) {
                    source_pes.push(source);
                }
            }
            Event::Other(ReaderEvent::InterruptedPes { source, boundary }) => {
                assert!(rebound);
                assert!(matches!(boundary.event(), SourceEventView::ProgramMap {
                    map,
                    active: true,
                    configuration_epoch: 3,
                } if map.header.version == 1 && map.pcr_pid == PID + 1));
                assert!(interrupted.replace(source).is_none());
            }
            Event::Packet(packet) => {
                assert!(rebound);
                assert!(interrupted.is_some());
                assert_eq!(packet.payload(), fresh_frame);
                assert!(retained.replace(packet).is_none());
            }
            _ => (),
        }
    }
    assert!(rebound);
    assert_eq!(original_epoch, Some(2));
    assert_eq!(source_pes.len(), 2);
    let interrupted = interrupted.expect("crossing PES must report the PMT boundary");
    let SourceEventView::Pes(original) = source_pes[0].event() else {
        unreachable!()
    };
    let SourceEventView::Pes(rejected) = interrupted.event() else {
        panic!("interruption must retain the original PES");
    };
    for pes in [original, rejected] {
        assert_eq!(pes.header.pts_raw33, Some(90_000));
        assert_eq!(pes.epochs.configuration, 2);
        assert_eq!(pes.payload().flatten().copied().collect::<Vec<_>>(), frame);
    }
    assert_eq!(rejected.header.as_bytes(), original.header.as_bytes());
    assert_eq!(rejected.epochs, original.epochs);
    assert_eq!(
        rejected.header_source_ranges.as_slice(),
        original.header_source_ranges.as_slice()
    );
    let SourceEventView::Pes(fresh) = source_pes[1].event() else {
        unreachable!()
    };
    assert_eq!(fresh.header.pts_raw33, Some(180_000));
    assert_eq!(fresh.epochs.configuration, 2);
    assert_eq!(
        fresh.payload().flatten().copied().collect::<Vec<_>>(),
        fresh_frame
    );
    let packet = retained.expect("fresh PES must be admitted after the PMT update");
    assert_eq!(packet.payload(), fresh_frame);
    assert_eq!(packet.epochs().configuration, original_epoch.unwrap());
    assert_eq!(
        packet.track_info().configuration_epoch(),
        packet.epochs().configuration
    );
    assert_eq!(packet.track_info().program_map().header.version, 1);
    assert_eq!(packet.track_info().program_map().pcr_pid, PID + 1);
    let clock = packet.clock().unwrap();
    assert_eq!(clock.key, key);
    assert_eq!(clock.pts.raw33, Some(180_000));
    assert_eq!(clock.pts.status, SourceTimeStatus::Anchored);
    assert_eq!(packet.pts(), Some(180_000));
    assert_eq!(packet.dts(), None);
}

#[test]
fn pcr_discontinuity_with_pusi_admits_a_fresh_adts_pes_in_the_same_carrier() {
    let frame = adts(b"fresh");
    let mut ts = Transport::new();
    ts.tables(&[(0x0f, PID, &[])], 0);
    let carrier_offset = ts.bytes.len();
    ts.pes(PID, 0xc0, &frame, Some(90_000), None);
    assert_eq!(ts.bytes.len(), carrier_offset + 188);
    let carrier = &mut ts.bytes[carrier_offset..];
    assert_ne!(carrier[1] & 0x40, 0);
    assert!(carrier[4] >= 7);
    // Add the PCR and discontinuity to this PES's PUSI carrier, before its payload.
    carrier[5] = 0x90;
    carrier[6..12].copy_from_slice(&[0, 0, 0, 0, 0x7e, 0]);
    let header_offset = (carrier_offset + 5 + usize::from(carrier[4])) as u64;

    let mut drive = Drive::new(&ts.bytes, ReaderConfig::default(), 7, 1);
    let mut timeline = false;
    let mut pes_count = 0;
    let mut retained = None;
    while let Some(event) = drive.next().unwrap() {
        match event {
            Event::Other(ReaderEvent::Transport(packet)) if packet.pid == PID => {
                assert_eq!(packet.source_offset, carrier_offset as u64);
                assert!(packet.payload_unit_start);
                assert!(packet.discontinuity_indicator());
                assert!(packet.adaptation.as_ref().unwrap().pcr.is_some());
                assert_eq!(packet.payload_source_offset, header_offset);
            }
            Event::Other(ReaderEvent::Source(source)) => match source.event() {
                SourceEventView::Other(TraceEvent::Timeline {
                    program,
                    clock_epoch,
                }) => {
                    assert_eq!(*program, PROGRAM);
                    assert_eq!(*clock_epoch, 1);
                    assert_eq!(pes_count, 0);
                    assert!(!timeline);
                    timeline = true;
                }
                SourceEventView::Pes(pes) => {
                    assert!(timeline);
                    assert_eq!(pes.epochs.clock, 1);
                    assert_eq!(pes.header_source_ranges.as_slice()[0].offset, header_offset);
                    assert_eq!(pes.payload().flatten().copied().collect::<Vec<_>>(), frame);
                    pes_count += 1;
                }
                _ => (),
            },
            Event::Other(ReaderEvent::InterruptedPes { .. } | ReaderEvent::Interrupted { .. }) => {
                panic!("fresh PES starts after the clock transition in its own carrier");
            }
            Event::Packet(packet) => {
                assert!(timeline);
                assert_eq!(pes_count, 1);
                assert!(retained.replace(packet).is_none());
            }
            _ => (),
        }
    }
    assert!(timeline);
    assert_eq!(pes_count, 1);
    let packet = retained.expect("same-carrier PES must produce a fresh AU");
    assert!(matches!(packet.access_unit(), AccessUnit::Adts(_)));
    assert_eq!(packet.payload(), frame);
    assert_eq!(packet.epochs().clock, 1);
    assert_eq!(packet.pts(), Some(90_000));
    assert_eq!(packet.dts(), None);
    let clock = packet.clock().unwrap();
    assert_eq!(clock.key.epoch, 1);
    assert_eq!(clock.key.pcr_pid, PID);
    assert!(!clock.quarantined);
}

#[test]
fn packet_track_selection_requires_distinct_elementary_pids() {
    let pool = Budget::new(32 * 1024 * 1024).unwrap();
    let select = |tracks: &[TrackId]| {
        Reader::new_with_packet_tracks(
            &pool,
            ID,
            SourceCapabilities {
                length: None,
                random_access: false,
            },
            ReaderConfig::default(),
            4096,
            tracks,
        )
    };

    for tracks in [
        &[TrackId(0)][..],
        &[TrackId(0x000f)],
        &[TrackId(0x1fff)],
        &[TrackId(u64::MAX)],
        &[TrackId(0x0010), TrackId(0x1ffe), TrackId(0x0010)],
    ] {
        assert!(
            matches!(
                select(tracks),
                Err(Error::Invalid("MPEG-TS packet track selection"))
            ),
            "selection {tracks:?}"
        );
    }
    assert!(select(&[TrackId(0x1ffe), TrackId(0x0010)]).is_ok());
    assert!(select(&[]).is_ok());
    let mut reader = select(&[TrackId(0x1ffe), TrackId(0x0010)]).unwrap();
    reader.close();
    assert_eq!(pool.used(), Budget::control_storage_bytes());
    assert!(matches!(reader.reset(), Err(Error::Closed)));
}

#[test]
fn packet_track_selection_keeps_source_events_and_survives_reset() {
    const OTHER_PID: u16 = PID + 1;
    let complete = adts(&[1, 2, 3, 4]);
    let mut source = Transport::new();
    source.tables(&[(0x0f, PID, &[]), (0x0f, OTHER_PID, &[])], 0);
    source.pes(PID, 0xc0, &complete, Some(90_000), None);
    source.pes(OTHER_PID, 0xc0, &complete[..8], Some(90_000), None);

    let limits = ReaderConfig::default();
    let mut all = Drive::new(&source.bytes, limits, 1536, 2048);
    loop {
        match all.next() {
            Err(Error::Truncated) => break,
            Ok(Some(_)) => {}
            result => panic!("expected the unselected frame to be incomplete: {result:?}"),
        }
    }

    let mut selected = Drive::new(&source.bytes, limits, 187, 128);
    selected.reader = Reader::new_with_packet_tracks(
        &selected.pool,
        ID,
        selected.reader.capabilities(),
        limits,
        4096,
        &[TrackId(u64::from(PID))],
    )
    .unwrap();

    for round in 0..2 {
        let mut payloads = 0;
        let mut source_pids = Vec::new();
        while let Some(event) = selected.next().unwrap() {
            match event {
                Event::Packet(packet) => {
                    assert_eq!(packet.track(), TrackId(u64::from(PID)));
                    assert_eq!(packet.payload(), complete);
                    payloads += 1;
                }
                Event::Other(ReaderEvent::Source(event)) => {
                    if let SourceEventView::Pes(pes) = event.event() {
                        source_pids.push(pes.pid);
                    }
                }
                _ => {}
            }
        }
        assert_eq!(payloads, 1);
        assert_eq!(source_pids, [PID, OTHER_PID]);
        assert_eq!(selected.reader.track_count(), 2);
        if round == 0 {
            assert_eq!(selected.reader.reset().unwrap().offset, 0);
            selected.catalogue.clear();
        }
    }
}
