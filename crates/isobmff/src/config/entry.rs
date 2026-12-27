//! Identification of a track's first sample entry for the neutral track view.
use super::{ConfigurationLimits, ObjectTypeScan, colour::EntryColour, dts_entry_children};
use crate::{
    BuildStatus, Limits, Next,
    boxes::BoxChildren,
    movie::{EntryLayout, SampleDescription},
};
use triergon_core::container::{CodecId, ColourDescription};
use triergon_core::{Bytes, Result, WorkBudget};

/// The codec of a sample entry: the one mapping from a track's `hdlr` handler and the
/// entry code, as [`Track`](crate::Track) reports it. `raw ` needs the
/// handler, and `mp4a` and `mp4s` need their stated object type (ISO/IEC 14496-1
/// objectTypeIndication; 0xDD is a private value read as Vorbis, 0xE0
/// one read as VobSub): without one they stay [`CodecId::Other`].
pub fn codec_id(handler: &[u8; 4], format: &[u8; 4], object_type: Option<u8>) -> CodecId {
    match (handler, format) {
        (b"vide", b"avc1" | b"avc3") => CodecId::H264,
        (b"vide", b"hvc1" | b"hev1" | b"dvh1" | b"dvhe") => CodecId::Hevc,
        (b"vide", b"av01" | b"dav1") => CodecId::Av1,
        (b"vide", b"vp09") => CodecId::Vp9,
        (b"vide", b"raw ") => CodecId::RawVideo,
        (b"soun", b"mp4a") => match object_type {
            Some(0x40) => CodecId::Aac,
            // MPEG-2 audio (ISO/IEC 13818-3) and MPEG-1 audio (ISO/IEC 11172-3).
            Some(0x69 | 0x6b) => CodecId::MpegAudio,
            Some(0xa9 | 0xaa) => CodecId::Dts,
            Some(0xdd) => CodecId::Vorbis,
            _ => CodecId::Other,
        },
        (b"soun", b"ac-3") => CodecId::Ac3,
        (b"soun", b"ec-3") => CodecId::Eac3,
        (b"soun", b"dtsc" | b"dtsh" | b"dtsl") => CodecId::Dts,
        (b"soun", b"Opus") => CodecId::Opus,
        (b"soun", b"fLaC") => CodecId::Flac,
        (b"soun", b".mp3") => CodecId::MpegAudio,
        (b"soun", b"raw " | b"twos") => CodecId::Pcm,
        (b"sbtl" | b"text" | b"subt", b"tx3g") => CodecId::Tx3g,
        (b"subp", b"mp4s") => match object_type {
            Some(0xe0) => CodecId::VobSub,
            _ => CodecId::Other,
        },
        _ => CodecId::Other,
    }
}

/// The sample entry child holding a codec's configuration record.
fn configuration_box(codec: CodecId) -> Option<[u8; 4]> {
    Some(match codec {
        CodecId::H264 => *b"avcC",
        CodecId::Hevc => *b"hvcC",
        CodecId::Av1 => *b"av1C",
        CodecId::Vp9 => *b"vpcC",
        CodecId::Ac3 => *b"dac3",
        CodecId::Eac3 => *b"dec3",
        CodecId::Dts => *b"ddts",
        CodecId::Opus => *b"dOps",
        CodecId::Flac => *b"dfLa",
        _ => return None,
    })
}

#[derive(Debug)]
enum Configuration {
    Record(Bytes),
    /// The codec's record is absent or could not be read.
    Absent,
    /// The entry's layout is not known, so the whole entry payload stands in.
    Entry,
}

// One scan runs per track during opening, so its size does not matter.
#[expect(
    clippy::large_enum_variant,
    reason = "Keep the descriptor walk inline without allocating per sample entry"
)]
#[derive(Debug)]
enum EntryScan {
    ObjectType(ObjectTypeScan),
    /// The entry's children, with the configuration record sought among them if the
    /// codec has one.
    Children(BoxChildren, Option<[u8; 4]>),
}

