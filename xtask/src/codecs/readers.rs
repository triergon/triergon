//! Reader packet comparison, by the rules of `harness/codecs/reader-rules.json` and the
//! reviewed differences of `harness/codecs/reader-differences.json`.
//!
//! For every `reader-*` row of a manifest, `codec-worker packets FORMAT FILE` prints
//! what the container reader emits per packet, and the pinned `ffprobe -show_packets`
//! with the same demuxer forced is the reference. Packets are aligned per stream, the
//! reader's times are projected into FFmpeg's stream time base and every field the
//! rules compare for the format is compared, in each graded view: the reader's own
//! (`native`) and, for Ogg, its FFmpeg-compatible policy (`compat`). A native
//! difference the compat view does not have is reproduced by the policy. Every other
//! difference must equal the reviewed list of its case and view, and each must fall in
//! the scope of exactly one disposition the case lists; otherwise the view fails.
//! Every case is a row, and the run writes its unexplained differences, attributed
//! where a scope matches, to `OUT.differences.json` for review.
//!
//! A seek case (`--seeks`, `harness/codecs/reader-seeks.json`) compares the packets
//! after a seek the same way: `codec-worker seek ogg FILE TRACK SECONDS POLICY` against
//! `ffprobe -read_intervals SECONDS%` of the same file, from the reader's landing to the
//! end. FFmpeg lands on a page start: the packets it delivers before the reader's
//! landing are counted and not compared (see `before_landing`), and the rest are aligned
//! by position and size, packets that differ in both never pairing, so that packets of
//! different chain links do not pair. The reader's own landing is checked as well: a
//! case fails where the receipt lands after the requested time or the sought stream's
//! first packet starts after it (`landing_check`); in a chained file that is the track
//! at the case track's position in the link the reader sought.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::json::{self, Value};
use crate::process::{Stop, run_text};
use crate::{python, sha256};

const RUN_TIMEOUT: Duration = Duration::from_secs(600);
/// Differences kept in a row besides their count, per-field counts and digest.
const SHOWN: usize = 8;
/// Alignment table cells beyond which packets are paired in order.
const ALIGN_CELLS: usize = 40_000_000;
const FIELDS: [&str; 7] = [
    "size",
    "position",
    "pts",
    "dts",
    "duration",
    "trim_start",
    "trim_end",
];
/// Difference kinds besides the packet fields: an unpaired packet, the packet counts of
/// a stream only one side has packets in, the set of streams, how reading ended.
const OTHER: [&str; 4] = ["unmatched", "packets", "streams", "end"];
const RULES: &str = "harness/codecs/reader-rules.json";
const DIFFERENCES: &str = "harness/codecs/reader-differences.json";
pub const SEEKS_SCHEMA: &str = "triergon.codecs.reader-seeks.v1";
/// The lane of seek case rows.
const STREAM_LANE: &str = "reader-ogg-stream";

pub fn base_lane(lane: &str) -> &str {
    lane.strip_suffix("-push")
        .or_else(|| lane.strip_suffix("-seek"))
        .or_else(|| (lane == STREAM_LANE).then_some("reader-ogg"))
        .unwrap_or(lane)
}

const PUSH_LANES: &[(&str, &str)] = &[
    ("reader-ogg", "reader-ogg-push"),
    ("reader-flac", "reader-flac-push"),
    ("reader-mp3", "reader-mp3-push"),
    ("reader-aac", "reader-aac-push"),
    ("reader-ac3", "reader-ac3-push"),
    ("reader-eac3", "reader-eac3-push"),
];
pub const DIFFERENCES_SCHEMA: &str = "triergon.codecs.reader-differences.v1";
/// The columns of one recorded difference.
pub(super) const COLUMNS: [&str; 7] = [
    "stream",
    "candidate_packet",
    "reference_packet",
    "field",
    "candidate",
    "reference",
    "disposition",
];

/// The demuxer a reader lane forces on both sides.
pub fn format(lane: &str) -> Option<&'static str> {
    Some(match base_lane(lane) {
        "reader-ogg" => "ogg",
        "reader-flac" => "flac",
        "reader-mp3" => "mp3",
        "reader-aac" => "aac",
        "reader-ac3" => "ac3",
        "reader-eac3" => "eac3",
        _ => return None,
    })
}

/// File name suffixes a reader lane's manifest takes.
pub fn suffixes(lane: &str) -> Option<&'static [&'static str]> {
    Some(match lane {
        "reader-ogg" => &[".ogg", ".oga", ".opus", ".ogv", ".spx"],
        "reader-flac" => &[".flac"],
        "reader-mp3" => &[".mp1", ".mp2", ".mp3", ".bit"],
        "reader-aac" => &[".aac", ".adts"],
        "reader-ac3" => &[".ac3"],
        "reader-eac3" => &[".eac3", ".ec3"],
        _ => return None,
    })
}

/// A graded view of the reader's packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    /// What the reader reports.
    Native,
    /// The reader's FFmpeg-compatible policy.
    Compat,
}

impl View {
    fn name(self) -> &'static str {
        match self {
            View::Native => "native",
            View::Compat => "compat",
        }
    }

    fn parse(name: &str) -> Option<View> {
        match name {
            "native" => Some(View::Native),
            "compat" => Some(View::Compat),
            _ => None,
        }
    }
}

/// How a format's reader tracks pair with FFmpeg's streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Streams {
    /// The track's position among the tracks of its chain link.
    PositionInLink,
    /// The one track against FFmpeg's first audio stream.
    FirstAudio,
}

/// What one view compares.
#[derive(Clone, Debug, PartialEq)]
struct ViewRules {
    compare: Vec<usize>,
    /// FFmpeg's duration excludes the packet's discard padding.
    duration_excludes_padding: bool,
}

/// What the rules compare for one format.
#[derive(Clone, Debug, PartialEq)]
struct FormatRules {
    streams: Streams,
    /// The FFmpeg stream types compared (`codec_type`); others are counted.
    media: Vec<String>,
    /// The packet field both sides' packets are aligned by.
    align_by: usize,
    /// Packets that differ in both the aligned field and the size never pair.
    apart: bool,
    /// Check that the reader leaves DTS absent and compare its PTS to synthesized DTS.
    native_dts_from_pts: bool,
    native: ViewRules,
    compat: Option<ViewRules>,
}

/// Which packets a disposition covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Packets {
    /// A difference of the whole reading or of a whole stream: the streams, how
    /// reading ended, the packet counts of a stream only one side has packets in.
    File,
    /// Every paired or unpaired packet.
    Any,
    /// A packet one side has and the other does not.
    Unmatched,
    /// A reference packet that ends before the reader's first packet starts.
    UnmatchedBeforeFirst,
    /// The first packet of a reader track.
    FirstOfTrack,
    /// The first packet of a track of a chained link after the first.
    FirstOfLaterLink,
    /// The last packet of a stream on either side.
    LastOfStream,
    /// The first packet of a track after the reader reported pages of it lost.
    AfterLost,
    /// The first packet after the reader skipped bytes (a bad CRC, garbage).
    AfterResync,
    /// A reader packet the reference does not have.
    UnmatchedCandidate,
    /// A run of packets whose sizes differ or that one side lacks, where both sides'
    /// packets span the same bytes: the same source cut into different packets.
    Resplit,
    /// A paired packet right after an unpaired one.
    AfterUnmatched,
    /// A reader packet of a chain link after the first.
    LaterLink,
    /// A reader packet that ends a page stating granule position 0.
    ZeroGranulePage,
}

impl Packets {
    fn parse(name: &str) -> Option<Packets> {
        Some(match name {
            "file" => Packets::File,
            "any" => Packets::Any,
            "unmatched" => Packets::Unmatched,
            "unmatched-before-first" => Packets::UnmatchedBeforeFirst,
            "first-of-track" => Packets::FirstOfTrack,
            "first-of-later-link" => Packets::FirstOfLaterLink,
            "last-of-stream" => Packets::LastOfStream,
            "after-lost" => Packets::AfterLost,
            "after-resync" => Packets::AfterResync,
            "unmatched-candidate" => Packets::UnmatchedCandidate,
            "resplit" => Packets::Resplit,
            "after-unmatched" => Packets::AfterUnmatched,
            "later-link" => Packets::LaterLink,
            "zero-granule-page" => Packets::ZeroGranulePage,
            _ => return None,
        })
    }
}

/// How the reference value relates to the reader's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Relation {
    Any,
    /// FFmpeg has no value.
    ReferenceAbsent,
    /// FFmpeg prints the negative value unsigned: reader value + 2^32.
    Unsigned32,
    /// FFmpeg's value is the reader's plus 128 (an ID3v1 tag).
    Plus128,
    /// FFmpeg's time is the reader's plus the durations of the reference packets the
    /// reader does not have before this one.
    PlusUnmatchedDurations,
    /// Every difference of this field in the stream differs by one nonzero offset.
    ConstantOffset,
    /// FFmpeg's value is the reader's in the reader's own time base, unprojected.
    Unprojected,
}

/// The differences a disposition covers.
#[derive(Clone, Debug, PartialEq)]
struct Scope {
    views: Vec<View>,
    fields: Vec<String>,
    packets: Packets,
    reference: Relation,
}

type Disposition = NamedDisposition<Scope>;
type Reviewed = ReviewedCase<View>;

/// `harness/codecs/reader-rules.json` and `harness/codecs/reader-differences.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct Rules {
    formats: Vec<(String, FormatRules)>,
    dispositions: Vec<Disposition>,
    reviewed: Vec<Reviewed>,
}

pub(super) fn text_list(value: Option<&Value>) -> Option<Vec<String>> {
    value?
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect()
}

fn field_index(name: &str) -> Option<usize> {
    FIELDS.iter().position(|f| *f == name)
}

fn view_rules(value: &Value, at: &str) -> Result<ViewRules, String> {
    let compare = text_list(value.get("compare"))
        .ok_or_else(|| format!("{at}.compare"))?
        .iter()
        .map(|f| field_index(f).ok_or_else(|| format!("{at}: unknown field {f}")))
        .collect::<Result<Vec<_>, String>>()?;
    Ok(ViewRules {
        compare,
        duration_excludes_padding: value
            .get("reference_duration_excludes_discard_padding")
            .is_some_and(Value::truthy),
    })
}

fn scopes(value: Option<&Value>, id: &str) -> Result<Vec<Scope>, String> {
    match value {
        Some(Value::Array(items)) if !items.is_empty() => {
            items.iter().map(|item| scope(item, id)).collect()
        }
        Some(item @ Value::Object(_)) => Ok(vec![scope(item, id)?]),
        _ => Err(format!("disposition {id} has no scope")),
    }
}

