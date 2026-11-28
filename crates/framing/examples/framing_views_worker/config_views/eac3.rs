use std::io::Write;

use triergon_core::{Budget, Bytes, InputWindow, SourceCapabilities, SourceId, Step, WorkBudget};
use triergon_framing::{
    BuildStep,
    ac3::{
        Ac3Frame, Ac3FrameDetails, Ac3FrameHeader, Ac3FrameLimits, Ac3FrameReader,
        Ac3StreamSelection, Eac3BitRange, Eac3Bsi, Eac3BsiLimits, Eac3BsiParser,
    },
};

use super::{CANCEL, error, refusal};
use triergon_harness_runner::{Action, Totals};

const SOURCE: SourceId = SourceId(1);
const FRAME_BYTES: usize = 4096;
const BSI_BITS: usize = FRAME_BYTES * 8;

fn frames(
    input: &[u8],
    pool: &Budget,
    selection: Ac3StreamSelection,
    mut observe: impl FnMut(Ac3Frame) -> Result<bool, String>,
) -> Result<Option<u64>, String> {
    let capabilities = SourceCapabilities {
        length: Some(input.len() as u64),
        random_access: false,
    };
    let mut reader = Ac3FrameReader::new(
        pool,
        SOURCE,
        capabilities,
        selection,
        Ac3FrameLimits {
            maximum_frame_bytes: FRAME_BYTES,
            maximum_frames: input.len() / 6 + 1,
            maximum_input_window: input.len().max(1),
        },
    )
    .map_err(error)?;
    let source = Bytes::copy_from_slice(pool, input).map_err(error)?;
    let mut frame_offset = 0;
    loop {
        match reader.step(&mut WorkBudget::new(16384), &CANCEL) {
            Ok(Step::Ready(frame)) => {
                frame_offset = frame.facts().offset + frame.bytes().len() as u64;
                if !observe(frame)? {
                    return Ok(None);
                }
            }
            Ok(Step::NeedInput(request)) if request.offset == input.len() as u64 => {
                reader.finish(SOURCE, request.token).map_err(error)?;
            }
            Ok(Step::NeedInput(request)) => {
                let start = request.offset as usize;
                let end = start.saturating_add(request.maximum).min(input.len());
                let bytes = source.slice(start..end).map_err(error)?;
                let window = InputWindow::new(SOURCE, request.token, request.offset, bytes)
                    .map_err(error)?;
                reader.provide_owned(window).map_err(error)?;
            }
            Ok(Step::End(_)) => return Ok(None),
            Ok(Step::Yield) => {}
            Ok(Step::Backpressure(_)) => return Err("E-AC-3 comparison budget exhausted".into()),
            Err(value) => {
                refusal(value)?;
                return Ok(Some(frame_offset));
            }
        }
    }
}

fn parse(
    pool: &Budget,
    frame: Ac3Frame,
    maximum_bsi_bits: usize,
    maximum_frame_bytes: usize,
) -> Result<Option<Eac3Bsi>, String> {
    let limits = Eac3BsiLimits {
        maximum_frame_bytes,
        maximum_bsi_bits,
    };
    let result = Eac3BsiParser::new(pool, frame, limits)
        .and_then(|mut parser| parser.step(&mut WorkBudget::new(BSI_BITS as u64 + 1), &CANCEL));
    match result {
        Ok(BuildStep::Ready(bsi)) => Ok(Some(bsi)),
        Ok(_) => Err("E-AC-3 BSI parser did not complete".into()),
        Err(value) => {
            refusal(value)?;
            Ok(None)
        }
    }
}

pub(super) fn inspect(input: &[u8], bits: usize, bytes: usize) -> Action<'_> {
    Box::new(move |work, mut trace| {
        let pool = Budget::new(input.len() + 32768).map_err(error)?;
        let mut count = 0;
        let mut refused = false;
        let failure = frames(input, &pool, Ac3StreamSelection::Eac3Only, |frame| {
            let offset = frame.facts().offset;
            let Some(bsi) = parse(&pool, frame, bits, bytes)? else {
                refused = true;
                work.record_trace(&mut trace, 8, &[offset], &[])?;
                return Ok(false);
            };
            wire_rows(&bsi, work, &mut trace)?;
            count += 1;
            Ok(true)
        })?;
        if let Some(offset) = failure {
            work.record_trace(&mut trace, 8, &[offset], &[])?;
        } else if !refused {
            work.record_trace(&mut trace, 7, &[count], &[])?;
        }
        Ok(())
    })
}

