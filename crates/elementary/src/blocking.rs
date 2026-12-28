//! A blocking adapter over [`std::io`] sources.
use crate::reader::{Format, Reader};
use crate::stream::{Limits, Packet, ReaderEvent, Track};
use std::io::{Read, Seek};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::blocking::{Blocking, SINGLE_SOURCE, seekable_capabilities};
use triergon_core::container::{ContainerReader, Event, SeekReceipt, SeekRequest};
use triergon_core::{Budget, Error, Result, SourceCapabilities};

/// Bytes the reader requests per window.
const WINDOW: usize = 64 * 1024;

/// Drives a [`Reader`] from a blocking byte source.
#[derive(Debug)]
pub struct BlockingReader<F: Format, S> {
    driver: Blocking<Reader<F>, S>,
    // The latest track announcement encountered during a seek.
    pending: Option<ReaderEvent>,
}

impl<F: Format, S: Read + Seek> BlockingReader<F, S> {
    /// Open a seekable source with a pool of [`Limits::live_storage_bytes`].
    pub fn open_seekable(source: S, limits: Limits) -> Result<Self> {
        let pool = Budget::new(limits.live_storage_bytes)?;
        Self::open_seekable_in(source, limits, &pool)
    }

    /// [`BlockingReader::open_seekable`] charging a caller's pool.
    pub fn open_seekable_in(mut source: S, limits: Limits, pool: &Budget) -> Result<Self> {
        let capabilities = seekable_capabilities(&mut source)?;
        let reader = Reader::new(pool, SINGLE_SOURCE, capabilities, limits, WINDOW)?;
        Ok(BlockingReader {
            driver: Blocking::seekable(reader, source, pool),
            pending: None,
        })
    }
}

impl<F: Format, S: Read> BlockingReader<F, S> {
    /// Open a sequential source with a pool of [`Limits::live_storage_bytes`].
    pub fn open(source: S, limits: Limits) -> Result<Self> {
        let pool = Budget::new(limits.live_storage_bytes)?;
        Self::open_in(source, limits, &pool)
    }

    /// [`BlockingReader::open`] charging a caller's pool.
    pub fn open_in(source: S, limits: Limits, pool: &Budget) -> Result<Self> {
        let capabilities = SourceCapabilities {
            length: None,
            random_access: false,
        };
        let reader = Reader::new(pool, SINGLE_SOURCE, capabilities, limits, WINDOW)?;
        Ok(BlockingReader {
            driver: Blocking::sequential(reader, source, pool),
            pending: None,
        })
    }

    /// The audio track once the first frame is known.
    pub fn tracks(&self) -> &[Track] {
        self.reader().stream().map_or(&[], std::slice::from_ref)
    }

    /// The underlying reader, for its track, tags and format facts.
    pub fn reader(&self) -> &Reader<F> {
        self.driver.reader()
    }

    /// The next event, `None` at the end of the stream. Cancellation is checked
    /// when the pending announcement has been delivered.
    pub fn next_event(
        &mut self,
        cancel: &AtomicBool,
    ) -> Result<Option<Event<Packet, ReaderEvent>>> {
        match self.pending.take() {
            Some(event) => Ok(Some(Event::Other(event))),
            None => self.driver.next_event_or_cancel(cancel),
        }
    }

    /// The next packet, passing other events by; `None` at the end of the stream.
    pub fn next_packet(&mut self, cancel: &AtomicBool) -> Result<Option<Packet>> {
        while let Some(event) = self.next_event(cancel)? {
            if let Event::Packet(packet) = event {
                return Ok(Some(packet));
            }
        }
        Ok(None)
    }

    /// Read until the track is known.
    fn open_track(&mut self, cancel: &AtomicBool) -> Result<()> {
        if self.reader().has_opened() {
            return Ok(());
        }
        match self.driver.next_event_or_cancel(cancel)? {
            Some(Event::Other(event)) => {
                self.pending = Some(event);
                Ok(())
            }
            None => Err(Error::Invalid("no frame in the source")),
            Some(_) => Err(Error::Internal("event before the stream is open")),
        }
    }

    /// Seek and return the receipt; packets from the landing point follow.
    /// The latest track announcement stays available through [`Self::next_event`].
    /// A sequential source returns [`Error::Unsupported`]; an end before the receipt
    /// returns [`Error::Truncated`].
    pub fn seek(&mut self, request: SeekRequest, cancel: &AtomicBool) -> Result<SeekReceipt> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if !self.reader().capabilities().random_access {
            return Err(Error::Unsupported("seeking a sequential source"));
        }
        self.open_track(cancel)?;
        self.driver.begin_seek(request)?;
        loop {
            match self.driver.next_event_or_cancel(cancel)? {
                Some(Event::Seek(receipt)) => return Ok(receipt),
                Some(Event::Other(event)) => self.pending = Some(event),
                Some(Event::Packet(_)) => {
                    return Err(Error::Internal("packet before seek receipt"));
                }
                None => return Err(Error::Truncated),
            }
        }
    }
}
