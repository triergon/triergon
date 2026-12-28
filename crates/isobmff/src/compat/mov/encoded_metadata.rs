//! Track metadata of an encoded stream as FFmpeg's MOV demuxer reads it: the `mdhd`
//! creation time and language, the `hdlr` name, the fields of a QuickTime sound
//! description version 1 and the `sdtp` dependency byte. Each value keeps the source
//! box or word it was read from beside the demuxer's reading.
use crate::{
    boxes::BoxView,
    fields,
    movie::{HandlerName, TrackHeader},
    quicktime::SoundV1Source,
};
use triergon_core::{Bytes, Error, Result};

/// Which description of a track to admit, under which major brand and limits.
#[derive(Clone, Copy, Debug)]
pub struct EncodedSelection {
    /// The file's `ftyp` major brand; `None` is `Error::Unsupported`.
    pub major_brand: Option<[u8; 4]>,
    /// 1-based index of the `stsd` entry.
    pub description: u32,
    /// Bounds on the entry's child boxes, descriptors and configuration size.
    pub limits: crate::config::ConfigurationLimits,
}
/// The `mdhd` creation time and the `creation_time` tag FFmpeg's MOV demuxer derives
/// from it in the metadata view.
#[derive(Clone, Debug)]
pub struct EncodedCreationSource {
    raw: BoxView,
    source_seconds: u64,
    demux: Option<[u8; 27]>,
}
impl EncodedCreationSource {
    /// Reads the creation time of `header`'s `mdhd` box. `Error::Unsupported` for
    /// nonzero flags, a version above 1 or a year past 9999.
    pub fn from_source(header: &TrackHeader) -> Result<Self> {
        let raw = header.raw_mdhd.clone();
        if raw.header().kind != *b"mdhd" {
            return Err(Error::Invalid("creation source is not mdhd"));
        }
        let (version, flags) = fields::full(raw.payload())?;
        if flags != 0 {
            return Err(Error::Unsupported("encoded creation header flags"));
        }
        let seconds = match version {
            0 => u64::from(fields::u32_at(raw.payload(), 4)?),
            1 => fields::u64_at(raw.payload(), 4)?,
            _ => return Err(Error::Unsupported("encoded creation header version")),
        };
        const EPOCH: i128 = 2_082_844_800;
        let demux = if seconds == 0 || (version == 1 && seconds > i64::MAX as u64) {
            None
        } else {
            // Version 0 also admits early times expressed in the Unix epoch.
            let legacy = version == 0 && i128::from(seconds) < EPOCH;
            let unix = if legacy {
                i128::from(seconds)
            } else {
                i128::from(seconds) - EPOCH
            };
            let micros = unix.checked_mul(1_000_000).ok_or(Error::Overflow)?;
            if i64::try_from(micros).is_err() {
                None
            } else {
                let represented = u64::try_from(unix + EPOCH).map_err(|_| Error::Overflow)?;
                Some(calendar(represented)?)
            }
        };
        Ok(Self {
            raw,
            source_seconds: seconds,
            demux,
        })
    }
    /// The `mdhd` box.
    pub fn raw(&self) -> &BoxView {
        &self.raw
    }
    /// The creation time as stored, nominally in seconds since 1904-01-01 UTC.
    pub fn source_seconds(&self) -> u64 {
        self.source_seconds
    }
    /// The tag text, `YYYY-MM-DDTHH:MM:SS.000000Z` in UTC; `None` when there is no tag.
    pub fn demux(&self) -> Option<&[u8; 27]> {
        self.demux.as_ref()
    }
}