fn wire_rows(
    bsi: &Eac3Bsi,
    work: &mut Totals,
    trace: &mut Option<&mut dyn Write>,
) -> Result<(), String> {
    fn scalar(value: Option<impl Into<u64>>) -> [u64; 3] {
        [u64::from(value.is_some()), value.map_or(0, Into::into), 0]
    }
    fn range(value: Option<Eac3BitRange>) -> [u64; 3] {
        value.map_or([0; 3], |r| [1, r.start_bit() as u64, r.bit_count() as u64])
    }
    let frame = bsi.frame().facts();
    let f = bsi.facts();
    work.record_trace(
        trace,
        1,
        &[frame.offset, frame.header.frame_bytes as u64],
        &[],
    )?;
    let rows = [
        scalar(Some(f.end_bit as u64)),
        scalar(Some(f.prefix_end_bit as u64)),
        range(f.mixing_metadata),
        scalar(f.mixing_definition),
        range(f.informational_metadata),
        scalar(f.bitstream_mode),
        scalar(f.copyright),
        scalar(f.original),
        scalar(f.surround_mode),
        scalar(f.headphone_mode),
        scalar(f.surround_ex_mode),
        scalar(f.production),
        scalar(f.second_production),
        scalar(f.source_fscod),
        scalar(f.converter_sync),
        scalar(f.block_id),
        scalar(f.effective_block_id),
        scalar(f.converted_frame_size_code),
        range(f.additional_bsi),
        scalar(Some(f.trailer.auxiliary_data_present)),
        scalar(f.trailer.auxiliary_length_code),
        scalar(Some(f.trailer.encoder_info)),
        scalar(Some(f.trailer.crc2_word)),
        scalar(bsi.channel_map_channels()),
        scalar(bsi.channel_map_matches_coded_count()),
    ];
    for (index, [present, first, last]) in rows.into_iter().enumerate() {
        work.record_trace(trace, 3, &[index as u64, present, first, last], &[])?;
    }
    if let Some(range) = f.additional_bsi {
        let span = bsi.bit_span(range).map_err(error)?;
        let bytes = span.covering_bytes().map_err(error)?;
        work.record_trace(trace, 2, &[bytes.len() as u64], bytes.as_ref())?;
    }
    Ok(())
}

pub(super) fn decoded(input: &[u8]) -> Action<'_> {
    Box::new(move |work, mut trace| {
        let pool = Budget::new(input.len() + 32768).map_err(error)?;
        let mut packet: Option<Packet> = None;
        let mut count = 0;
        let mut refused = false;
        // An access unit is an independent substream, E-AC-3 or AC-3, and the dependent
        // substreams after it (ATSC A/52:2018 Annex E).
        let failure = frames(input, &pool, Ac3StreamSelection::Any, |frame| {
            let offset = frame.facts().offset;
            let header = frame.facts().header;
            let dependent = matches!(header.details, Ac3FrameDetails::Eac3 { stream_type: 1, .. });
            if !dependent && let Some(previous) = packet.take() {
                previous.emit(work, &mut trace)?;
                count += 1;
            }
            let channel_map = match header.details {
                Ac3FrameDetails::Ac3 {
                    bsmod,
                    center_mix,
                    surround_mix,
                    surround_mode,
                    ..
                } => {
                    let mix = (center_mix, surround_mix);
                    packet = Some(Packet::ac3(header, offset, bsmod, surround_mode, mix));
                    return Ok(true);
                }
                Ac3FrameDetails::Eac3 { channel_map, .. } => channel_map,
            };
            let Some(bsi) = parse(&pool, frame, BSI_BITS, FRAME_BYTES)? else {
                packet = None;
                work.record_trace(&mut trace, 8, &[offset], &[])?;
                refused = true;
                return Ok(false);
            };
            if dependent {
                let group = packet
                    .as_mut()
                    .ok_or("dependent E-AC-3 frame without a primary frame")?;
                group.size += header.frame_bytes;
                group.layout |= channel_map.map_or_else(|| layout(header), custom_layout);
                // The downmix levels are those of the last syncframe of the unit.
                group.mix = eac3_mix(&bsi);
            } else {
                packet = Some(Packet::new(&bsi));
            }
            Ok(true)
        })?;
        if let Some(previous) = packet {
            previous.emit(work, &mut trace)?;
            count += 1;
        }
        if let Some(offset) = failure {
            work.record_trace(&mut trace, 8, &[offset], &[])
        } else if refused {
            Ok(())
        } else {
            work.record_trace(&mut trace, 7, &[count], &[])
        }
    })
}

struct Packet {
    offset: u64,
    size: usize,
    rate: u32,
    samples: u16,
    layout: u64,
    service: u8,
    matrix: u8,
    mix: Option<[u64; 6]>,
}

impl Packet {
    fn new(bsi: &Eac3Bsi) -> Self {
        let frame = bsi.frame().facts();
        let header = frame.header;
        let facts = bsi.facts();
        let service = facts.bitstream_mode.unwrap_or(0);
        let matrix = match (
            facts.surround_mode,
            facts.headphone_mode,
            facts.surround_ex_mode,
        ) {
            (_, Some(2), _) => 6,
            (Some(2), _, _) => 1,
            (_, _, Some(2)) => 5,
            (_, _, Some(3)) => 4,
            _ => 0,
        };
        Self {
            offset: frame.offset,
            size: header.frame_bytes,
            rate: header.sample_rate_hz,
            samples: header.coded_samples(),
            layout: layout(header),
            service: if service == 7 && header.acmod > 1 {
                8
            } else {
                service
            },
            matrix,
            mix: eac3_mix(bsi),
        }
    }