fn scope(value: &Value, id: &str) -> Result<Scope, String> {
    let views = text_list(value.get("views"))
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{id}: scope.views"))?
        .iter()
        .map(|v| View::parse(v).ok_or_else(|| format!("{id}: unknown view {v}")))
        .collect::<Result<Vec<_>, String>>()?;
    let (fields, packets) = scope_fields(value, id, &FIELDS, &OTHER, Packets::parse)?;
    let reference = match value.get("reference").and_then(Value::as_str) {
        None | Some("any") => Relation::Any,
        Some("absent") => Relation::ReferenceAbsent,
        Some("candidate-plus-2^32") => Relation::Unsigned32,
        Some("candidate-plus-128") => Relation::Plus128,
        Some("candidate-plus-unmatched-durations") => Relation::PlusUnmatchedDurations,
        Some("constant-offset") => Relation::ConstantOffset,
        Some("candidate-unprojected") => Relation::Unprojected,
        Some(other) => return Err(format!("{id}: unknown reference relation {other}")),
    };
    Ok(Scope {
        views,
        fields,
        packets,
        reference,
    })
}

/// A named disposition covers a difference that matches any of its scopes.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct NamedDisposition<Scope> {
    pub id: String,
    pub scopes: Vec<Scope>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ReviewedCase<View> {
    pub name: String,
    pub sha256: String,
    pub view: View,
    pub dispositions: Vec<String>,
    pub pin: DifferencePin,
}

pub(super) fn load_rules<T>(
    rules: &Path,
    differences: &Path,
    parse: impl FnOnce(&Value, &Value) -> Result<T, String>,
) -> Result<T, String> {
    parse(&json::read(rules)?, &json::read(differences)?)
        .map_err(|error| format!("{} / {}: {error}", rules.display(), differences.display()))
}

pub(super) fn disposition_list<Scope>(
    document: &Value,
    scopes: impl Fn(&Value, &str) -> Result<Vec<Scope>, String>,
    unique: bool,
) -> Result<Vec<NamedDisposition<Scope>>, String> {
    let mut dispositions = Vec::<NamedDisposition<Scope>>::new();
    for item in document
        .get("dispositions")
        .and_then(Value::as_array)
        .ok_or("no dispositions")?
    {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .ok_or("disposition id")?;
        if item
            .get("reason")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(format!("disposition {id} has no reason"));
        }
        let scopes = scopes(item, id)?;
        if unique && dispositions.iter().any(|disposition| disposition.id == id) {
            return Err(format!("disposition {id} is listed twice"));
        }
        dispositions.push(NamedDisposition {
            id: id.to_owned(),
            scopes,
        });
    }
    Ok(dispositions)
}

pub(super) fn review_list<Scope, View>(
    differences: &Value,
    dispositions: &[NamedDisposition<Scope>],
    view: impl Fn(&Value) -> Result<View, String>,
    unique: bool,
) -> Result<Vec<ReviewedCase<View>>, String> {
    if differences.get("schema").and_then(Value::as_str) != Some(DIFFERENCES_SCHEMA) {
        return Err(format!("differences schema is not {DIFFERENCES_SCHEMA}"));
    }
    let mut reviewed = Vec::<ReviewedCase<View>>::new();
    for item in differences
        .get("cases")
        .and_then(Value::as_array)
        .ok_or("no reviewed cases")?
    {
        let name = review_text(item, "name")?;
        let view = view(item)?;
        let listed = text_list(item.get("dispositions"))
            .filter(|entries| !entries.is_empty())
            .ok_or_else(|| format!("{name}: no dispositions"))?;
        if let Some(id) = listed
            .iter()
            .find(|id| !dispositions.iter().any(|known| known.id == **id))
        {
            return Err(format!("{name}: unknown disposition {id}"));
        }
        let pin = DifferencePin::read(item, name)?;
        if unique && reviewed.iter().any(|case| case.name == name) {
            return Err(format!("{name} is reviewed twice"));
        }
        reviewed.push(ReviewedCase {
            name: name.to_owned(),
            sha256: review_text(item, "sha256")?.to_owned(),
            view,
            dispositions: listed,
            pin,
        });
    }
    Ok(reviewed)
}

fn review_text<'a>(item: &'a Value, key: &str) -> Result<&'a str, String> {
    item.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("reviewed case without {key}"))
}

pub(super) fn scope_fields<Packets>(
    value: &Value,
    id: &str,
    fields: &[&str],
    other: &[&str],
    parse_packets: impl Fn(&str) -> Option<Packets>,
) -> Result<(Vec<String>, Packets), String> {
    let selected = text_list(value.get("fields"))
        .filter(|f| !f.is_empty())
        .ok_or_else(|| format!("{id}: scope.fields"))?;
    if let Some(field) = selected
        .iter()
        .find(|f| !fields.contains(&f.as_str()) && !other.contains(&f.as_str()))
    {
        return Err(format!("{id}: unknown field {field}"));
    }
    let packets = value
        .get("packets")
        .and_then(Value::as_str)
        .and_then(parse_packets)
        .ok_or_else(|| format!("{id}: scope.packets"))?;
    Ok((selected, packets))
}

/// The canonical text a difference list is hashed by: its rows without dispositions.
pub(super) fn list_sha256(rows: &[Value]) -> String {
    sha256::hex(json::canonical(&Value::Array(rows.to_vec())).as_bytes())
}

/// Pins the ordered difference rows and the ordered dispositions chosen for them.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct DifferencePin {
    count: usize,
    pub(super) difference_sha256: String,
    attribution_sha256: String,
}

impl DifferencePin {
    pub(super) fn read(item: &Value, name: &str) -> Result<Self, String> {
        use crate::harness::validation::hash;

        let digest = hash(item, "difference_sha256")?.to_owned();
        if item.get("differences").is_some() {
            return Err(format!(
                "{name}: reviewed differences require a count and digests"
            ));
        }
        let count = item
            .get("difference_count")
            .and_then(python::int)
            .and_then(|count| usize::try_from(count).ok())
            .filter(|count| *count != 0)
            .ok_or_else(|| format!("{name}: invalid difference count"))?;
        Ok(Self {
            count,
            difference_sha256: digest,
            attribution_sha256: hash(item, "attribution_sha256")?.to_owned(),
        })
    }

    pub(super) fn matches(&self, digest: &str, count: usize) -> bool {
        self.count == count && self.difference_sha256 == digest
    }

    pub(super) fn matches_attribution(&self, found: &[Option<String>]) -> bool {
        self.attribution_sha256 == attribution_sha256(found.iter().flatten())
    }
}

fn attribution_sha256(data: impl IntoIterator<Item = impl Into<String>>) -> String {
    sha256::hex(json::canonical(&Value::strings(data)).as_bytes())
}

impl Rules {
    pub fn load(root: &Path) -> Result<Rules, String> {
        let rules = root.join(RULES);
        let differences = root.join(DIFFERENCES);
        load_rules(&rules, &differences, Self::parse)
    }

    fn parse(document: &Value, differences: &Value) -> Result<Rules, String> {
        let Some(Value::Object(formats)) = document.get("formats") else {
            return Err("no formats".into());
        };
        let formats = formats
            .iter()
            .map(|(name, rules)| {
                let streams = match rules.get("streams").and_then(Value::as_str) {
                    Some("position-in-link") => Streams::PositionInLink,
                    Some("first-audio") => Streams::FirstAudio,
                    _ => return Err(format!("formats.{name}.streams")),
                };
                let align_by = rules
                    .get("align_by")
                    .and_then(Value::as_str)
                    .and_then(field_index)
                    .ok_or_else(|| format!("formats.{name}.align_by"))?;
                let views = rules
                    .get("views")
                    .ok_or_else(|| format!("formats.{name}.views"))?;
                let native = view_rules(
                    views
                        .get("native")
                        .ok_or_else(|| format!("formats.{name}: no native view"))?,
                    &format!("formats.{name}.views.native"),
                )?;
                let compat = views
                    .get("compat")
                    .map(|v| view_rules(v, &format!("formats.{name}.views.compat")))
                    .transpose()?;
                let media = match rules.get("media") {
                    None => vec!["audio".to_owned()],
                    Some(value) => text_list(Some(value))
                        .filter(|m| !m.is_empty())
                        .ok_or_else(|| format!("formats.{name}.media"))?,
                };
                Ok((
                    name.clone(),
                    FormatRules {
                        streams,
                        media,
                        align_by,
                        apart: false,
                        native_dts_from_pts: rules
                            .get("native_dts_from_pts")
                            .is_some_and(Value::truthy),
                        native,
                        compat,
                    },
                ))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let dispositions = disposition_list(
            document,
            |item, id| {
                if item
                    .get("clause")
                    .and_then(Value::as_str)
                    .is_none_or(|clause| clause.trim().is_empty() || clause.contains('\n'))
                {
                    return Err(format!("disposition {id} needs a one-line clause"));
                }
                scopes(item.get("scope"), id)
            },
            false,
        )?;
        let reviewed = review_list(
            differences,
            &dispositions,
            |item| {
                View::parse(review_text(item, "view")?)
                    .ok_or("reviewed case with unknown view".into())
            },
            false,
        )?;
        Ok(Rules {
            formats,
            dispositions,
            reviewed,
        })
    }

    fn format(&self, name: &str) -> Result<&FormatRules, String> {
        self.formats
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, rules)| rules)
            .ok_or_else(|| format!("reader-rules.json has no rules for {name}"))
    }
}

/// The arguments of `readers`.
pub struct Options {
    pub manifest: PathBuf,
    pub root: PathBuf,
    pub ffprobe: String,
    pub codec_worker: PathBuf,
    pub views_worker: Option<PathBuf>,
    pub out: PathBuf,
    pub only: Option<String>,
    pub rules: Rules,
    /// The seek cases, from `--seeks`.
    pub seeks: Vec<SeekCase>,
}

/// One seek case of `harness/codecs/reader-seeks.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct SeekCase {
    name: String,
    /// The manifest vector it reads.
    input: String,
    track: usize,
    seconds: String,
    /// `exact` or `preroll`.
    policy: String,
    /// Where FFmpeg is asked to seek: `seconds` less the preroll the reader applies.
    reference_seconds: String,
    /// The exact observable differences of a reviewed open seek.
    open: Option<OpenSeek>,
}

#[derive(Clone, Debug, PartialEq)]
struct OpenSeek {
    reason: String,
    expected: Value,
    declared: bool,
}

