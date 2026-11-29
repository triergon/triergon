//! Authored H.222.0 PSI and EN 300 468 subtitling descriptor controls.
use std::path::Path;

use super::write;
use crate::fixtures::ts::{Fill::Trailing, Mux, pat, pmt as section_pmt};

pub(super) fn fixtures(dir: &Path) -> Result<(), String> {
    let mut two_programs = Mux::new();
    two_programs.section(0, &pat(1, &[(1, 0x1000), (2, 0x1001)]), Trailing);
    two_programs.section(
        0x1000,
        &pmt(1, 0, 0x100, &[(0x1b, 0x100, vec![])]),
        Trailing,
    );
    two_programs.section(
        0x1001,
        &pmt(2, 0, 0x101, &[(0x24, 0x101, vec![])]),
        Trailing,
    );
    write(dir, "two-programs.ts", &two_programs.bytes)?;

    for (name, pcr_pid, stream) in [
        ("no-pcr.ts", 0x1fff, (0x1b, 0x100, vec![])),
        (
            "three-languages.ts",
            0x100,
            (0x0f, 0x100, b"\x0a\x0ceng\x00deu\x02fra\x03".to_vec()),
        ),
        (
            "two-dvb-services.ts",
            0x100,
            (
                6,
                0x100,
                b"\x59\x10eng\x14\x00\x01\x00\x02deu\x24\x00\x03\x00\x04".to_vec(),
            ),
        ),
    ] {
        let mut data = Mux::new();
        data.section(0, &pat(1, &[(1, 0x1000)]), Trailing);
        data.section(0x1000, &pmt(1, 0, pcr_pid, &[stream]), Trailing);
        write(dir, name, &data.bytes)?;
    }

    let mut video = Mux::new();
    video.section(0, &pat(1, &[(1, 0x1000)]), Trailing);
    // Each of the nine AVC flags, and each of the nine HEVC flags, takes
    // both values with every combination of the other eight in its descriptor.
    // Vary the non-flag fields independently of the presence of the temporal tail.
    for version in 0..32 {
        let mut streams = Vec::new();
        for index in 0..16 {
            let flags = u16::from(version) * 16 + index;
            let avc = vec![
                0x28,
                4,
                66 + (flags % 59) as u8,
                ((flags >> 3) as u8) << 2 | (flags % 4) as u8,
                10 + (flags % 52) as u8,
                ((flags & 7) as u8) << 5 | 0x1f,
            ];
            let hevc = hevc(flags);
            streams.push((0x1b, 0x100 + index * 2, avc));
            streams.push((0x24, 0x101 + index * 2, hevc));
        }
        video.section(0x1000, &pmt(1, version, 0x100, &streams), Trailing);
    }
    write(dir, "video-descriptor-flags.ts", &video.bytes)
}

pub(super) fn recovery_rebind(root: &Path, dir: &Path) -> Result<(), String> {
    let path = root.join("crates/mpegts/tests/data/ts188-basic.ts");
    let input = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let sample = input
        .get(376..564)
        .ok_or("basic TS control has no PES carrier")?;
    let hevc_path = root.join("crates/mpegts/tests/data/raw-hevc-structural.hevc");
    let hevc = std::fs::read(&hevc_path).map_err(|e| format!("{}: {e}", hevc_path.display()))?;
    let mut hevc_carrier = [0xff; 188];
    let Some(pes) = 188usize
        .checked_sub(14 + hevc.len())
        .filter(|&start| start >= 6)
    else {
        return Err("HEVC control does not fit a single TS carrier".into());
    };
    hevc_carrier[..6].copy_from_slice(&[0x47, 0x41, 0, 0x31, (pes - 5) as u8, 0]);
    hevc_carrier[pes..pes + 14].copy_from_slice(&sample[147..161]);
    hevc_carrier[pes + 4..pes + 6].copy_from_slice(&((hevc.len() + 8) as u16).to_be_bytes());
    hevc_carrier[pes + 14..].copy_from_slice(&hevc);

    let mut data = Mux::new();
    data.section(0, &pat(1, &[(0, 0x10), (1, 0x1000)]), Trailing);
    let tracks = [(0x1b, 0x100, Vec::new())];
    data.section(0x1000, &pmt(1, 0, 0x100, &tracks), Trailing);
    data.bytes.extend_from_slice(sample);
    let retyped = [(0x24, 0x100, Vec::new())];
    data.section(0x1000, &pmt(1, 1, 0x100, &retyped), Trailing);
    data.bytes.extend_from_slice(&hevc_carrier);
    write(dir, "selected-pmt-rebind.ts", &data.bytes)
}

fn hevc(flags: u16) -> Vec<u8> {
    let subset = flags & 8 != 0;
    let mut descriptor = vec![0x38, if subset { 15 } else { 13 }];
    let profile_space = ((flags >> 3) % 4) as u8;
    let tier = (flags >> 8) as u8;
    descriptor.push(profile_space << 6 | tier << 5 | (flags % 32) as u8);
    descriptor.extend((u32::from(flags).wrapping_mul(0x10204081)).to_be_bytes());
    let copied = u64::from(flags).wrapping_mul(0x13579bdf) & ((1 << 44) - 1);
    let constraints = u64::from((flags >> 4) & 15) << 44 | copied;
    descriptor.extend(&constraints.to_be_bytes()[2..]);
    descriptor.push(30 + (flags % 156) as u8);
    descriptor.push((flags as u8 & 15) << 4 | 0x0c | ((flags >> 5) % 4) as u8);
    if subset {
        let min = (flags >> 6) as u8 % 7;
        let max = min + flags as u8 % (7 - min);
        descriptor.extend([min << 5 | 31, max << 5 | 31]);
    }
    descriptor
}

fn pmt(program: u16, version: u8, pcr_pid: u16, streams: &[(u8, u16, Vec<u8>)]) -> Vec<u8> {
    section_pmt(
        program,
        version,
        pcr_pid,
        streams
            .iter()
            .map(|(kind, pid, descriptors)| (*kind, *pid, descriptors.as_slice())),
    )
}