    /// The unit an AC-3 syncframe starts: its rate, 1536 samples, its layout, `bsmod` as
    /// the service and `dsurmod` as the matrix encoding (the Annex D extended fields are
    /// not read), and the downmix levels of its mix level codes (A/52 Tables 5.9 and 5.10).
    fn ac3(
        header: Ac3FrameHeader,
        offset: u64,
        bsmod: u8,
        surround_mode: Option<u8>,
        (center_mix, surround_mix): (Option<u8>, Option<u8>),
    ) -> Self {
        Self {
            offset,
            size: header.frame_bytes,
            rate: header.sample_rate_hz,
            samples: header.coded_samples(),
            layout: layout(header),
            service: if bsmod == 7 && header.acmod > 1 {
                8
            } else {
                bsmod
            },
            // Dolby Surround (1) for `dsurmod` 2, else none.
            matrix: u8::from(surround_mode == Some(2)),
            mix: (header.acmod > 2).then(|| {
                // Reserved codes as the intermediate -4.5 and -6 dB; no Lt/Rt levels in the
                // main syntax, reported as -3 dB.
                let center = match center_mix {
                    Some(0) => 4,
                    Some(2) => 6,
                    _ => 5,
                };
                let surround = match surround_mix {
                    Some(0) => 4,
                    Some(2) => 7,
                    _ => 6,
                };
                [0, LEVEL[center], LEVEL[4], LEVEL[surround], LEVEL[4], 0]
            }),
        }
    }

    fn emit(self, work: &mut Totals, trace: &mut Option<&mut dyn Write>) -> Result<(), String> {
        work.record_trace(
            trace,
            1,
            &[
                self.offset,
                self.size as u64,
                self.rate.into(),
                self.samples.into(),
                self.layout.count_ones().into(),
                self.layout,
                self.service.into(),
                self.matrix.into(),
            ],
            &[],
        )?;
        if let Some(levels) = self.mix {
            work.record_trace(trace, 3, &levels, &[])?;
        }
        Ok(())
    }
}

// Native AVChannelLayout masks in the published AVChannel order.
fn layout(header: Ac3FrameHeader) -> u64 {
    [3, 4, 3, 7, 259, 263, 1539, 1543][usize::from(header.acmod)]
        | if header.lfe_on { 8 } else { 0 }
}

fn custom_layout(map: u16) -> u64 {
    const LOCATION_MASKS: [u64; 16] = [
        1,
        4,
        2,
        1 << 9,
        1 << 10,
        (1 << 6) | (1 << 7),
        (1 << 4) | (1 << 5),
        1 << 8,
        1 << 11,
        (1 << 33) | (1 << 34),
        (1 << 31) | (1 << 32),
        (1 << 12) | (1 << 14),
        1 << 13,
        (1 << 36) | (1 << 37),
        1 << 35,
        1 << 3,
    ];
    LOCATION_MASKS
        .iter()
        .enumerate()
        .filter(|(bit, _)| map & (0x8000 >> bit) != 0)
        .fold(0, |layout, (_, mask)| layout | mask)
}

/// The downmix levels of an E-AC-3 syncframe with more than two front and surround
/// channels: its mixing metadata, or the defaults where it carries none.
fn eac3_mix(bsi: &Eac3Bsi) -> Option<[u64; 6]> {
    let header = bsi.frame().facts().header;
    (header.acmod > 2).then(|| match bsi.facts().mixing_metadata {
        Some(range) => mix_levels(bsi.frame().bytes(), range, header),
        None => [0, LEVEL[5], LEVEL[0], LEVEL[6], LEVEL[0], 0],
    })
}

/// The mix level table of A/52 Annex D and E, gains scaled to five decimal places.
const LEVEL: [u64; 8] = [141421, 118921, 100000, 84090, 70711, 59460, 50000, 0];

fn mix_levels(bytes: &Bytes, range: Eac3BitRange, header: Ac3FrameHeader) -> [u64; 6] {
    let mut bit = range.start_bit() + 1;
    let mut field = |width: usize| {
        let start = bit;
        bit += width;
        (start..bit).fold(0_u8, |value, k| {
            value << 1 | (bytes[k / 8] >> (7 - k % 8)) & 1
        })
    };
    let mode = header.acmod;
    // The wire assigns 1 to Lt/Rt and 2 to Lo/Ro. AVDownmixType reverses these.
    let downmix = [0_u64, 2, 1, 3][usize::from(field(2))];
    let (center_ltrt, center) = if matches!(mode, 3 | 5 | 7) {
        (field(3), field(3))
    } else {
        (0, 4)
    };
    let (surround_ltrt, surround) = if mode >= 4 {
        (field(3), field(3))
    } else {
        (0, 5)
    };
    let lfe = if header.lfe_on && field(1) != 0 {
        let db = 10.0 - f64::from(field(5));
        (10_f64.powf(db / 20.0) * 100_000.0).round() as u64
    } else {
        0
    };
    [
        downmix,
        LEVEL[usize::from(center)],
        LEVEL[usize::from(center_ltrt)],
        LEVEL[usize::from(surround)],
        LEVEL[usize::from(surround_ltrt)],
        lfe,
    ]
}
