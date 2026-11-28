//! Signal bounds and configuration checks for the SILK layer.

use super::*;

/// The SILK configuration of round `round`: every bandwidth, duration and channel count.
fn config_of_round(round: usize) -> SilkConfig {
    let config = (round % 3) * 4 + (round / 3) % 4;
    let stereo = (round / 12) % 2;
    SilkConfig::of(Toc::parse((config << 3 | stereo << 2) as u8)).unwrap()
}

#[test]
fn malformed_frames_never_panic() {
    let mut decoder = SilkDecoder::new();
    let mut state = 0x1234_5678u32;
    let mut left = [0.0f32; 2880];
    let mut right = [0.0f32; 2880];
    for round in 0..3000 {
        let len = (round * 7) % 300;
        let data: Vec<u8> = (0..len)
            .map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                (state >> 24) as u8
            })
            .collect();
        let silk = config_of_round(round);
        let duration = silk.duration_48k();
        let mut rc = RangeDecoder::new(&data);
        let mut out: [&mut [f32]; 2] = [&mut left[..duration], &mut right[..duration]];
        let mut pulses = [0; MAX_PACKET_PULSES];
        let layer = SilkLayer::parse(&mut rc, silk, &mut pulses);
        decoder.decode(
            silk,
            &layer,
            &pulses,
            &mut out[..1 + round % 2],
            &mut Scratch::new(),
        );
        // The interpolation filters have a worst-case gain below 1.91 for clamped input.
        let worst = left[..duration].iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(worst.is_finite() && worst <= 1.91, "{worst}");
    }
}

#[test]
fn tocs_name_the_silk_layer() {
    let rate_and_duration =
        |toc: u8| SilkConfig::of(Toc::parse(toc)).map(|c| (c.rate(), c.duration_48k()));
    assert_eq!(rate_and_duration(3 << 3), Some((8000, 2880)));
    assert_eq!(rate_and_duration(5 << 3 | 4), Some((12000, 960)));
    assert_eq!(rate_and_duration(12 << 3), Some((16000, 480)));
    assert_eq!(rate_and_duration(15 << 3), Some((16000, 960)));
    assert_eq!(rate_and_duration(31 << 3), None);
}

#[test]
fn packet_splitting_follows_the_frame_codes() {
    use crate::packet::Packet;

    fn parse(packet: &[u8]) -> Option<Packet<'_>> {
        Packet::parse(packet, false).ok()
    }
    assert_eq!(parse(&[0x08, 1, 2, 3]).map(|p| p.frames().len()), Some(1));
    assert_eq!(
        parse(&[0x09, 1, 2, 3, 4]).map(|p| p.frames().len()),
        Some(2)
    );
    assert_eq!(
        parse(&[0x0a, 1, 9, 3, 4]).map(|p| p.frames()[1].len()),
        Some(2)
    );
    assert_eq!(
        parse(&[0x0b, 0x03, 1, 2, 3]).map(|p| p.frames().len()),
        Some(3)
    );
}