/// A decimal number of seconds as `codec-worker seek` and `ffprobe` take it.
fn decimal(text: &str) -> bool {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    !whole.is_empty()
        && whole.bytes().all(|b| b.is_ascii_digit())
        && fraction.bytes().all(|b| b.is_ascii_digit())
}

impl SeekCase {
    /// The cases of a seek manifest.
    pub fn load(path: &Path) -> Result<Vec<SeekCase>, String> {
        SeekCase::parse(&json::read(path)?).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn parse(document: &Value) -> Result<Vec<SeekCase>, String> {
        if document.get("schema").and_then(Value::as_str) != Some(SEEKS_SCHEMA) {
            return Err(format!("schema is not {SEEKS_SCHEMA}"));
        }
        if document
            .get("contract")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err("no contract".into());
        }
        let mut cases: Vec<SeekCase> = Vec::new();
        for case in document
            .get("cases")
            .and_then(Value::as_array)
            .ok_or("no cases")?
        {
            let text = |key: &str| {
                case.get(key)
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| format!("a case without {key}"))
            };
            let case = SeekCase {
                name: text("name")?,
                input: text("input")?,
                track: int(case.get("track"))
                    .and_then(|t| usize::try_from(t).ok())
                    .ok_or("a case without track")?,
                seconds: text("seconds")?,
                policy: text("policy")?,
                reference_seconds: text("reference_seconds")?,
                open: None,
            };
            if !decimal(&case.seconds) || !decimal(&case.reference_seconds) {
                return Err(format!("{}: seconds are not decimal", case.name));
            }
            if !["exact", "preroll"].contains(&case.policy.as_str()) {
                return Err(format!("{}: unknown policy {}", case.name, case.policy));
            }
            if case.policy == "exact" && case.reference_seconds != case.seconds {
                return Err(format!(
                    "{}: an exact seek asks FFmpeg for its own target",
                    case.name
                ));
            }
            if cases.iter().any(|c| c.name == case.name) {
                return Err(format!("{}: listed twice", case.name));
            }
            cases.push(case);
        }
        let mut attach = |name: &str, reason: &str, expected: Option<&Value>, declared| {
            let case = cases
                .iter_mut()
                .find(|case| case.name == name)
                .ok_or_else(|| format!("open seek {name}: no such case"))?;
            let expected = expected
                .filter(|expected| {
                    expected
                        .get("difference_sha256")
                        .and_then(Value::as_str)
                        .is_some_and(|sha| {
                            sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
                        })
                })
                .ok_or_else(|| format!("open seek {name}: no pinned difference"))?;
            if case.open.is_some() {
                return Err(format!("open seek {name}: listed twice"));
            }
            case.open = Some(OpenSeek {
                reason: reason.to_owned(),
                expected: expected.clone(),
                declared,
            });
            Ok(())
        };
        if let Some(open) = document.get("open_cases") {
            for row in open.as_array().ok_or("open_cases is not an array")? {
                let name = row
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or("open seek without name")?;
                let reason = row
                    .get("reason")
                    .and_then(Value::as_str)
                    .filter(|reason| !reason.trim().is_empty())
                    .ok_or_else(|| format!("open seek {name}: missing reason"))?;
                attach(name, reason, row.get("expected"), false)?;
            }
        }
        // A declared deviation and a policy difference pin their seeks alike; each
        // form states the same four things under its own field names.
        for (list, [title, clause, candidate, reference]) in [
            (
                "open_deviations",
                ["reading", "clause", "candidate", "reference"],
            ),
            (
                "open_policies",
                ["policy", "undecided", "rule", "reference_rule"],
            ),
        ] {
            let Some(deviations) = document.get(list) else {
                continue;
            };
            for row in deviations
                .as_array()
                .ok_or_else(|| format!("{list} is not an array"))?
            {
                if row.get("targets").is_some() {
                    return Err("seek deviations apply to all gate targets".into());
                }
                let line = |key| {
                    row.get(key)
                        .and_then(Value::as_str)
                        .filter(|text| !text.trim().is_empty() && !text.contains('\n'))
                        .ok_or_else(|| format!("seek deviation needs a one-line {key}"))
                };
                let reason = format!(
                    "{} ({}). Candidate: {}. Reference: {}.",
                    line(title)?,
                    line(clause)?,
                    line(candidate)?,
                    line(reference)?
                );
                if row.get("compat").is_some() {
                    line("compat")?;
                }
                let ids = row
                    .get("cases")
                    .and_then(Value::as_array)
                    .ok_or("missing seek case IDs")?;
                let Some(expected @ Value::Object(observations)) = row.get("expected_by_case")
                else {
                    return Err("missing seek deviation observations".into());
                };
                if ids.is_empty() || ids.len() != observations.len() {
                    return Err("seek deviation needs one observation per case".into());
                }
                for id in ids {
                    let name = id.as_str().ok_or("invalid seek case ID")?;
                    attach(name, &reason, expected.get(name), true)?;
                }
            }
        }
        Ok(cases)
    }
}

/// One packet's compared fields, `None` where absent.
type Fields = [Option<i128>; 7];
/// A time base as numerator and denominator.
pub(super) type Ratio = (i128, i128);

const SIZE: usize = 0;
const POSITION: usize = 1;
const PTS: usize = 2;
const DTS: usize = 3;
const DURATION: usize = 4;
const TRIM_START: usize = 5;
const TRIM_END: usize = 6;

/// A reader packet as `codec-worker packets` prints it, with what the scopes ask of it.
#[derive(Clone, Debug, Default, PartialEq)]
struct Emitted {
    native: Fields,
    /// The FFmpeg-compatible view, where the reader has one.
    compat: Option<Fields>,
    time_base: Ratio,
    first_of_track: bool,
    later_link: bool,
    after_lost: bool,
    after_resync: bool,
    zero_granule: bool,
}

/// The reader's reading: the FFmpeg streams its tracks are, packets per stream, and
/// how reading ended.
#[derive(Debug, Default)]
struct Candidate {
    tracks: Vec<i128>,
    /// The FFmpeg stream of each reader track, by track index.
    stream_of_track: Vec<(i128, i128)>,
    streams: Vec<(i128, Vec<Emitted>)>,
    error: Option<String>,
    /// The seek receipt line, for a seek case.
    receipt: Option<Value>,
}

/// The pinned `ffprobe` reading.
#[derive(Debug, Default)]
struct Reference {
    tracks: Vec<i128>,
    streams: Vec<(i128, Vec<Fields>)>,
    time_bases: Vec<(i128, Ratio)>,
    error: Option<String>,
    other_packets: i128,
    /// Streams of types not compared.
    ignored: Vec<i128>,
    code: i64,
    stderr: String,
}

pub(super) fn entry<T>(streams: &mut Vec<(i128, Vec<T>)>, index: i128) -> &mut Vec<T> {
    if let Some(at) = streams.iter().position(|(i, _)| *i == index) {
        return &mut streams[at].1;
    }
    streams.push((index, Vec::new()));
    &mut streams.last_mut().expect("pushed").1
}

pub(super) fn packets_of<T>(streams: &[(i128, Vec<T>)], index: i128) -> &[T] {
    streams
        .iter()
        .find(|(s, _)| *s == index)
        .map_or(&[], |(_, p)| p)
}

pub(super) fn int(value: Option<&Value>) -> Option<i128> {
    value
        .filter(|v| !matches!(v, Value::Null))
        .and_then(python::int)
}

pub(super) fn ratio(text: &str) -> Option<Ratio> {
    let (n, d) = text.split_once('/')?;
    Some((n.parse().ok()?, d.parse().ok()?)).filter(|&(n, d)| n > 0 && d > 0)
}

/// FFmpeg's packets of the `media` stream types, from `seek` seconds when given.
fn reference(
    ffprobe: &str,
    format: &str,
    path: &str,
    media: &[String],
    seek: Option<&str>,
    sequential: bool,
) -> Result<Reference, Stop> {
    let mut argv: Vec<String> = [ffprobe, "-v", "error", "-f", format]
        .map(String::from)
        .to_vec();
    if let Some(seconds) = seek {
        argv.extend(["-read_intervals".to_owned(), format!("{seconds}%")]);
    }
    argv.extend(
        [
            "-show_entries",
            "stream=index,codec_type,time_base:packet=stream_index,pts,dts,duration,size,pos:packet_side_data=skip_samples,discard_padding",
            "-of",
            "json",
            if sequential { "pipe:0" } else { path },
        ]
        .map(String::from),
    );
    // Give ffprobe a pipe protocol input backed by standard input. The file path
    // is a positional argument, independent of the fixed shell program.
    if sequential {
        argv.splice(
            0..0,
            ["/bin/sh", "-c", "exec \"$@\" < \"$0\"", path].map(String::from),
        );
    }
    let done = run_text(&argv, RUN_TIMEOUT)?;
    let document = python::loads(&done.stdout).unwrap_or(Value::Null);
    let mut reference = Reference {
        code: done.code,
        error: (done.code != 0).then(|| python::tail(&done.stderr, 300)),
        ..Reference::default()
    };
    for stream in document
        .get("streams")
        .and_then(Value::as_array)
        .unwrap_or_default()
    {
        let Some(index) = int(stream.get("index")) else {
            continue;
        };
        if let Some(base) = stream
            .get("time_base")
            .and_then(Value::as_str)
            .and_then(ratio)
        {
            reference.time_bases.push((index, base));
        }
        if stream
            .get("codec_type")
            .and_then(Value::as_str)
            .is_some_and(|kind| media.iter().any(|m| m == kind))
        {
            reference.tracks.push(index);
        } else {
            reference.ignored.push(index);
        }
    }
    for packet in document
        .get("packets")
        .and_then(Value::as_array)
        .unwrap_or_default()
    {
        let index = int(packet.get("stream_index")).unwrap_or(0);
        if !reference.tracks.contains(&index) {
            reference.other_packets += 1;
            continue;
        }
        let trims = packet
            .get("side_data_list")
            .and_then(Value::as_array)
            .unwrap_or_default()
            .iter()
            .find(|d| d.get("skip_samples").is_some() || d.get("discard_padding").is_some());
        let trim = |key: &str| int(trims.and_then(|d| d.get(key)));
        entry(&mut reference.streams, index).push([
            int(packet.get("size")),
            int(packet.get("pos")),
            int(packet.get("pts")),
            int(packet.get("dts")),
            int(packet.get("duration")),
            trim("skip_samples"),
            trim("discard_padding"),
        ]);
    }
    reference.stderr = done.stderr;
    Ok(reference)
}

