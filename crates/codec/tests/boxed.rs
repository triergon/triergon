//! A boxed decoder forwards every call, the provided ones included, and converts only
//! its refusals.
use std::sync::{Arc, Mutex};
use triergon_codec::{
    AudioDecoder, AudioFrame, Concealment, Decoded, DownmixLevels, DynAudioDecoder,
    DynVideoDecoder, Error, PictureView, VideoDecoder,
};

struct Refusal;

impl From<Refusal> for Error {
    fn from(Refusal: Refusal) -> Error {
        Error::Invalid("empty access unit")
    }
}

/// One sample per byte of each access unit, a start delay, and samples held back.
struct Holding;

impl AudioDecoder for Holding {
    type Error = Refusal;

    fn decode(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<Decoded, Refusal> {
        if au.is_empty() {
            return Err(Refusal);
        }
        out.samples_per_channel = au.len();
        Ok(Decoded {
            downmix: Some(DownmixLevels::default()),
            concealment: Concealment::DATA_MISSING,
        })
    }
    fn delay(&self) -> usize {
        312
    }
    fn flush(&mut self, out: &mut AudioFrame) -> Result<(), Refusal> {
        out.samples_per_channel = 24;
        Ok(())
    }
    fn reset(&mut self) {}
}

#[test]
fn a_boxed_audio_decoder_forwards_every_call_and_converts_refusals() {
    let mut decoder: Box<DynAudioDecoder> = Holding.boxed();
    let mut frame = AudioFrame::default();
    assert_eq!(decoder.delay(), 312);
    assert_eq!(
        decoder.decode(&[1, 2], &mut frame),
        Ok(Decoded {
            downmix: Some(DownmixLevels::default()),
            concealment: Concealment::DATA_MISSING,
        })
    );
    assert_eq!(frame.samples_per_channel, 2);
    assert_eq!(
        decoder.decode(&[], &mut frame),
        Err(Error::Invalid("empty access unit"))
    );
    assert_eq!(decoder.flush(&mut frame), Ok(()));
    assert_eq!(frame.samples_per_channel, 24);
}

/// Records each call it receives; it never has a picture.
struct Recording(Arc<Mutex<Vec<&'static str>>>);

impl Recording {
    fn note(&self, call: &'static str) {
        self.0.lock().unwrap().push(call);
    }
}

impl VideoDecoder for Recording {
    type Error = Refusal;

    fn send(&mut self, au: &[u8], pts: Option<i64>) -> Result<(), Refusal> {
        self.note(if pts.is_some() {
            "send with pts"
        } else {
            "send"
        });
        if au.is_empty() { Err(Refusal) } else { Ok(()) }
    }
    fn receive(&mut self) -> Option<PictureView<'_>> {
        self.note("receive");
        None
    }
    fn flush(&mut self) {
        self.note("flush");
    }
    fn reset(&mut self) {
        self.note("reset");
    }
}

#[test]
fn a_boxed_video_decoder_forwards_every_call_and_converts_refusals() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut decoder: Box<DynVideoDecoder> = Recording(Arc::clone(&calls)).boxed();
    assert_eq!(decoder.send(&[1], Some(7)), Ok(()));
    assert_eq!(
        decoder.send(&[], None),
        Err(Error::Invalid("empty access unit"))
    );
    assert!(decoder.receive().is_none());
    decoder.flush();
    decoder.reset();
    assert_eq!(
        *calls.lock().unwrap(),
        ["send with pts", "send", "receive", "flush", "reset"]
    );
}