/// Resolves a sample entry's codec and decoder configuration for [`crate::Track`].
/// Poll until [`BuildStatus::Ready`]. If a configuration cannot be read, the result
/// uses the codec and configuration implied by the entry code alone.
#[derive(Debug)]
pub struct EntryConfiguration {
    handler: [u8; 4],
    format: [u8; 4],
    scan: Option<EntryScan>,
    object_type: Option<u8>,
    configuration: Configuration,
    colour: EntryColour,
}
impl EntryConfiguration {
    /// Starts identifying `entry` under the track's `hdlr` code. `limits` bounds
    /// the `esds` read and supplies the child-box cap.
    pub fn new(
        handler: [u8; 4],
        entry: &SampleDescription,
        limits: ConfigurationLimits,
        format: Limits,
    ) -> Self {
        let (scan, configuration) = entry_scan(handler, entry, limits, format);
        Self {
            handler,
            format: entry.format,
            scan,
            object_type: None,
            configuration,
            colour: EntryColour::default(),
        }
    }
    /// Reads the entry; `Yield` when the work is spent. Fails only where the record's
    /// bytes cannot be shared.
    pub fn poll(&mut self, work: &mut WorkBudget) -> Result<BuildStatus> {
        while self.scan.is_some() {
            if self.step(work)? {
                return Ok(BuildStatus::Yield);
            }
        }
        Ok(BuildStatus::Ready)
    }
    /// The colour a `vide` entry of any format states in `colr`, `mdcv` and `clli`;
    /// `None` without those boxes. A malformed one of them states nothing.
    pub fn colour(&self) -> Option<ColourDescription> {
        self.colour.description()
    }
    pub(crate) fn object_type(&self) -> Option<u8> {
        self.object_type
    }
    /// The entry's codec: [`codec_id`] with the object type found.
    pub fn codec(&self) -> CodecId {
        codec_id(&self.handler, &self.format, self.object_type)
    }
    /// Configuration record payload (AudioSpecificConfig for AAC), or an empty
    /// slice when a known record is absent.
    /// Pass the same `entry` as at construction. Its payload is the fallback
    /// for an unrecognized entry.
    pub fn bytes<'a>(&'a self, entry: &'a SampleDescription) -> &'a [u8] {
        match &self.configuration {
            Configuration::Record(bytes) => bytes.as_ref(),
            Configuration::Absent => &[],
            Configuration::Entry => entry.raw().payload(),
        }
    }
}

/// What identifying a track's first entry still has to read, and what its
/// configuration is if that reading finds nothing.
fn entry_scan(
    handler: [u8; 4],
    entry: &SampleDescription,
    limits: ConfigurationLimits,
    format: Limits,
) -> (Option<EntryScan>, Configuration) {
    if matches!(
        (&handler, &entry.format),
        (b"soun", b"mp4a") | (b"subp", b"mp4s")
    ) {
        let scan = ObjectTypeScan::new(entry, limits).ok();
        return (scan.map(EntryScan::ObjectType), Configuration::Entry);
    }
    let codec = codec_id(&handler, &entry.format, None);
    let record = configuration_box(codec);
    if record.is_none() && handler != *b"vide" {
        return (None, Configuration::Entry);
    }
    let child_limits = Limits {
        max_boxes: limits.max_child_boxes,
        ..format
    };
    let children = match codec {
        CodecId::Dts => dts_entry_children(entry, child_limits),
        CodecId::Ac3 | CodecId::Eac3 | CodecId::Opus | CodecId::Flac => {
            entry.extensions(EntryLayout::AudioV0, child_limits)
        }
        _ => entry.extensions(EntryLayout::Visual, child_limits),
    };
    (
        children
            .ok()
            .map(|children| EntryScan::Children(children, record)),
        if record.is_some() {
            Configuration::Absent
        } else {
            Configuration::Entry
        },
    )
}