#[derive(Clone, Copy)]
enum Mode<'a> {
    Blocking,
    Push,
    Stream,
    Seek(&'a SeekCase),
}

impl<'a> Mode<'a> {
    fn seek(self) -> Option<&'a SeekCase> {
        match self {
            Self::Seek(seek) => Some(seek),
            _ => None,
        }
    }

    fn uses_views(self, format: &str) -> bool {
        match self {
            Self::Blocking => false,
            Self::Seek(_) => format != "ogg",
            Self::Push | Self::Stream => true,
        }
    }
}

fn packet_output(
    worker: &Path,
    command: &str,
    format: &str,
    path: &str,
    arguments: &[String],
) -> Result<Result<String, String>, Stop> {
    let mut argv = vec![
        python::path(worker),
        command.to_owned(),
        format.to_owned(),
        path.to_owned(),
    ];
    argv.extend_from_slice(arguments);
    let os_args: Vec<std::ffi::OsString> = argv.iter().map(std::ffi::OsString::from).collect();
    let done =
        crate::harness::worker::run(&os_args, &[], RUN_TIMEOUT)?.ok_or(Stop::Timeout(argv))?;
    Ok(if done.code == 0 {
        String::from_utf8(done.stdout).map_err(|error| format!("{}: {error}", worker.display()))
    } else {
        Err(format!(
            "{} exited {}: {}",
            worker.display(),
            done.code,
            python::tail(&python::text(&done.stderr), 300)
        ))
    })
}

fn candidate(
    options: &Options,
    format: &str,
    path: &str,
    mode: Mode<'_>,
    rules: &FormatRules,
    audio: &[i128],
    fields: &mut Vec<(String, Value)>,
) -> Result<Result<Candidate, String>, Stop> {
    let worker = if mode.uses_views(format) {
        options
            .views_worker
            .as_ref()
            .ok_or_else(|| Stop::Fatal("this reader lane requires --views-worker".into()))?
    } else {
        &options.codec_worker
    };
    let (worker_for_rows, command, args) = match mode {
        Mode::Seek(seek) => (
            worker,
            "seek",
            vec![
                seek.track.to_string(),
                seek.seconds.clone(),
                seek.policy.clone(),
            ],
        ),
        Mode::Stream => (worker, "packets-stream", Vec::new()),
        Mode::Blocking | Mode::Push => (&options.codec_worker, "packets", Vec::new()),
    };
    let stdout = match packet_output(worker_for_rows, command, format, path, &args)? {
        Ok(stdout) => stdout,
        Err(error) => return Ok(Err(error)),
    };
    if matches!(mode, Mode::Push) {
        let mut receipts = Vec::new();
        let mut differences = Vec::new();
        for window in [1, 7, 4096] {
            for pool in ["small", "default"] {
                let args = [window.to_string(), pool.to_owned()];
                let output = match packet_output(worker, "packets-push", format, path, &args)? {
                    Ok(output) => output,
                    Err(error) => {
                        differences.push(Value::str(format!("{window}/{pool}: {error}")));
                        continue;
                    }
                };
                let (header, rows) = output.split_once('\n').unwrap_or(("", &output));
                let stats = python::loads(header).unwrap_or(Value::Null);
                if int(stats.get("window")) != Some(window) || int(stats.get("pool")).is_none() {
                    differences.push(Value::str(format!("{window}/{pool}: invalid push receipt")));
                } else if rows != stdout {
                    let line = rows
                        .lines()
                        .zip(stdout.lines())
                        .take_while(|(a, b)| a == b)
                        .count();
                    differences.push(Value::object([
                        ("window", Value::int(window)),
                        ("pool", Value::str(pool)),
                        ("first_differing_row", Value::int(line as i128 + 1)),
                        (
                            "push",
                            rows.lines().nth(line).map_or(Value::Null, Value::str),
                        ),
                        (
                            "blocking",
                            stdout.lines().nth(line).map_or(Value::Null, Value::str),
                        ),
                    ]));
                }
                receipts.push(stats);
            }
        }
        fields.push(("push_receipts".into(), Value::Array(receipts)));
        if !differences.is_empty() {
            fields.push(("push_differences".into(), Value::Array(differences)));
            return Ok(Err("push rows differ from blocking rows".into()));
        }
    }
    Ok(parse_candidate(&stdout, rules, audio))
}

/// Read `codec-worker packets` output; an error describes output that breaks its format.
fn parse_candidate(stdout: &str, rules: &FormatRules, audio: &[i128]) -> Result<Candidate, String> {
    let lines = python::splitlines(stdout);
    let (last, lines) = lines.split_last().ok_or("codec-worker printed nothing")?;
    let end = python::loads(last).ok_or("codec-worker: the last line is not JSON")?;
    let tracks = end
        .get("tracks")
        .and_then(Value::as_array)
        .ok_or("codec-worker: no track list")?;
    let link = |index: i128| {
        tracks
            .iter()
            .find(|t| int(t.get("index")) == Some(index))
            .and_then(|t| int(t.get("link")))
    };
    // FFmpeg replaces a link's streams in place: the n-th track of every chain link is
    // stream n. An elementary stream's one track is FFmpeg's first audio stream.
    let stream_of = |index: i128| -> Option<i128> {
        match rules.streams {
            Streams::FirstAudio => Some(audio.first().copied().unwrap_or(0)),
            Streams::PositionInLink => {
                let link = link(index);
                tracks
                    .iter()
                    .filter(|t| int(t.get("link")) == link)
                    .position(|t| int(t.get("index")) == Some(index))
                    .map(|p| p as i128)
            }
        }
    };
    let mut mapped: Vec<i128> = tracks
        .iter()
        .filter_map(|t| stream_of(int(t.get("index"))?))
        .collect();
    mapped.sort_unstable();
    mapped.dedup();
    let stream_of_track = tracks
        .iter()
        .filter_map(|t| {
            let index = int(t.get("index"))?;
            Some((index, stream_of(index)?))
        })
        .collect();
    let mut reading = Candidate {
        tracks: mapped,
        stream_of_track,
        error: match end.get("end").and_then(Value::as_str) {
            Some("eof") => None,
            _ => Some(python::str(end.get("error").unwrap_or(&Value::Null))),
        },
        ..Candidate::default()
    };
    let mut seen: Vec<i128> = Vec::new();
    let mut lost: Vec<i128> = Vec::new();
    let mut resync = false;
    for line in lines {
        let packet = python::loads(line).ok_or("codec-worker: a line is not JSON")?;
        match packet.get("event").and_then(Value::as_str) {
            Some("lost") => {
                lost.push(int(packet.get("track")).ok_or("codec-worker: lost without track")?);
                continue;
            }
            Some("resync") => {
                resync = true;
                continue;
            }
            Some("seek") => {
                reading.receipt = Some(packet);
                continue;
            }
            Some(other) => return Err(format!("codec-worker: unknown event {other}")),
            None => {}
        }
        let track = int(packet.get("track")).ok_or("codec-worker: packet without track")?;
        if rules.native_dts_from_pts && packet.get("dts") != Some(&Value::Null) {
            return Err(format!(
                "codec-worker: expected null native DTS on track {track}"
            ));
        }
        let time_base = packet
            .get("time_base")
            .and_then(Value::as_array)
            .and_then(|b| Some((int(b.first())?, int(b.get(1))?)))
            .ok_or("codec-worker: packet without time base")?;
        let compat = packet.get("compat").map(|c| {
            let pts = int(c.get("pts"));
            let mut fields = [None; 7];
            fields[SIZE] = int(packet.get("size"));
            fields[POSITION] = int(packet.get("position"));
            fields[PTS] = pts;
            // The policy reports one time for presentation and decode.
            fields[DTS] = pts;
            fields[DURATION] = int(c.get("duration"));
            fields[TRIM_START] = int(c.get("skip_samples"));
            fields[TRIM_END] = int(c.get("discard_padding"));
            fields
        });
        let emitted = Emitted {
            native: FIELDS.map(|f| int(packet.get(f))),
            compat,
            time_base,
            first_of_track: !seen.contains(&track),
            later_link: link(track).is_some_and(|l| l > 0),
            after_lost: lost.contains(&track),
            after_resync: std::mem::take(&mut resync),
            zero_granule: int(packet.get("granule")) == Some(0),
        };
        seen.push(track);
        lost.retain(|&t| t != track);
        let stream = stream_of(track).unwrap_or(-1 - track);
        entry(&mut reading.streams, stream).push(emitted);
    }
    Ok(reading)
}

/// Ticks of time base `from` in time base `to`, rounded down, and whether that is exact.
fn rescale(ticks: i128, from: Ratio, to: Ratio) -> (i128, bool) {
    let (numerator, denominator) = (ticks * from.0 * to.1, from.1 * to.0);
    (
        numerator.div_euclid(denominator),
        numerator.rem_euclid(denominator) == 0,
    )
}

/// The reader's times in FFmpeg's time base. Where every time converts exactly they are
/// rescaled; otherwise FFmpeg's demuxer rounds each duration down and accumulates them
/// from the first packet's time, and so does the projection.
fn project(packets: &mut [Fields], from: Ratio, to: Ratio) {
    let exact = packets.iter().all(|p| {
        [PTS, DTS, DURATION]
            .iter()
            .all(|&f| p[f].is_none_or(|v| rescale(v, from, to).1))
    });
    let mut clock = packets
        .first()
        .and_then(|p| p[PTS])
        .map_or(0, |v| rescale(v, from, to).0);
    for packet in packets {
        let length = packet[DURATION].map(|d| rescale(d, from, to).0);
        if exact {
            for f in [PTS, DTS] {
                packet[f] = packet[f].map(|v| rescale(v, from, to).0);
            }
        } else {
            packet[PTS] = Some(clock);
            packet[DTS] = packet[DTS].map(|_| clock);
            clock += length.unwrap_or(0);
        }
        packet[DURATION] = length;
    }
}

/// Packets as the alignment sees them: the aligned field and the size.
pub(super) type Key = [Option<i128>; 2];
/// One alignment step: a reader packet, a reference packet, or both paired.
pub(super) type Pair = (Option<usize>, Option<usize>);

