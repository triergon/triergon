//! Independent MPEG transport syntax for comparison fixtures.

type R<T> = Result<T, String>;

pub const CLOCK_MODULUS: u64 = 1 << 33;

pub enum Fill {
    Adaptation,
    Trailing,
}

pub struct Pes<'a> {
    pub body: &'a [u8],
    pub pts: Option<u64>,
    pub dts: Option<u64>,
    pub unbounded: bool,
    pub aligned: bool,
}

pub struct Mux {
    pub bytes: Vec<u8>,
    counters: [u8; 8192],
}

impl Mux {
    pub fn new() -> Self {
        Self {
            bytes: Vec::new(),
            counters: [0; 8192],
        }
    }

    pub fn append_payload(&mut self, pid: u16, raw: &[u8], size: usize, fill: Fill) {
        for (index, chunk) in raw.chunks(size).enumerate() {
            let mut packet = [0xff; 188];
            let cc = &mut self.counters[usize::from(pid)];
            packet[..4].copy_from_slice(&[
                0x47,
                ((pid >> 8) as u8) | if index == 0 { 0x40 } else { 0 },
                pid as u8,
                0x10 | *cc,
            ]);
            *cc = (*cc + 1) & 15;
            let at = if chunk.len() == 184 || matches!(fill, Fill::Trailing) {
                4
            } else {
                packet[3] |= 0x20;
                packet[4] = (183 - chunk.len()) as u8;
                if packet[4] != 0 {
                    packet[5] = 0;
                }
                188 - chunk.len()
            };
            packet[at..at + chunk.len()].copy_from_slice(chunk);
            self.bytes.extend_from_slice(&packet);
        }
    }

    pub fn section(&mut self, pid: u16, section: &[u8], fill: Fill) {
        let mut payload = vec![0];
        payload.extend_from_slice(section);
        self.append_payload(pid, &payload, 184, fill);
    }

    pub fn append_pcr(&mut self, pid: u16, base: u64, discontinuity: bool) {
        let mut packet = [0xff; 188];
        packet[..6].copy_from_slice(&[
            0x47,
            (pid >> 8) as u8,
            pid as u8,
            0x20 | (self.counters[usize::from(pid)].wrapping_sub(1) & 15),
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

    pub fn append_pes(&mut self, pid: u16, stream_id: u8, part: &Pes<'_>, size: usize) -> R<()> {
        let mut optional = Vec::new();
        for (value, prefix) in [
            (part.pts, if part.dts.is_some() { 3 } else { 2 }),
            (part.dts, 1),
        ] {
            if let Some(value) = value {
                if value >= CLOCK_MODULUS {
                    return Err("clock exceeds 33 source bits".into());
                }
                optional.extend(timestamp(prefix, value));
            }
        }
        let length = if part.unbounded {
            0
        } else {
            u16::try_from(part.body.len() + optional.len() + 3).map_err(|e| e.to_string())?
        };
        let mut pes = vec![
            0,
            0,
            1,
            stream_id,
            (length >> 8) as u8,
            length as u8,
            if part.aligned { 0x84 } else { 0x80 },
            if part.dts.is_some() {
                0xc0
            } else if part.pts.is_some() {
                0x80
            } else {
                0
            },
            optional.len() as u8,
        ];
        pes.extend(optional);
        pes.extend_from_slice(part.body);
        self.append_payload(pid, &pes, size, Fill::Adaptation);
        Ok(())
    }
}

fn timestamp(prefix: u8, ticks: u64) -> [u8; 5] {
    [
        (prefix << 4) | ((ticks >> 29) as u8 & 0x0e) | 1,
        (ticks >> 22) as u8,
        ((ticks >> 14) as u8 & 0xfe) | 1,
        (ticks >> 7) as u8,
        ((ticks << 1) as u8 & 0xfe) | 1,
    ]
}

fn psi(table: u8, extension: u16, version: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![table];
    bytes.extend((0xb000 | (body.len() + 9) as u16).to_be_bytes());
    bytes.extend(extension.to_be_bytes());
    bytes.extend([0xc1 | version << 1, 0, 0]);
    bytes.extend(body);
    bytes.extend(super::crc32_mpeg(&bytes).to_be_bytes());
    bytes
}

pub fn pat(transport_id: u16, programs: &[(u16, u16)]) -> Vec<u8> {
    let mut body = Vec::new();
    for &(program, pid) in programs {
        body.extend(program.to_be_bytes());
        body.extend((0xe000 | pid).to_be_bytes());
    }
    psi(0, transport_id, 0, &body)
}

pub fn pmt<'a>(
    program: u16,
    version: u8,
    pcr_pid: u16,
    streams: impl IntoIterator<Item = (u8, u16, &'a [u8])>,
) -> Vec<u8> {
    let mut body = (0xe000 | pcr_pid).to_be_bytes().to_vec();
    body.extend([0xf0, 0]);
    for (kind, pid, descriptors) in streams {
        body.push(kind);
        body.extend((0xe000 | pid).to_be_bytes());
        body.extend((0xf000 | descriptors.len() as u16).to_be_bytes());
        body.extend(descriptors);
    }
    psi(2, program, version, &body)
}

/// Give each whole transport packet the four-byte extra header of its carrier.
pub fn m2ts(input: &[u8], header: impl Fn(u32) -> u32) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len() / 188 * 192);
    for (index, packet) in input.chunks_exact(188).enumerate() {
        output.extend_from_slice(&header(index as u32).to_be_bytes());
        output.extend_from_slice(packet);
    }
    output
}
