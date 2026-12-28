use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::sync::atomic::AtomicBool;
use triergon_core::blocking::Feed;
use triergon_core::{Budget, Error, InputCursor, Step, WorkBudget};

/// A cursor on a seekable source of `length` bytes.
fn cursor(pool: &Budget, length: u64, window: usize) -> InputCursor {
    crate::support::cursor_with_window(pool, Some(length), true, window)
}

/// Reads the whole source through `feed`, one window per request.
fn drain<S: Read + Seek>(input: &mut InputCursor, feed: &mut Feed<S>) -> Vec<u8> {
    let cancel = AtomicBool::new(false);
    let mut out = Vec::new();
    loop {
        let mut byte = [0u8; 256];
        match input
            .read_into(&mut byte, &mut WorkBudget::new(1 << 20), &cancel)
            .unwrap()
        {
            Step::Ready(count) => out.extend_from_slice(&byte[..count]),
            Step::NeedInput(request) => feed.supply(input, request).unwrap(),
            Step::End(_) => return out,
            other => panic!("unexpected step {other:?}"),
        }
    }
}

/// Counts the seeks it is asked for.
struct Counting {
    inner: Cursor<Vec<u8>>,
    seeks: usize,
}
impl Read for Counting {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buffer)
    }
}
impl Seek for Counting {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.seeks += 1;
        self.inner.seek(to)
    }
}

#[test]
fn every_window_size_reads_the_whole_source() {
    let bytes: Vec<u8> = (0..20_000u32).map(|i| (i * 7 + 3) as u8).collect();
    let pool = Budget::new(1 << 20).unwrap();
    // One byte, inline, a small owned window and the largest.
    for window in [1, InputCursor::INLINE_CAPACITY, 4096, 65536] {
        let mut input = cursor(&pool, bytes.len() as u64, window);
        let mut feed = Feed::new(Cursor::new(bytes.clone()), &pool).unwrap();
        assert_eq!(drain(&mut input, &mut feed), bytes, "window {window}");
    }
}

#[test]
fn the_source_is_seeked_only_when_a_request_does_not_continue() {
    let bytes: Vec<u8> = (0..64u8).collect();
    let pool = Budget::new(1 << 20).unwrap();
    let mut input = cursor(&pool, 64, 1);
    let source = Counting {
        inner: Cursor::new(bytes.clone()),
        seeks: 0,
    };
    let mut feed = Feed::new(source, &pool).unwrap();
    let rewinds = feed.source_mut().seeks;
    assert_eq!(drain(&mut input, &mut feed), bytes);
    assert_eq!(feed.source_mut().seeks, rewinds);

    let request = input.request_range(40).unwrap();
    feed.supply(&mut input, request).unwrap();
    assert_eq!(feed.source_mut().seeks, rewinds + 1);
    assert_eq!(input.buffered(), &[40]);
}

#[test]
fn a_failed_read_fails_the_cursor() {
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("transport"))
        }
    }
    impl Seek for Broken {
        fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
            Ok(0)
        }
    }
    let pool = Budget::new(1 << 20).unwrap();
    let mut input = cursor(&pool, 8, 4);
    let mut feed = Feed::new(Broken, &pool).unwrap();
    let request = input.request();
    assert!(matches!(
        feed.supply(&mut input, request),
        Err(Error::Io(io::ErrorKind::Other))
    ));
    assert!(matches!(
        input.read_into(&mut [0], &mut WorkBudget::new(1), &AtomicBool::new(false)),
        Err(Error::Transport)
    ));
}

#[test]
fn a_seek_to_the_wrong_position_fails_before_accepting_bytes() {
    struct Clipped(Cursor<[u8; 8]>);
    impl Read for Clipped {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.0.read(bytes)
        }
    }
    impl Seek for Clipped {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.0.seek(match to {
                SeekFrom::Start(4) => SeekFrom::Start(3),
                to => to,
            })
        }
    }

    let pool = Budget::new(4096).unwrap();
    let mut input = cursor(&pool, 8, 1);
    let mut feed = Feed::new(Clipped(Cursor::new([0, 1, 2, 3, 4, 5, 6, 7])), &pool).unwrap();
    let request = input.request_range(4).unwrap();
    assert_eq!(
        feed.supply(&mut input, request),
        Err(Error::Io(io::ErrorKind::InvalidData))
    );
    assert!(input.buffered().is_empty());
    assert_eq!(input.position(), 4);
}

#[test]
fn a_short_source_ends_the_entity() {
    let pool = Budget::new(1 << 20).unwrap();
    let mut input = cursor(&pool, 3, 2);
    let mut feed = Feed::new(Cursor::new(vec![1, 2, 3]), &pool).unwrap();
    assert_eq!(drain(&mut input, &mut feed), [1, 2, 3]);
}