/// The in-order alignment of two packet sequences at the least cost: a pair costs the
/// number of its keys that differ, an unpaired packet 1, and of equal costs a pair is
/// preferred, then an unpaired reader packet. With `apart`, packets that differ in every
/// key never pair.
pub(super) fn align(a: &[Key], b: &[Key], apart: bool) -> Vec<Pair> {
    let (n, m) = (a.len(), b.len());
    if n == m && a == b || (n + 1) * (m + 1) > ALIGN_CELLS {
        let mut pairs: Vec<_> = (0..n.min(m)).map(|i| (Some(i), Some(i))).collect();
        pairs.extend((m..n).map(|i| (Some(i), None)));
        pairs.extend((n..m).map(|j| (None, Some(j))));
        return pairs;
    }
    // cost[i][j]: the alignment of a[i..] with b[j..]; step 0 pairs, 1 leaves a[i]
    // unpaired, 2 leaves b[j] unpaired.
    let width = m + 1;
    let mut cost = vec![0u32; (n + 1) * width];
    let mut step = vec![0u8; (n + 1) * width];
    for i in (0..=n).rev() {
        for j in (0..=m).rev() {
            let at = i * width + j;
            let mut best = (u32::MAX, 0u8);
            if i < n && j < m {
                let unequal = a[i].iter().zip(&b[j]).filter(|(x, y)| x != y).count();
                if !apart || unequal < a[i].len() {
                    let pair = cost[(i + 1) * width + j + 1] + unequal as u32;
                    best = (pair, 0);
                }
            }
            if i < n && cost[(i + 1) * width + j] + 1 < best.0 {
                best = (cost[(i + 1) * width + j] + 1, 1);
            }
            if j < m && cost[i * width + j + 1] + 1 < best.0 {
                best = (cost[i * width + j + 1] + 1, 2);
            }
            if best.0 != u32::MAX {
                (cost[at], step[at]) = best;
            }
        }
    }
    let (mut i, mut j, mut pairs) = (0, 0, Vec::new());
    while i < n || j < m {
        match step[i * width + j] {
            0 => {
                pairs.push((Some(i), Some(j)));
                (i, j) = (i + 1, j + 1);
            }
            1 => {
                pairs.push((Some(i), None));
                i += 1;
            }
            _ => {
                pairs.push((None, Some(j)));
                j += 1;
            }
        }
    }
    pairs
}

/// One difference between the two readings.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Difference {
    pub(super) stream: Option<i128>,
    pub(super) candidate: Option<usize>,
    pub(super) reference: Option<usize>,
    pub(super) field: &'static str,
    pub(super) ours: Value,
    pub(super) theirs: Value,
}

fn optional<T: Into<i128>>(value: Option<T>) -> Value {
    value.map_or(Value::Null, |v| Value::int(v))
}

impl Difference {
    pub(super) fn row(&self) -> Value {
        Value::Array(vec![
            optional(self.stream),
            optional(self.candidate.map(|c| c as i128)),
            optional(self.reference.map(|r| r as i128)),
            Value::str(self.field),
            self.ours.clone(),
            self.theirs.clone(),
        ])
    }

    fn key(&self) -> (Option<i128>, Option<usize>, Option<usize>, &'static str) {
        (self.stream, self.candidate, self.reference, self.field)
    }
}

/// Both readings, aligned per stream and with the reader's times in FFmpeg's base.
struct Comparison<'a> {
    candidate: &'a Candidate,
    reference: &'a Reference,
    native_dts_from_pts: bool,
    streams: Vec<Aligned>,
}

/// One stream: the alignment and the reader's projected native and compat fields.
struct Aligned {
    stream: i128,
    alignment: Vec<Pair>,
    native: Vec<Fields>,
    compat: Vec<Fields>,
}

impl<'a> Comparison<'a> {
    fn new(candidate: &'a Candidate, reference: &'a Reference, rules: &FormatRules) -> Self {
        let mut indices: Vec<i128> = candidate
            .streams
            .iter()
            .map(|(s, _)| *s)
            .chain(reference.streams.iter().map(|(s, _)| *s))
            .collect();
        indices.sort_unstable();
        indices.dedup();
        let streams = indices
            .into_iter()
            .map(|stream| {
                let ours = packets_of(&candidate.streams, stream);
                let theirs = packets_of(&reference.streams, stream);
                let to = reference
                    .time_bases
                    .iter()
                    .find(|(s, _)| *s == stream)
                    .map(|(_, b)| *b);
                let projected = |mut fields: Vec<Fields>| {
                    if let (Some(first), Some(to)) = (ours.first(), to) {
                        project(&mut fields, first.time_base, to);
                    }
                    fields
                };
                let native = projected(
                    ours.iter()
                        .map(|p| {
                            let mut fields = p.native;
                            if rules.native_dts_from_pts {
                                fields[DTS] = fields[PTS];
                            }
                            fields
                        })
                        .collect(),
                );
                let compat = projected(ours.iter().filter_map(|p| p.compat).collect());
                let keys = |packets: &[Fields]| -> Vec<Key> {
                    packets
                        .iter()
                        .map(|p| [p[rules.align_by], p[SIZE]])
                        .collect()
                };
                let alignment = align(&keys(&native), &keys(theirs), rules.apart);
                Aligned {
                    stream,
                    alignment,
                    native,
                    compat,
                }
            })
            .collect();
        Comparison {
            candidate,
            reference,
            native_dts_from_pts: rules.native_dts_from_pts,
            streams,
        }
    }

    /// Every difference of `view` under `rules`, in a canonical order.
    fn differences(&self, view: View, rules: &ViewRules) -> Vec<Difference> {
        let mut out = Vec::new();
        for Aligned {
            stream,
            alignment,
            native,
            compat,
        } in &self.streams
        {
            let ours = match view {
                View::Native => native,
                View::Compat => compat,
            };
            let theirs = packets_of(&self.reference.streams, *stream);
            // A stream only one side has packets in is one difference, of the counts.
            if ours.is_empty() != theirs.is_empty() {
                out.push(Difference {
                    stream: Some(*stream),
                    candidate: None,
                    reference: None,
                    field: "packets",
                    ours: Value::int(ours.len() as i128),
                    theirs: Value::int(theirs.len() as i128),
                });
                continue;
            }
            for &(c, r) in alignment {
                let difference = |field, ours, theirs| Difference {
                    stream: Some(*stream),
                    candidate: c,
                    reference: r,
                    field,
                    ours,
                    theirs,
                };
                let (a, b) = match (c.and_then(|c| ours.get(c)), r.map(|r| theirs[r])) {
                    (Some(a), Some(b)) => (*a, b),
                    (a, b) => {
                        out.push(difference(
                            "unmatched",
                            optional(a.and_then(|p| p[SIZE])),
                            optional(b.and_then(|p| p[SIZE])),
                        ));
                        continue;
                    }
                };
                let mut a = a;
                let mut b = b;
                // An absent trim is a trim of zero on both sides.
                for f in [TRIM_START, TRIM_END] {
                    a[f] = a[f].filter(|&v| v != 0);
                    b[f] = b[f].filter(|&v| v != 0);
                }
                if rules.duration_excludes_padding
                    && let (Some(d), Some(p)) = (b[DURATION], b[TRIM_END])
                {
                    b[DURATION] = Some(d + p);
                }
                for &f in &rules.compare {
                    if a[f] != b[f] {
                        out.push(difference(FIELDS[f], optional(a[f]), optional(b[f])));
                    }
                }
            }
        }
        if self.candidate.tracks != self.reference.tracks {
            let streams =
                |tracks: &[i128]| Value::Array(tracks.iter().map(|&s| Value::int(s)).collect());
            out.push(Difference {
                stream: None,
                candidate: None,
                reference: None,
                field: "streams",
                ours: streams(&self.candidate.tracks),
                theirs: streams(&self.reference.tracks),
            });
        }
        let end =
            |error: &Option<String>| Value::str(if error.is_some() { "error" } else { "eof" });
        let (ours, theirs) = (end(&self.candidate.error), end(&self.reference.error));
        if !crate::harness::diff::equal(&ours, &theirs) {
            out.push(Difference {
                stream: None,
                candidate: None,
                reference: None,
                field: "end",
                ours,
                theirs,
            });
        }
        out
    }

    /// The alignment of `stream` and the position in it of `d`'s packets.
    fn placed(&self, stream: i128, d: &Difference) -> Option<(&[Pair], usize)> {
        let alignment = &self.streams.iter().find(|s| s.stream == stream)?.alignment;
        let at = alignment
            .iter()
            .position(|&pair| pair == (d.candidate, d.reference))?;
        Some((alignment, at))
    }

    /// Whether the packets around `at` that one side lacks or that differ in size span
    /// the same bytes on both sides.
    fn resplit(&self, stream: i128, alignment: &[Pair], at: usize) -> bool {
        let ours = packets_of(&self.candidate.streams, stream);
        let theirs = packets_of(&self.reference.streams, stream);
        let span = |p: &Fields| p[POSITION].zip(p[SIZE]).map(|(at, size)| (at, at + size));
        let broken = |&(c, r): &Pair| match (c, r) {
            (Some(c), Some(r)) => ours[c].native[SIZE] != theirs[r][SIZE],
            _ => true,
        };
        if !broken(&alignment[at]) {
            return false;
        }
        let mut lo = at;
        while lo > 0 && broken(&alignment[lo - 1]) {
            lo -= 1;
        }
        let mut hi = at;
        while hi + 1 < alignment.len() && broken(&alignment[hi + 1]) {
            hi += 1;
        }
        let extent = |spans: Vec<Option<(i128, i128)>>| -> Option<(i128, i128)> {
            let spans: Option<Vec<(i128, i128)>> = spans.into_iter().collect();
            let spans = spans.filter(|s| !s.is_empty())?;
            Some((
                spans.iter().map(|s| s.0).min()?,
                spans.iter().map(|s| s.1).max()?,
            ))
        };
        let run = &alignment[lo..=hi];
        let candidate = extent(
            run.iter()
                .filter_map(|(c, _)| c.map(|c| span(&ours[c].native)))
                .collect(),
        );
        let reference = extent(
            run.iter()
                .filter_map(|(_, r)| r.map(|r| span(&theirs[r])))
                .collect(),
        );
        candidate.is_some() && candidate == reference
    }

