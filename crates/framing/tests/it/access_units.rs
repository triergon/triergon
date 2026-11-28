use std::sync::atomic::AtomicBool;
use triergon_core::container::{CodecId, MediaKind, PacketInfo, RandomAccess, TrackId, TrackInfo};
use triergon_core::{Budget, TimeBase};
use triergon_framing::{
    compat::nal::access::{AccessUnitLimits, AccessUnits},
    run_build,
};

const ID: TrackId = TrackId(1);
// AAC LC at 48 kHz, channel configuration zero, one front channel pair.
const CONFIGURATION: &[u8] = b"\x11\x80\x24\xc4\x00\x00\x20\x01x";
const PROGRAM: &[u8] = b"\xa4\x98\x80\x00\x04\x00\x01x";
const BLOCK: &[u8] = b"\x21\x10\x05";

struct Audio;

impl TrackInfo for Audio {
    fn id(&self) -> TrackId {
        ID
    }
    fn kind(&self) -> MediaKind {
        MediaKind::Audio
    }
    fn codec_tag(&self) -> &[u8] {
        b"mp4a"
    }
    fn codec(&self) -> CodecId {
        CodecId::Aac
    }
    fn configuration(&self) -> &[u8] {
        CONFIGURATION
    }
}

impl PacketInfo for Audio {
    fn track(&self) -> TrackId {
        ID
    }
    fn payload(&self) -> &[u8] {
        BLOCK
    }
    fn time_base(&self) -> TimeBase {
        TimeBase::new(1, 48_000).unwrap()
    }
    fn pts(&self) -> Option<i64> {
        None
    }
    fn dts(&self) -> Option<i64> {
        None
    }
    fn duration(&self) -> Option<i64> {
        None
    }
    fn random_access(&self) -> RandomAccess {
        RandomAccess::Sync
    }
}

#[test]
fn reset_rearms_the_program_element_until_a_frame_is_published() {
    let pool = Budget::new(1 << 20).unwrap();
    let cancel = AtomicBool::new(false);
    let mut setup = AccessUnits::for_track(&pool, &Audio, AccessUnitLimits::default()).unwrap();
    let mut units = run_build(|work| setup.step(work, &cancel))
        .unwrap()
        .unwrap();
    let payload = |units: &mut AccessUnits| {
        let mut job = units.packet(&Audio).unwrap();
        run_build(|work| job.step(work, &cancel))
            .unwrap()
            .unwrap()
            .payload()[7..]
            .to_vec()
    };
    let with_program = [PROGRAM, BLOCK].concat();
    assert_eq!(payload(&mut units), with_program);
    assert_eq!(payload(&mut units), BLOCK);
    units.reset();
    drop(units.packet(&Audio).unwrap());
    assert_eq!(payload(&mut units), with_program);
    assert_eq!(payload(&mut units), BLOCK);
}
