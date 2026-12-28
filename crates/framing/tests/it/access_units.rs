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

#[test]
fn an_aac_packet_is_borrowed_until_its_frame_is_written() {
    let pool = Budget::new(1 << 20).unwrap();
    let cancel = AtomicBool::new(false);
    let mut setup = AccessUnits::for_track(&pool, &Audio, AccessUnitLimits::default()).unwrap();
    let mut units = run_build(|work| setup.step(work, &cancel))
        .unwrap()
        .unwrap();
    // The first frame is made from the program config element and the packet.
    let mut first = units.packet(&Audio).unwrap();
    drop(run_build(|work| first.step(work, &cancel)).unwrap());
    drop(first);
    let before = pool.used();
    let mut job = units.packet(&Audio).unwrap();
    assert_eq!(pool.used(), before);
    let unit = run_build(|work| job.step(work, &cancel)).unwrap().unwrap();
    assert_eq!(&unit.payload()[7..], BLOCK);
}

#[test]
fn a_refused_program_allocation_keeps_the_parsed_configuration() {
    use triergon_core::{Bytes, Error, SourceId, WorkBudget};
    use triergon_framing::{
        BuildStep,
        aac::{AacAscParser, AacConfigLimits, AacSource},
    };

    let pool = Budget::new(1 << 20).unwrap();
    let cancel = AtomicBool::new(false);
    let limits = AccessUnitLimits::default();
    let mut parser = AacAscParser::new(
        &pool,
        AacSource {
            source: SourceId(0),
            generation: 0,
            offset: 0,
        },
        Bytes::copy_from_slice(&pool, CONFIGURATION).unwrap(),
        AacConfigLimits {
            maximum_record_bytes: limits.configuration_bytes,
            maximum_pce_elements: limits.pce_elements,
            maximum_comment_bytes: limits.pce_comment_bytes,
        },
    )
    .unwrap();
    let mut yields = 0;
    while matches!(
        parser.step(&mut WorkBudget::new(1), &cancel).unwrap(),
        BuildStep::Yield
    ) {
        yields += 1;
    }
    drop(parser);

    let mut setup = AccessUnits::for_track(&pool, &Audio, limits).unwrap();
    for _ in 0..yields {
        assert!(matches!(
            setup.step(&mut WorkBudget::new(1), &cancel),
            Ok(BuildStep::Yield)
        ));
    }
    let blocker = pool.reserve(pool.available()).unwrap();
    assert!(matches!(
        setup.step(&mut WorkBudget::new(2), &cancel),
        Err(Error::Backpressure { .. })
    ));
    drop(blocker);

    let mut units = run_build(|work| setup.step(work, &cancel))
        .unwrap()
        .unwrap();
    let mut job = units.packet(&Audio).unwrap();
    let frame = run_build(|work| job.step(work, &cancel)).unwrap().unwrap();
    assert_eq!(&frame.payload()[7..], [PROGRAM, BLOCK].concat());
}
