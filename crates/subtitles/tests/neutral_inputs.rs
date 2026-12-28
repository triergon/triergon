use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Bytes, Error, SourceId, Time, WorkBudget};
use triergon_subtitles::text::{
    Encoding, Format, Input, Limits, Packet, PacketOutcome, Receiver, Status, Timing,
};

#[derive(Debug)]
struct Owner(Box<u8>);

fn packet(pool: &Budget, source_id: SourceId, bytes: &[u8]) -> Packet<Owner> {
    Packet {
        input: Input {
            format: Format::Utf8Packet,
            encoding: Encoding::Utf8,
            payload: Bytes::copy_from_slice(pool, bytes).unwrap(),
            codec_id: None,
            codec_private: None,
            charset_label: None,
            addition: None,
            timing: Timing::exact(Some(Time::new(1, 90_000).unwrap()), None),
            source_id,
            generation: 3,
            sequence: 9,
            configuration_epoch: 2,
            container_position: None,
        },
        metadata: Owner(Box::new(7)),
    }
}

#[test]
fn admission_returns_the_same_owner_and_bytes() {
    let pool = Budget::new(1 << 20).unwrap();
    let mut receiver = Receiver::new(&pool, SourceId(1), 3, Limits::default());
    let packet = packet(&pool, SourceId(2), b"cue");
    let bytes = packet.input.payload.as_ref().as_ptr();
    let owner = std::ptr::from_ref(packet.metadata.0.as_ref());
    let error = receiver.provide(packet).unwrap_err();
    assert_eq!(error.error, Error::SourceMismatch);
    assert_eq!(error.value.input.payload.as_ref().as_ptr(), bytes);
    assert_eq!(std::ptr::from_ref(error.value.metadata.0.as_ref()), owner);
    assert!(!receiver.is_pending());
}

#[test]
fn a_refused_packet_leaves_the_receiver_open_for_the_next_owner() {
    let pool = Budget::new(1 << 20).unwrap();
    let mut receiver = Receiver::new(&pool, SourceId(1), 3, Limits::default());
    let bad = packet(&pool, SourceId(1), &[0xef]);
    let owner = std::ptr::from_ref(bad.metadata.0.as_ref());
    receiver.provide(bad).unwrap();
    let cancel = AtomicBool::new(false);
    assert!(matches!(
        receiver.poll(&mut WorkBudget::new(0), &cancel).unwrap(),
        Status::Yield
    ));
    assert!(receiver.is_pending());
    let Status::Ready(PacketOutcome::Refused(refused)) =
        receiver.poll(&mut WorkBudget::new(100), &cancel).unwrap()
    else {
        panic!("refused text input");
    };
    assert_eq!(refused.error, Error::Invalid("incomplete Unicode scalar"));
    assert_eq!(refused.value.input.payload.as_ref(), &[0xef]);
    assert_eq!(std::ptr::from_ref(refused.value.metadata.0.as_ref()), owner);
    assert!(!receiver.is_pending());

    let good = packet(&pool, SourceId(1), b"cue");
    let owner = std::ptr::from_ref(good.metadata.0.as_ref());
    receiver.provide(good).unwrap();
    receiver.finish_input();
    let Status::Ready(PacketOutcome::Cue { cue, metadata }) =
        receiver.poll(&mut WorkBudget::new(100), &cancel).unwrap()
    else {
        panic!("decoded text input");
    };
    assert_eq!(cue.start, Some(Time::new(1, 90_000).unwrap()));
    assert_eq!(cue.decoded_utf8.as_ref().unwrap().as_ref(), b"cue");
    assert_eq!(std::ptr::from_ref(metadata.0.as_ref()), owner);
    assert!(matches!(
        receiver.poll(&mut WorkBudget::new(100), &cancel).unwrap(),
        Status::End
    ));
}

#[test]
fn caption_input_keeps_its_source_bytes_when_storage_is_refused() {
    use triergon_subtitles::compat::cc::VideoInput;

    let pool = Budget::new(1 << 20).unwrap();
    let foreign = Budget::new(1 << 20).unwrap();
    let input = VideoInput {
        data: Bytes::copy_from_slice(&pool, &[1, 2, 3]).unwrap(),
        pts: Some(5),
        dts: None,
        duration: Some(2),
    };
    assert_eq!(input.check_storage(&foreign, 3), Err(Error::ForeignPool));
    assert_eq!(
        input.check_storage(&pool, 2),
        Err(Error::Limit {
            requested: 3,
            maximum: 2
        })
    );
    input.check_storage(&pool, 3).unwrap();
    let packet = input.as_packet();
    assert_eq!(packet.data.as_ptr(), input.data.as_ref().as_ptr());
    assert_eq!(
        (packet.pts, packet.dts, packet.duration),
        (Some(5), None, Some(2))
    );
}