    /// Whether `scope` covers difference `d` of `view`, among all of `found`.
    fn covers(&self, scope: &Scope, view: View, d: &Difference, found: &[Difference]) -> bool {
        if !scope.views.contains(&view) || !scope.fields.iter().any(|f| f == d.field) {
            return false;
        }
        let (ours_value, theirs_value) = (python::int(&d.ours), python::int(&d.theirs));
        let offset = ours_value.zip(theirs_value).map(|(o, t)| t - o);
        let relation = match scope.reference {
            Relation::Any => true,
            Relation::ReferenceAbsent => matches!(d.theirs, Value::Null),
            Relation::Unsigned32 => offset == Some(1 << 32),
            Relation::Plus128 => offset == Some(128),
            Relation::ConstantOffset => {
                offset.is_some_and(|o| o != 0)
                    && found
                        .iter()
                        .filter(|e| e.stream == d.stream && e.field == d.field)
                        .all(|e| {
                            python::int(&e.ours)
                                .zip(python::int(&e.theirs))
                                .map(|(o, t)| t - o)
                                == offset
                        })
            }
            Relation::Unprojected => d.stream.zip(d.candidate).is_some_and(|(stream, c)| {
                let field = if view == View::Native && self.native_dts_from_pts && d.field == "dts"
                {
                    Some(PTS)
                } else {
                    field_index(d.field)
                };
                let raw = packets_of(&self.candidate.streams, stream)
                    .get(c)
                    .and_then(|p| field.and_then(|f| p.native[f]));
                raw.is_some() && raw == theirs_value
            }),
            Relation::PlusUnmatchedDurations => {
                let skipped = d.stream.and_then(|stream| {
                    let (alignment, at) = self.placed(stream, d)?;
                    let theirs = packets_of(&self.reference.streams, stream);
                    let mut total = 0;
                    for &(c, r) in &alignment[..at] {
                        if let (None, Some(r)) = (c, r) {
                            total += theirs[r][DURATION]?;
                        }
                    }
                    Some(total)
                });
                skipped.is_some_and(|total| total > 0 && offset == Some(total))
            }
        };
        if !relation {
            return false;
        }
        if d.candidate.is_none() && d.reference.is_none() {
            return scope.packets == Packets::File;
        }
        let Some(stream) = d.stream else {
            return false;
        };
        let ours = packets_of(&self.candidate.streams, stream);
        let theirs = packets_of(&self.reference.streams, stream);
        let emitted = d.candidate.and_then(|c| ours.get(c));
        let flag = |test: fn(&Emitted) -> bool| emitted.is_some_and(test);
        match scope.packets {
            Packets::File => false,
            Packets::Any => true,
            Packets::Unmatched => d.field == "unmatched",
            Packets::UnmatchedBeforeFirst => {
                let first = ours.first().and_then(|p| p.native[POSITION]);
                let packet = d.reference.map(|r| theirs[r]);
                d.field == "unmatched"
                    && d.candidate.is_none()
                    && match (packet.and_then(|p| p[POSITION].zip(p[SIZE])), first) {
                        (Some((position, size)), Some(first)) => position + size <= first,
                        _ => false,
                    }
            }
            Packets::FirstOfTrack => flag(|p| p.first_of_track),
            Packets::FirstOfLaterLink => flag(|p| p.first_of_track && p.later_link),
            Packets::LastOfStream => {
                d.candidate.is_some_and(|c| c + 1 == ours.len())
                    || d.reference.is_some_and(|r| r + 1 == theirs.len())
            }
            Packets::AfterLost => flag(|p| p.after_lost),
            Packets::AfterResync => flag(|p| p.after_resync),
            Packets::UnmatchedCandidate => d.field == "unmatched" && d.reference.is_none(),
            Packets::Resplit => self
                .placed(stream, d)
                .is_some_and(|(alignment, at)| self.resplit(stream, alignment, at)),
            Packets::LaterLink => flag(|p| p.later_link),
            Packets::ZeroGranulePage => flag(|p| p.zero_granule),
            Packets::AfterUnmatched => self.placed(stream, d).is_some_and(|(alignment, at)| {
                d.candidate.is_some()
                    && d.reference.is_some()
                    && at > 0
                    && matches!(alignment[at - 1], (None, _) | (_, None))
            }),
        }
    }
}

/// The result of attributing one view's unexplained differences.
pub(super) struct Attribution {
    /// The disposition of each difference that exactly one listed scope covers.
    pub(super) each: Vec<Option<String>>,
    pub(super) unattributed: usize,
    pub(super) ambiguous: usize,
}

fn attribute(
    comparison: &Comparison<'_>,
    view: View,
    found: &[Difference],
    dispositions: &[&Disposition],
) -> Attribution {
    attribute_differences(found, |d| {
        dispositions
            .iter()
            .filter(|disposition| {
                disposition
                    .scopes
                    .iter()
                    .any(|scope| comparison.covers(scope, view, d, found))
            })
            .map(|disposition| disposition.id.as_str())
            .collect()
    })
}

pub(super) fn attribute_differences<'a>(
    found: &[Difference],
    covering: impl Fn(&Difference) -> Vec<&'a str>,
) -> Attribution {
    let mut result = Attribution {
        each: Vec::with_capacity(found.len()),
        unattributed: 0,
        ambiguous: 0,
    };
    for d in found {
        match covering(d).as_slice() {
            [one] => result.each.push(Some((*one).to_owned())),
            [] => {
                result.unattributed += 1;
                result.each.push(None);
            }
            _ => {
                result.ambiguous += 1;
                result.each.push(None);
            }
        }
    }
    result
}

fn difference_fields(found: &[Difference]) -> Value {
    let mut counts: Vec<(&str, i128)> = Vec::new();
    for d in found {
        match counts.iter_mut().find(|(k, _)| *k == d.field) {
            Some((_, n)) => *n += 1,
            None => counts.push((d.field, 1)),
        }
    }
    Value::object(counts.into_iter().map(|(k, n)| (k, Value::int(n))))
}

/// Ordered difference rows and the digest used by both reader reports.
pub(super) struct ObservedDifferences {
    rows: Vec<Value>,
    digest: String,
}

impl ObservedDifferences {
    pub(super) fn new(found: &[Difference]) -> Self {
        let rows: Vec<_> = found.iter().map(Difference::row).collect();
        let digest = list_sha256(&rows);
        Self { rows, digest }
    }

    pub(super) fn summary(&self, found: &[Difference]) -> Vec<(String, Value)> {
        vec![
            ("differences".into(), Value::int(found.len() as i128)),
            ("difference_fields".into(), difference_fields(found)),
            (
                "first_differences".into(),
                Value::Array(self.rows.iter().take(SHOWN).cloned().collect()),
            ),
            ("difference_sha256".into(), Value::str(&self.digest)),
        ]
    }

    pub(super) fn matches(&self, pin: &DifferencePin) -> bool {
        pin.matches(&self.digest, self.rows.len())
    }

    pub(super) fn proposal(
        &self,
        name: &str,
        sha: &str,
        view: Option<&str>,
        attribution: &[Option<String>],
    ) -> Value {
        let ids: BTreeSet<_> = attribution.iter().flatten().map(String::as_str).collect();
        let mut fields = vec![("name", Value::str(name)), ("sha256", Value::str(sha))];
        fields.extend(view.map(|name| ("view", Value::str(name))));
        let differences = self.rows.iter().zip(attribution).map(|(row, id)| {
            let mut cells = row.as_array().unwrap_or_default().to_vec();
            cells.push(id.as_deref().map_or(Value::Null, Value::str));
            Value::Array(cells)
        });
        fields.extend([
            ("dispositions", Value::strings(ids)),
            ("difference_sha256", Value::str(&self.digest)),
            ("differences", Value::Array(differences.collect())),
        ]);
        Value::object(fields)
    }

    pub(super) fn review(
        &self,
        row: &mut Vec<(String, Value)>,
        pin: &DifferencePin,
        listed: &[String],
        attribute: impl FnOnce() -> Attribution,
    ) -> Vec<String> {
        if !self.matches(pin) {
            row.push((
                "reviewed_difference_sha256".into(),
                Value::str(&pin.difference_sha256),
            ));
            return vec!["the differences are not the reviewed ones".into()];
        }
        let Attribution {
            each,
            unattributed,
            ambiguous,
        } = attribute();
        let mut problems = Vec::new();
        if unattributed > 0 {
            problems.push(format!(
                "{unattributed} differences in no listed disposition's scope"
            ));
        }
        if ambiguous > 0 {
            problems.push(format!(
                "{ambiguous} differences in more than one listed scope"
            ));
        }
        for id in listed {
            if !each.iter().flatten().any(|found| found == id) {
                problems.push(format!("{id} covers none of the differences"));
            }
        }
        if unattributed + ambiguous == 0 && !pin.matches_attribution(&each) {
            problems.push("a difference is attributed other than reviewed".into());
        }
        row.push((
            "dispositions".into(),
            Value::strings(listed.iter().cloned()),
        ));
        problems
    }
}

/// One view's grade, and its unexplained differences proposed for review.
struct Graded {
    row: Value,
    status: &'static str,
    proposal: Option<Value>,
}

fn grade_view(
    rules: &Rules,
    comparison: &Comparison<'_>,
    view: View,
    found: &[Difference],
    reproduced: usize,
    case: (&str, &str),
    seek: bool,
) -> Graded {
    let (name, sha) = case;
    let observed = ObservedDifferences::new(found);
    let mut row = observed.summary(found);
    if view == View::Native
        && comparison
            .candidate
            .streams
            .iter()
            .any(|(_, p)| p.iter().any(|p| p.compat.is_some()))
    {
        row.push((
            "reproduced_by_compat".into(),
            Value::int(reproduced as i128),
        ));
    }
    if found.is_empty() {
        let status = if reproduced > 0 {
            "reproduced-by-compat"
        } else if comparison.candidate.tracks.is_empty() && comparison.candidate.error.is_some() {
            "refused-by-both"
        } else {
            "pass"
        };
        row.push(("status".into(), Value::str(status)));
        return Graded {
            row: Value::Object(row),
            status,
            proposal: None,
        };
    }
    // A file's seek cases share its hash: they are reviewed by name too.
    let reviewed = rules
        .reviewed
        .iter()
        .find(|r| r.sha256 == sha && r.view == view && (!seek || r.name == name));
    // The proposal attributes among the reviewed case's dispositions, or among all of
    // them for differences not reviewed yet (where scopes may overlap: unattributed).
    let considered: Vec<&Disposition> = rules
        .dispositions
        .iter()
        .filter(|d| {
            reviewed
                .filter(|r| observed.matches(&r.pin))
                .is_none_or(|r| r.dispositions.contains(&d.id))
        })
        .collect();
    let proposed = attribute(comparison, view, found, &considered);
    let proposal = observed.proposal(name, sha, Some(view.name()), &proposed.each);
    let problems = match reviewed {
        None => vec!["no reviewed differences".into()],
        Some(reviewed) => observed.review(&mut row, &reviewed.pin, &reviewed.dispositions, || {
            // A matching digest makes the proposal use exactly the reviewed dispositions.
            proposed
        }),
    };
    let status = if problems.is_empty() {
        "disposition"
    } else {
        row.push(("problems".into(), Value::strings(problems)));
        "fail"
    };
    row.push(("status".into(), Value::str(status)));
    Graded {
        row: Value::Object(row),
        status,
        proposal: Some(proposal),
    }
}

