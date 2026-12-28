use std::sync::Arc;

use triergon_core::Budget;

use triergon_pixel::{
    ColourDescription, Frame, FramePool, FrameRef, Picture, PictureInfo, Row, SampleAspectRatio,
    SharedFrame,
};

fn cropped(frame: FrameRef, depth: u8) -> Picture {
    Picture::from_frame(
        frame,
        [2, 2, 2, 2],
        PictureInfo {
            bit_depth: depth,
            pts: Some(-3),
            sar: Some(SampleAspectRatio::SQUARE),
            colour: ColourDescription::default(),
            field_coded: false,
        },
        0,
    )
    .unwrap()
}

#[test]
fn packed_byte_planes_keep_the_charge_and_return_after_the_last_plane_drops() {
    let budget = Budget::new(4096).unwrap();
    let idle = budget.used();
    let mut frame = Frame::packed(&budget, 4, 4, [0u8, 128, 128]).unwrap();
    frame.planes[0].data[10] = 23;
    let origin = frame.planes[0].data.as_ptr();
    let pool = Arc::new(FramePool::default());
    let frame = SharedFrame::new(frame, &pool);
    let picture = cropped(FrameRef::U8(frame.clone()), 8);
    assert_eq!(picture.view().planes[0].sample(0, 0), 23);
    assert!(matches!(picture.planes[0].row(0), Row::U8([23, 0])));
    let plane = picture.planes[1].clone();
    drop(picture);
    drop(frame);
    assert!(pool.take::<u8>(4, 4).is_none());
    assert_eq!(budget.used() - idle, 24);
    drop(plane);
    let spare = pool.take::<u8>(4, 4).unwrap();
    assert_eq!(spare.planes[0].data.as_ptr(), origin);
    drop(spare);
    assert_eq!(budget.used(), idle);
}

#[test]
fn cropping_checks_the_backing_samples() {
    let budget = Budget::new(4096).unwrap();
    let mut frame = Frame::packed(&budget, 4, 4, [0u8, 128, 128]).unwrap();
    frame.planes[0].data.truncate(15);
    let pool = Arc::new(FramePool::default());
    let frame = FrameRef::U8(SharedFrame::new(frame, &pool));
    let info = PictureInfo {
        bit_depth: 8,
        pts: None,
        sar: None,
        colour: ColourDescription::default(),
        field_coded: false,
    };
    assert!(Picture::from_frame(frame.clone(), [2, 2, 2, 2], info, 0).is_none());
    let picture = Picture::from_frame(frame, [0, 0, 2, 2], info, 0).unwrap();
    assert!(matches!(picture.planes[0].row(1), Row::U8([0, 0])));
}

#[test]
fn odd_luma_extents_keep_the_last_chroma_row_and_column() {
    let budget = Budget::new(4096).unwrap();
    let pool = Arc::new(FramePool::default());
    let info = PictureInfo {
        bit_depth: 8,
        pts: None,
        sar: None,
        colour: ColourDescription::default(),
        field_coded: false,
    };
    for frame in [
        Frame::packed(&budget, 3, 3, [128u8; 3]).unwrap(),
        Frame::try_new(&budget, 3, 3, 128u8).unwrap(),
    ] {
        let frame = FrameRef::U8(SharedFrame::new(frame, &pool));
        let picture = Picture::from_frame(frame, [0, 0, 3, 3], info, 0).unwrap();
        assert!(matches!(picture.planes[1].row(1), Row::U8([128, 128])));
        assert_eq!(picture.view().planes[1].sample(1, 1), 128);
    }
}

#[test]
fn padded_word_planes_survive_a_dropped_pool() {
    let budget = Budget::new(4096).unwrap();
    let idle = budget.used();
    let pool = Arc::new(FramePool::default());
    let frame = Frame::try_new(&budget, 4, 4, 513u16).unwrap();
    let frame = SharedFrame::new(frame, &pool);
    let picture = cropped(FrameRef::U16(frame.clone()), 10);
    drop(frame);
    assert!(pool.take::<u16>(4, 4).is_none());
    drop(picture);
    let spare = pool.take::<u16>(4, 4).unwrap();
    let frame = SharedFrame::new(spare, &pool);
    let picture = cropped(FrameRef::U16(frame), 10);
    drop(pool);
    assert!(matches!(picture.planes[0].row(0), Row::U16([513, 513])));
    assert_eq!(picture.view().planes[0].sample(1, 1), 513);
    let mut raw = vec![9];
    picture.planes[0].write_raw(&mut raw);
    assert_eq!(raw, [9, 1, 2, 1, 2, 1, 2, 1, 2]);
    assert_eq!(budget.used() - idle, 512);
    drop(picture);
    assert_eq!(budget.used(), idle);
}