impl EntryConfiguration {
    fn step(&mut self, work: &mut WorkBudget) -> Result<bool> {
        let active = &mut self.scan;
        match active.as_mut() {
            Some(EntryScan::ObjectType(scan)) => {
                let found = match scan.poll(work) {
                    Ok(None) => return Ok(true),
                    Ok(Some(found)) => Some(found),
                    Err(_) => None,
                };
                if let Some((object_type, specific)) = found {
                    self.object_type = Some(object_type);
                    if codec_id(&self.handler, &self.format, Some(object_type)) != CodecId::Other {
                        self.configuration =
                            specific.map_or(Configuration::Absent, Configuration::Record);
                    }
                }
                *active = None;
            }
            Some(EntryScan::Children(children, record)) => match children.poll(work) {
                Ok(Next::Yield) => return Ok(true),
                Ok(Next::Item(raw)) => {
                    let kind = raw.header().kind;
                    let visual = self.handler == *b"vide";
                    if *record == Some(kind) {
                        let start = usize::from(raw.header().header_size);
                        let bytes = raw.bytes().slice(start..raw.bytes().len())?;
                        self.configuration = Configuration::Record(bytes);
                        // Only a visual entry has more to read: its colour boxes.
                        *record = None;
                        if !visual {
                            *active = None;
                        }
                    } else if visual {
                        self.colour.read(kind, raw.payload());
                    }
                }
                Ok(Next::End) | Err(_) => *active = None,
            },
            None => {}
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use triergon_core::container::{ColourRange, ContentLight, Origin, Sourced};

    #[test]
    fn every_recognised_entry_has_one_name() {
        for (handler, format, object_type, id) in [
            (b"vide", b"avc1", None, CodecId::H264),
            (b"vide", b"avc3", None, CodecId::H264),
            (b"vide", b"hvc1", None, CodecId::Hevc),
            (b"vide", b"hev1", None, CodecId::Hevc),
            (b"vide", b"dvh1", None, CodecId::Hevc),
            (b"vide", b"dvhe", None, CodecId::Hevc),
            (b"vide", b"av01", None, CodecId::Av1),
            (b"vide", b"dav1", None, CodecId::Av1),
            (b"vide", b"vp09", None, CodecId::Vp9),
            (b"vide", b"raw ", None, CodecId::RawVideo),
            (b"soun", b"mp4a", Some(0x40), CodecId::Aac),
            (b"soun", b"mp4a", Some(0x69), CodecId::MpegAudio),
            (b"soun", b"mp4a", Some(0x6b), CodecId::MpegAudio),
            (b"soun", b"mp4a", Some(0xdd), CodecId::Vorbis),
            (b"soun", b".mp3", None, CodecId::MpegAudio),
            (b"soun", b"fLaC", None, CodecId::Flac),
            (b"soun", b"mp4a", Some(0xa9), CodecId::Dts),
            (b"soun", b"mp4a", Some(0xaa), CodecId::Dts),
            (b"soun", b"ac-3", None, CodecId::Ac3),
            (b"soun", b"ec-3", None, CodecId::Eac3),
            (b"soun", b"dtsc", None, CodecId::Dts),
            (b"soun", b"dtsh", None, CodecId::Dts),
            (b"soun", b"dtsl", None, CodecId::Dts),
            (b"soun", b"Opus", None, CodecId::Opus),
            (b"soun", b"raw ", None, CodecId::Pcm),
            (b"soun", b"twos", None, CodecId::Pcm),
            (b"sbtl", b"tx3g", None, CodecId::Tx3g),
            (b"text", b"tx3g", None, CodecId::Tx3g),
            (b"subt", b"tx3g", None, CodecId::Tx3g),
            (b"subp", b"mp4s", Some(0xe0), CodecId::VobSub),
        ] {
            assert_eq!(codec_id(handler, format, object_type), id);
        }
    }

    #[test]
    fn an_unrecognised_entry_is_reported_with_its_own_code() {
        for (handler, format, object_type) in [
            (b"vide", b"xyz1", None),
            (b"soun", b"mp4a", None),
            (b"soun", b"mp4a", Some(0x6a)),
            (b"soun", b"mp4a", Some(0xac)),
            (b"soun", b"flac", None),
            (b"vide", b"fLaC", None),
            (b"soun", b"dtse", None),
            (b"soun", b"dtsx", None),
            (b"vide", b"Opus", None),
            (b"vide", b"mp4a", Some(0x40)),
            (b"soun", b"avc1", None),
            (b"meta", b"tx3g", None),
            (b"subp", b"mp4s", None),
            (b"subp", b"mp4s", Some(0x40)),
        ] {
            assert_eq!(codec_id(handler, format, object_type), CodecId::Other);
        }
    }

    fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut bytes = u32::try_from(body.len() + 8)
            .unwrap()
            .to_be_bytes()
            .to_vec();
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(body);
        bytes
    }

    /// A `vide` entry `format` with `children` after its 78 fixed bytes, identified.
    fn visual(format: &[u8; 4], children: &[u8]) -> (EntryConfiguration, SampleDescription) {
        let mut body = vec![0; 78];
        body[7] = 1;
        body.extend_from_slice(children);
        let pool = triergon_core::Budget::new(4096).unwrap();
        let bytes = Bytes::copy_from_slice(&pool, &atom(format, &body)).unwrap();
        let raw = crate::boxes::BoxView::new(bytes, 0).unwrap();
        let entry = SampleDescription::parse(raw, 1).unwrap();
        let mut found = EntryConfiguration::new(
            *b"vide",
            &entry,
            ConfigurationLimits::default(),
            Limits::default(),
        );
        while found.poll(&mut WorkBudget::new(1)).unwrap() != BuildStatus::Ready {}
        (found, entry)
    }

    const NCLX: [u8; 11] = [b'n', b'c', b'l', b'x', 0, 9, 0, 16, 0, 9, 0x80];

    fn mdcv() -> Vec<u8> {
        // Green, blue, red, white; then 1000 and 0.005 cd/m².
        let xy: [u16; 8] = [8500, 39850, 6550, 2300, 35400, 14600, 15635, 16450];
        let mut body: Vec<u8> = xy.iter().flat_map(|v| v.to_be_bytes()).collect();
        body.extend_from_slice(&10_000_000_u32.to_be_bytes());
        body.extend_from_slice(&50_u32.to_be_bytes());
        body
    }

    #[test]
    fn nclx_states_the_codes_and_range_after_the_record() {
        let children = [atom(b"avcC", &[1, 2, 3]), atom(b"colr", &NCLX)].concat();
        let (found, entry) = visual(b"avc1", &children);
        assert_eq!(found.bytes(&entry), [1, 2, 3]);
        let colour = found.colour().unwrap();
        let container = |value| Sourced::new(value, Origin::Container);
        assert_eq!(colour.primaries, container(9));
        assert_eq!(colour.transfer, container(16));
        assert_eq!(colour.matrix, container(9));
        assert_eq!(
            colour.range,
            Sourced::new(ColourRange::Full, Origin::Container)
        );
        assert_eq!((colour.mastering, colour.content_light), (None, None));
    }

    #[test]
    fn an_entry_of_an_unknown_format_reports_its_colour() {
        let mut nclc = NCLX[..10].to_vec();
        nclc[..4].copy_from_slice(b"nclc");
        let (found, entry) = visual(b"apcn", &atom(b"colr", &nclc));
        assert_eq!(found.codec(), CodecId::Other);
        assert_eq!(found.bytes(&entry), entry.raw().payload());
        let colour = found.colour().unwrap();
        assert_eq!(colour.matrix, Sourced::new(9, Origin::Container));
        assert_eq!(
            colour.range,
            Sourced::new(ColourRange::Unspecified, Origin::Container)
        );
    }

    #[test]
    fn mdcv_and_clli_fill_the_static_hdr_fields() {
        let children = [atom(b"mdcv", &mdcv()), atom(b"clli", &[3, 232, 1, 144])].concat();
        let (found, _) = visual(b"hvc1", &children);
        let colour = found.colour().unwrap();
        assert_eq!(
            colour.primaries,
            Sourced::new(2, Origin::SpecificationDefault)
        );
        let mastering = colour.mastering.unwrap();
        assert_eq!(
            mastering.primaries,
            [[0.708, 0.292], [0.17, 0.797], [0.131, 0.046]]
        );
        assert_eq!(mastering.white_point, [0.3127, 0.329]);
        assert_eq!(
            (mastering.luminance_max, mastering.luminance_min),
            (1000.0, 0.005)
        );
        assert_eq!(
            colour.content_light,
            Some(ContentLight {
                max_cll: 1000,
                max_fall: 400
            })
        );
    }

    #[test]
    fn a_malformed_colour_box_states_nothing_and_keeps_the_entry() {
        let children = [
            atom(b"hvcC", &[7]),
            atom(b"colr", &NCLX[..9]),
            atom(b"mdcv", &mdcv()[..23]),
            atom(b"clli", &[0, 1, 2]),
        ]
        .concat();
        let (found, entry) = visual(b"hvc1", &children);
        assert_eq!(found.codec(), CodecId::Hevc);
        assert_eq!(found.bytes(&entry), [7]);
        assert_eq!(found.colour(), None);
        // A child that overruns the entry ends the walk with what came before it.
        let mut cut = [atom(b"colr", &NCLX), atom(b"clli", &[0, 1, 0, 1])].concat();
        cut[22] = 200;
        let (found, _) = visual(b"hvc1", &cut);
        assert!(found.colour().is_some_and(|c| c.content_light.is_none()));
    }
}