/// One case's row fields, overall status and review proposals.
struct CaseGrade {
    fields: Vec<(String, Value)>,
    status: String,
    proposals: Vec<Value>,
}

fn grade_case(
    options: &Options,
    format: &str,
    path: &str,
    case: (&str, &str),
    mode: Mode<'_>,
) -> Result<CaseGrade, Stop> {
    let seek = mode.seek();
    let rules = options.rules.format(format)?;
    let mut theirs = reference(
        &options.ffprobe,
        format,
        path,
        &rules.media,
        seek.map(|s| s.reference_seconds.as_str()),
        matches!(mode, Mode::Stream),
    )?;
    let mut fields = vec![
        ("ffprobe_rc".to_owned(), Value::int(theirs.code)),
        (
            "ffprobe_stderr_tail".to_owned(),
            Value::str(python::tail(&theirs.stderr, 300)),
        ),
        (
            "reference_other_packets".to_owned(),
            Value::int(theirs.other_packets),
        ),
    ];
    let mut ours = match candidate(
        options,
        format,
        path,
        mode,
        rules,
        &theirs.tracks,
        &mut fields,
    )? {
        Ok(reading) => reading,
        Err(error) => {
            fields.push(("candidate_error".into(), Value::str(error)));
            return Ok(CaseGrade {
                fields,
                status: "fail".into(),
                proposals: Vec::new(),
            });
        }
    };
    // The reader's tracks that are FFmpeg streams of types not compared.
    let ignored: usize = ours
        .streams
        .iter()
        .filter(|(s, _)| theirs.ignored.contains(s))
        .map(|(_, p)| p.len())
        .sum();
    ours.streams.retain(|(s, _)| !theirs.ignored.contains(s));
    ours.tracks.retain(|s| !theirs.ignored.contains(s));
    if ignored > 0 {
        fields.push((
            "candidate_other_packets".into(),
            Value::int(ignored as i128),
        ));
    }
    let count = |streams: Vec<(i128, usize)>| {
        Value::Array(
            streams
                .into_iter()
                .map(|(s, n)| Value::Array(vec![Value::int(s), Value::int(n as i128)]))
                .collect(),
        )
    };
    fields.push((
        "candidate_packets".into(),
        count(ours.streams.iter().map(|(s, p)| (*s, p.len())).collect()),
    ));
    fields.push((
        "reference_packets".into(),
        count(theirs.streams.iter().map(|(s, p)| (*s, p.len())).collect()),
    ));
    fields.push((
        "candidate_end".into(),
        ours.error.clone().map_or(Value::str("eof"), Value::str),
    ));
    let mut landing_difference = None;
    if seek.is_some() {
        fields.push((
            "receipt".into(),
            ours.receipt.clone().unwrap_or(Value::Null),
        ));
        fields.push((
            "reference_before_landing".into(),
            count(if format == "ogg" {
                before_landing(&ours, &mut theirs)
            } else {
                elementary_before_landing(&ours, &mut theirs, &mut landing_difference)
            }),
        ));
    }
    // After a seek the two sides may deliver different links of the same sizes, so
    // packets are aligned by where they are as well as by size.
    let by_position;
    let rules = if seek.is_some() {
        by_position = FormatRules {
            align_by: POSITION,
            apart: true,
            ..rules.clone()
        };
        &by_position
    } else {
        rules
    };
    let comparison = Comparison::new(&ours, &theirs, rules);
    let native = comparison.differences(View::Native, &rules.native);
    let compat = rules
        .compat
        .as_ref()
        .map(|view| comparison.differences(View::Compat, view));
    // A native difference the compat view does not have, the policy reproduces.
    let (unexplained, reproduced): (Vec<Difference>, Vec<Difference>) = match &compat {
        Some(compat) => native
            .into_iter()
            .partition(|d| compat.iter().any(|c| c.key() == d.key())),
        None => (native, Vec::new()),
    };
    let seeking = seek.is_some();
    let mut views = vec![(
        View::Native,
        grade_view(
            &options.rules,
            &comparison,
            View::Native,
            &unexplained,
            reproduced.len(),
            case,
            seeking,
        ),
    )];
    if let Some(compat) = &compat {
        views.push((
            View::Compat,
            grade_view(
                &options.rules,
                &comparison,
                View::Compat,
                compat,
                0,
                case,
                seeking,
            ),
        ));
    }
    let rank = |status: &str| match status {
        "fail" => 3,
        "disposition" => 2,
        "reproduced-by-compat" => 1,
        _ => 0,
    };
    let mut status = views
        .iter()
        .map(|(_, g)| g.status)
        .max_by_key(|s| rank(s))
        .unwrap_or("fail")
        .to_owned();
    if let Some(seek) = seek
        && let Err(error) = landing_check(&ours, seek)
    {
        fields.push(("landing_error".into(), Value::str(error)));
        status = "fail".into();
    }
    if let Some(error) = landing_difference {
        fields.push(("landing_frame_difference".into(), error));
        status = "fail".into();
    }
    if seek.is_some() && format != "ogg" && ours.receipt.is_some() {
        let expected = match format {
            "flac" => 0,
            "mp3" => 2,
            "aac" | "ac3" => 1,
            _ => {
                return Err(Stop::Fatal(format!(
                    "no elementary preroll rule for {format}"
                )));
            }
        };
        let actual = int(ours
            .receipt
            .as_ref()
            .and_then(|receipt| receipt.get("preroll_frames")));
        if actual != Some(expected) {
            fields.push((
                "preroll_frames_error".into(),
                Value::str(format!(
                    "expected {expected} preroll frames, got {actual:?}"
                )),
            ));
            status = "fail".into();
        }
    }
    let proposals = views
        .iter()
        .filter_map(|(_, g)| g.proposal.clone())
        .collect();
    fields.push((
        "views".into(),
        Value::Object(
            views
                .into_iter()
                .map(|(view, g)| (view.name().to_owned(), g.row))
                .collect(),
        ),
    ));
    Ok(CaseGrade {
        fields,
        status,
        proposals,
    })
}

/// A seek's landing as the reader reports and delivers it: its receipt lands at or
/// before the requested time, and the sought stream's first packet after the seek
/// starts at or before the requested time too, so a seek that lands past its target
/// fails although the comparison drops FFmpeg's packets before the reader's landing.
/// The sought stream is the FFmpeg stream of the case's track: in a chained file the
/// reader seeks the track at the same position in the link that holds the target, a
/// track of the same stream, and its times count from the start of the file.
fn landing_check(ours: &Candidate, seek: &SeekCase) -> Result<(), String> {
    let seconds = |key: &str| -> Result<Ratio, String> {
        let time = ours
            .receipt
            .as_ref()
            .and_then(|r| r.get(key))
            .and_then(Value::as_array)
            .and_then(|t| Some((int(t.first())?, int(t.get(1))?)))
            .filter(|&(_, denominator)| denominator > 0);
        time.ok_or(format!("the seek receipt has no {key} time"))
    };
    let requested = seconds("requested")?;
    let landed = seconds("landing")?;
    // a <= b for a = a.0 / a.1 and b = b.0 / b.1, both denominators positive.
    let at_or_before = |a: Ratio, b: Ratio| a.0 * b.1 <= b.0 * a.1;
    if !at_or_before(landed, requested) {
        return Err(format!(
            "lands at {}/{} s, after the requested {}/{} s",
            landed.0, landed.1, requested.0, requested.1
        ));
    }
    let track = i128::try_from(seek.track).map_err(|e| e.to_string())?;
    let stream = ours
        .stream_of_track
        .iter()
        .find(|(index, _)| *index == track)
        .map(|(_, stream)| *stream)
        .ok_or("the sought track is no FFmpeg stream")?;
    let first = packets_of(&ours.streams, stream)
        .first()
        .ok_or("the sought stream delivers no packet")?;
    let pts = first.native[PTS].ok_or("the sought stream's first packet has no time")?;
    let (numerator, denominator) = first.time_base;
    if denominator <= 0 || !at_or_before((pts * numerator, denominator), requested) {
        return Err(format!(
            "the sought stream's first packet starts at {pts} x {numerator}/{denominator} s, after the requested {}/{} s",
            requested.0, requested.1
        ));
    }
    Ok(())
}

/// Drop from each reference stream the packets FFmpeg delivers before the reader's
/// landing, and return the count dropped per stream. Where the reader has packets of a
/// stream, its first is FFmpeg's packet of the same size, starting at or before it, from
/// which the longest run of equal sizes follows (of equal runs, the most equal
/// positions, then the one leaving as many packets as the reader's); FFmpeg's packets
/// before it are dropped. Where it has none, FFmpeg's packets starting before the
/// reader's landing packet are.
fn before_landing(ours: &Candidate, theirs: &mut Reference) -> Vec<(i128, usize)> {
    let landing = ours
        .streams
        .iter()
        .filter_map(|(_, packets)| packets.first().and_then(|p| p.native[POSITION]))
        .min();
    let mut dropped = Vec::new();
    for (stream, packets) in &mut theirs.streams {
        let mine = packets_of(&ours.streams, *stream);
        let start = match mine.first().and_then(|p| p.native[POSITION]) {
            Some(first) => {
                let score = |j: usize| {
                    let pairs = mine.iter().zip(&packets[j..]);
                    let run = pairs
                        .clone()
                        .take_while(|(a, b)| a.native[SIZE] == b[SIZE])
                        .count();
                    let placed = pairs
                        .take(run)
                        .filter(|(a, b)| a.native[POSITION] == b[POSITION])
                        .count();
                    (run, placed, packets.len() - j == mine.len())
                };
                (0..packets.len())
                    .take_while(|&j| packets[j][POSITION].is_some_and(|p| p <= first))
                    .map(|j| (score(j), j))
                    .filter(|((run, _, _), _)| *run > 0)
                    .max_by_key(|(score, j)| (*score, usize::MAX - j))
                    .map_or(0, |(_, j)| j)
            }
            None => landing.map_or(0, |landing| {
                packets
                    .iter()
                    .take_while(|p| p[POSITION].is_some_and(|p| p < landing))
                    .count()
            }),
        };
        if start > 0 {
            packets.drain(..start);
            dropped.push((*stream, start));
        }
    }
    dropped
}