/// `seconds` since 1904-01-01 UTC as `YYYY-MM-DDTHH:MM:SS.000000Z`.
fn calendar(seconds: u64) -> Result<[u8; 27]> {
    let days = seconds / 86400;
    let prior = |year: u64| {
        let y = year - 1;
        365 * y + y / 4 - y / 100 + y / 400
    };
    let origin = prior(1904);
    if days >= prior(10000) - origin {
        return Err(Error::Unsupported(
            "encoded creation four-digit year profile",
        ));
    }
    let (mut lo, mut hi) = (1904, 10000u64);
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if prior(mid) - origin <= days {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let year = lo;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let months = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut left = days - (prior(year) - origin);
    let mut month = 1;
    for n in months {
        if left < n {
            break;
        }
        left -= n;
        month += 1;
    }
    let mut out = *b"0000-00-00T00:00:00.000000Z";
    let mut digits = |at: usize, width: usize, mut value: u64| {
        for i in (at..at + width).rev() {
            out[i] = b'0' + (value % 10) as u8;
            value /= 10;
        }
    };
    digits(0, 4, year);
    digits(5, 2, month);
    digits(8, 2, left + 1);
    digits(11, 2, (seconds % 86400) / 3600);
    digits(14, 2, (seconds % 3600) / 60);
    digits(17, 2, seconds % 60);
    Ok(out)
}

/// How the `mdhd` language word was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanguageCause {
    /// Three packed ISO 639-2/T letters.
    IsoPacked,
    /// Zero, the QuickTime code for English: reported as `eng`.
    QuickTimeEnglishZero,
    /// `0x7fff`, QuickTime's unspecified language: reported as `und`. Range playback of
    /// `qt  ` files only.
    QuickTimeUnspecified,
}
/// The `mdhd` language word and how FFmpeg's MOV demuxer reads it. The code it
/// reports is the stream view's `language`.
#[derive(Clone, Copy, Debug)]
pub struct LanguageSource {
    /// The word as stored: a pad bit and three 5-bit letters, or a QuickTime code.
    pub raw_word: u16,
    pub(crate) demux: [u8; 3],
    /// How the word was read.
    pub cause: LanguageCause,
}
pub(crate) fn language(header: &TrackHeader, allow_unspecified: bool) -> Result<LanguageSource> {
    let b = header.raw_mdhd.payload();
    let (_, flags) = fields::full(b)?;
    if flags != 0 {
        return Err(Error::Unsupported("encoded language header flags"));
    }
    let word = header.language_word("encoded language header version")?;
    if word == 0 {
        return Ok(LanguageSource {
            raw_word: word,
            demux: *b"eng",
            cause: LanguageCause::QuickTimeEnglishZero,
        });
    }
    if word == 0x7fff && allow_unspecified {
        return Ok(LanguageSource {
            raw_word: word,
            demux: *b"und",
            cause: LanguageCause::QuickTimeUnspecified,
        });
    }
    let demux = crate::movie::packed_language(word).ok_or(Error::Unsupported(
        "encoded unadmitted legacy language code",
    ))?;
    Ok(LanguageSource {
        raw_word: word,
        demux,
        cause: LanguageCause::IsoPacked,
    })
}

/// The `hdlr` name as FFmpeg's MOV demuxer reads it.
#[derive(Clone, Debug)]
pub struct HandlerSource {
    raw: BoxView,
    /// The name bytes, without the terminator or the Pascal length byte; `None` when
    /// the name is empty.
    pub demux: Option<Bytes>,
    /// Whether the name is a Pascal string, as in a QuickTime `mhlr` handler of a `qt  `
    /// file, rather than NUL-terminated.
    pub source_pascal: bool,
}
pub(crate) fn handler(header: &TrackHeader, major: Option<[u8; 4]>) -> Result<HandlerSource> {
    let raw = header.raw_hdlr.clone();
    let b = raw.payload();
    fields::full_zero(b)?;
    let component = fields::fourcc(b, 4)?;
    if fields::slice(b, 12, 12)? != [0; 12] {
        return Err(Error::Unsupported("encoded handler manufacturer/flags"));
    }
    let (layout, extent, pascal) = if component == [0; 4] {
        (HandlerName::Nul, "encoded unterminated handler", false)
    } else if component == *b"mhlr" && major == Some(*b"qt  ") {
        (HandlerName::Pascal, "encoded Pascal handler extent", true)
    } else {
        return Err(Error::Unsupported("encoded legacy handler namespace"));
    };
    let name = header.handler_name(layout, extent, "encoded handler text character set")?;
    let demux = (!name.is_empty()).then_some(name);
    Ok(HandlerSource {
        raw,
        demux,
        source_pascal: pascal,
    })
}
impl HandlerSource {
    /// The `hdlr` box.
    pub fn raw(&self) -> &BoxView {
        &self.raw
    }
}

/// The track metadata an [`EncodedStream`](crate::compat::mov::encoded::EncodedStream)
/// was derived from, for streams admitted by the metadata, context and range playback
/// views. Each part keeps the source box or word it was read from.
#[derive(Clone, Debug)]
pub struct EncodedSource {
    /// The `mdhd` language.
    pub language: LanguageSource,
    /// The `hdlr` name.
    pub handler: HandlerSource,
    /// The QuickTime sound description version 1 fields of an AAC entry; `None`
    /// otherwise.
    pub sound: Option<SoundV1Source>,
    /// The entry's `wave` box, when its configuration is read from one.
    pub wave: Option<BoxView>,
}