/// For exact elementary landings, count reference frames before the
/// candidate position. For estimates, the start itself is compared.
fn elementary_before_landing(
    ours: &Candidate,
    theirs: &mut Reference,
    difference: &mut Option<Value>,
) -> Vec<(i128, usize)> {
    let Some((stream, rows)) = ours.streams.first() else {
        return Vec::new();
    };
    let Some(position) = rows.first().and_then(|row| row.native[POSITION]) else {
        return Vec::new();
    };
    let Some((_, reference)) = theirs.streams.iter_mut().find(|(index, _)| index == stream) else {
        return Vec::new();
    };
    let basis = ours
        .receipt
        .as_ref()
        .and_then(|receipt| receipt.get("basis"))
        .and_then(Value::as_str);
    if basis.is_some_and(|basis| basis != "Exact") {
        let first = reference.first().and_then(|row| row[POSITION]);
        if first != Some(position) {
            *difference = Some(Value::object([
                ("candidate", Value::int(position)),
                ("reference", first.map_or(Value::Null, Value::int)),
            ]));
        }
        return Vec::new();
    }
    let count = reference
        .iter()
        .take_while(|row| row[POSITION].is_some_and(|at| at < position))
        .count();
    reference.drain(..count);
    if count == 0 {
        Vec::new()
    } else {
        vec![(*stream, count)]
    }
}

fn view_status(row: &Value, view: &str) -> Option<String> {
    row.get("views")
        .and_then(|v| v.get(view))
        .and_then(|v| v.get("status"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn seek_observation(row: &Value) -> Value {
    let field = |name| row.get(name).cloned().unwrap_or(Value::Null);
    Value::object([
        ("candidate_end", field("candidate_end")),
        ("candidate_packets", field("candidate_packets")),
        ("reference_packets", field("reference_packets")),
        (
            "landing_frame_difference",
            field("landing_frame_difference"),
        ),
        ("landing_error", field("landing_error")),
        (
            "difference_sha256",
            row.get("views")
                .and_then(|v| v.get("native"))
                .and_then(|v| v.get("difference_sha256"))
                .cloned()
                .unwrap_or(Value::Null),
        ),
    ])
}

/// Compare every reader row of the manifest (or those `--only` selects), appending one
/// JSON row per input to `--out` and printing one line each, then the status counts
/// per lane and view; the unexplained differences go to `OUT.differences.json`.
pub fn run(options: &Options) -> Result<(), String> {
    let manifest = json::read(&options.manifest)?;
    let vectors = manifest
        .get("vectors")
        .and_then(Value::as_array)
        .ok_or("manifest has no vectors")?;
    let only: Option<Vec<&str>> = options.only.as_deref().map(|o| o.split(',').collect());
    let mut out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&options.out)
        .map_err(|e| format!("{}: {e}", options.out.display()))?;
    let mut counts: Vec<(String, usize)> = Vec::new();
    let mut proposals = Vec::new();
    let mut failed = 0;
    let mut known_open = 0;
    let mut declared_deviations = 0;
    let text = |v: &Value, key: &str| -> Result<String, String> {
        v.get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("vector without {key}"))
    };
    let selected = |lane: &str| only.as_ref().is_some_and(|only| only.contains(&lane));
    let enable_views = |lane: &str| match &only {
        Some(_) => selected(lane),
        None => options.views_worker.is_some(),
    };
    // Variants reuse the original vector and its pin. Push uses the original
    // disposition name only after every byte-for-byte window comparison.
    let mut jobs = Vec::new();
    for vector in vectors {
        if vector.get("seek_only").is_some_and(Value::truthy) {
            continue;
        }
        let lane = text(vector, "lane")?;
        jobs.push((vector, lane.clone(), Mode::Blocking));
        if let Some((_, push)) = PUSH_LANES.iter().find(|(base, _)| *base == lane)
            && enable_views(push)
        {
            jobs.push((vector, (*push).to_owned(), Mode::Push));
        }
        if lane == "reader-ogg" && enable_views(STREAM_LANE) {
            jobs.push((vector, STREAM_LANE.to_owned(), Mode::Stream));
        }
    }
    for seek in &options.seeks {
        let vector = vectors
            .iter()
            .find(|v| v.get("name").and_then(Value::as_str) == Some(seek.input.as_str()))
            .ok_or_else(|| format!("seek {}: no vector {}", seek.name, seek.input))?;
        let base = text(vector, "lane")?;
        let lane = format!("{base}-seek");
        if !matches!(
            base.as_str(),
            "reader-ogg" | "reader-flac" | "reader-mp3" | "reader-aac" | "reader-ac3"
        ) {
            return Err(format!("seek {}: {base} has no seeking lane", seek.name));
        }
        if base != "reader-ogg" && options.views_worker.is_none() && !selected(&lane) {
            continue;
        }
        jobs.push((vector, lane, Mode::Seek(seek)));
    }
    for (v, lane, mode) in jobs {
        let Some(format) = format(&lane) else {
            continue;
        };
        let (mut name, relative, sha) = (text(v, "name")?, text(v, "path")?, text(v, "sha256")?);
        if let Some(seek) = mode.seek() {
            name.clone_from(&seek.name);
        }
        if let Some(only) = &only
            && !only.iter().any(|o| name.contains(o) || *o == lane)
        {
            continue;
        }
        let path = python::path(&options.root.join(&relative));
        let mut row = vec![
            ("lane".to_owned(), Value::str(lane.as_str())),
            ("name".to_owned(), Value::str(name.as_str())),
            ("path".to_owned(), Value::str(relative.as_str())),
            ("sha256".to_owned(), Value::str(sha.as_str())),
        ];
        let status = if !Path::new(&path).is_file() {
            "input-missing".to_owned()
        } else if crate::files::sha256(Path::new(&path))? != sha {
            "input-hash-mismatch".to_owned()
        } else {
            match grade_case(options, format, &path, (&name, &sha), mode) {
                Ok(graded) => {
                    row.extend(graded.fields);
                    proposals.extend(graded.proposals);
                    graded.status
                }
                Err(Stop::Timeout(argv)) => {
                    row.push(("argv".into(), Value::strings(argv)));
                    "timeout".to_owned()
                }
                Err(Stop::Fatal(message)) => return Err(message),
            }
        };
        let accepted = [
            "pass",
            "reproduced-by-compat",
            "disposition",
            "refused-by-both",
        ]
        .contains(&status.as_str());
        if let Some(open) = mode.seek().and_then(|seek| seek.open.as_ref()) {
            if status == "fail"
                && !row.iter().any(|(key, _)| key == "preroll_frames_error")
                && seek_observation(&Value::Object(row.clone())) == open.expected
            {
                if open.declared {
                    declared_deviations += 1;
                    row.push(("declared_deviation".into(), Value::str(&open.reason)));
                } else {
                    known_open += 1;
                    row.push(("open_case_reason".into(), Value::str(&open.reason)));
                }
            } else {
                failed += 1;
                row.push(("open_case_changed".into(), Value::Bool(true)));
            }
        } else if !accepted {
            failed += 1;
        }
        row.push(("status".into(), Value::str(status.as_str())));
        let row = Value::Object(row);
        writeln!(out, "{}", json::to_python(&row, None))
            .and_then(|()| out.flush())
            .map_err(|e| format!("{}: {e}", options.out.display()))?;
        let views: Vec<String> = ["native", "compat"]
            .iter()
            .filter_map(|view| {
                let status = view_status(&row, view)?;
                let ids = row
                    .get("views")
                    .and_then(|v| v.get(view))
                    .and_then(|v| v.get("dispositions"))
                    .and_then(Value::as_array)
                    .map(|d| d.iter().map(python::str).collect::<Vec<_>>().join(","))
                    .unwrap_or_default();
                Some(format!(
                    "{view}={status}{}{ids}",
                    if ids.is_empty() { "" } else { ":" }
                ))
            })
            .collect();
        println!("{lane} {name} {status} {}", views.join(" "));
        let mut keys = vec![format!("{lane} {status}")];
        for view in ["native", "compat"] {
            if let Some(status) = view_status(&row, view) {
                keys.push(format!("{lane} {view} {status}"));
            }
        }
        for key in keys {
            match counts.iter_mut().find(|(k, _)| *k == key) {
                Some((_, n)) => *n += 1,
                None => counts.push((key, 1)),
            }
        }
    }
    let record = options.out.with_extension("differences.json");
    let document = Value::object([
        ("schema", Value::str(DIFFERENCES_SCHEMA)),
        ("columns", Value::strings(COLUMNS)),
        ("cases", Value::Array(proposals)),
    ]);
    fs::write(&record, differences_text(&document))
        .map_err(|e| format!("{}: {e}", record.display()))?;
    counts.sort();
    for (key, n) in &counts {
        println!("COUNT {key} {n}");
    }
    if known_open > 0 {
        println!("{known_open} open seek cases reproduced their pinned differences");
    }
    if declared_deviations > 0 {
        println!(
            "{declared_deviations} declared seek deviations reproduced their pinned differences"
        );
    }
    println!("DONE");
    if failed > 0 {
        return Err(format!("{failed} reader cases failed"));
    }
    Ok(())
}

/// A differences document with one case member and one difference per line.
pub fn differences_text(document: &Value) -> String {
    let line = |value: &Value| json::to_python(value, None);
    let mut out = String::from("{\n");
    for key in ["schema", "columns"] {
        let value = document.get(key).unwrap_or(&Value::Null);
        out.push_str(&format!(" {}: {},\n", line(&Value::str(key)), line(value)));
    }
    out.push_str(" \"cases\": [");
    let cases = document
        .get("cases")
        .and_then(Value::as_array)
        .unwrap_or_default();
    for (at, case) in cases.iter().enumerate() {
        out.push_str(if at == 0 { "\n  {\n" } else { ",\n  {\n" });
        let Value::Object(members) = case else {
            continue;
        };
        let mut first = true;
        for (key, value) in members {
            out.push_str(if first { "   " } else { ",\n   " });
            first = false;
            out.push_str(&line(&Value::str(key.as_str())));
            out.push_str(": ");
            match (key.as_str(), value) {
                ("differences", Value::Array(rows)) => {
                    out.push('[');
                    for (i, row) in rows.iter().enumerate() {
                        out.push_str(if i == 0 { "\n    " } else { ",\n    " });
                        out.push_str(&line(row));
                    }
                    out.push_str("\n   ]");
                }
                _ => out.push_str(&line(value)),
            }
        }
        out.push_str("\n  }");
    }
    out.push_str(if cases.is_empty() {
        "]\n}\n"
    } else {
        "\n ]\n}\n"
    });
    out
}

#[cfg(test)]
mod tests;
