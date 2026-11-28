//! Summary of a correctness run against the declared lane selection.
//!
//! A vector is out of set only when our decoder refused it with a typed
//! Unsupported error naming a feature the lane declares refused (the crate
//! READMEs and `harness/codecs/STATUS.md`), or when it carries no stream the
//! selected decoders take (DTS without a core substream). Everything else that
//! is not a pass at both levels is a failure and is listed with its numbers;
//! known dispositions are attached, never used to drop a row.
//!
//! A row of a vector its manifest lists in `open_cases` or `open_deviations` (`"open_case": true`)
//! must fail, and is counted as `open`; it needs a disposition saying what is
//! not recovered. A listed vector that no longer fails fails the summary, so
//! the list only shrinks. A listed vector must also show exactly what
//! [`pins`](super::pins) recorded of both sides, so a difference that moves to
//! another one fails. Registered video refusals pin the input, the exact
//! disposition and picture counts. Strict video summaries require a registration
//! for every non-pass from a pinned manifest.

use std::collections::{BTreeMap, btree_map::Entry};
use std::fs;
use std::path::Path;

use crate::json::{self, Value};
use crate::python;

use super::correctness::session;
use super::pins::{PINS, Pins};

/// Summary schema written by [`summarize`].
pub const SUMMARY_SCHEMA: &str = "triergon.codecs.correctness-summary.v1";

fn declared_refusals(lane: &str) -> &'static [&'static str] {
    match lane {
        "h264" => &[
            "bit depth",
            "4:2:2",
            "4:4:4",
            "chroma",
            "lossless",
            "flexible macroblock ordering",
            "SP/SI",
            "data partitioning",
        ],
        "hevc" => &[
            "RExt",
            "range extension",
            "chroma_format",
            "bit depth",
            "persistent",
            "extended_precision",
            "high throughput",
            "cross-component",
            "implicit rdpcm",
            "explicit rdpcm",
            "transform_skip_rotation",
            "transform skip context",
            "cabac bypass alignment",
            "palette",
            "SCC",
        ],
        _ => &[],
    }
}

/// Recorded explanations, by vector name or lane; they never change a status.
fn disposition(key: &str) -> Option<&'static str> {
    Some(match key {
        "aac-sce-in-stereo.adts" => {
            "FFmpeg leaves the FR plane of SCE-only frames unwritten (stale pooled buffer); ours is silent there (harness/codecs/STATUS.md)"
        }
        "ac3" | "eac3" => {
            "AC-3/E-AC-3 dither and SPX/AHT noise: FFmpeg random generator (harness/codecs/STATUS.md)"
        }
        "test8b43.264" | "DELTAQP_A_BRCM_4.bit" => {
            "RGBA near-tie in the reference horizontal filter coefficients (harness/codecs/rgba-contract.json)"
        }
        "PICSIZE_A_Bossen_1.bit" => {
            "RGBA near-tie in the odd-width output stage (harness/codecs/rgba-contract.json)"
        }
        "01 - changing samplerate.flac"
        | "02 - increasing number of channels.flac"
        | "03 - decreasing number of channels.flac"
        | "he_mode.bit" => {
            "the stream changes sample rate or channel count; the CLI resamples later frames to the first frame's format and its device path stops at the change, while each run decodes exactly (crates/codec-flac, crates/codec-mp3)"
        }
        _ => return None,
    })
}

pub(super) const VIDEO_REFUSAL_KIND: &str = "video-grade";

/// The planar status of a decoder that reported an error and kept producing pictures.
const CONTINUED: &str = "decoder-error";

/// What a registered refusal rests on. Every one today is a feature the decoder's
/// README lists as not implemented; the specification justifies none of them.
pub(super) const UNIMPLEMENTED: &str = "unimplemented";

/// The list of a codec manifest that holds the refusals of unimplemented features.
pub(super) const REFUSALS: &str = "open_unimplemented";

/// The list that holds the refusals of streams a clause forbids. Nothing of the
/// reference is compared for them, whether it decodes the stream or refuses it too.
const JUSTIFIED: &str = "open_refusals";

/// Whether the reference decodes the refused feature (`"decodes"`) or does not
/// implement it either (`"unimplemented"`), from a refusal group's `basis` and
/// `reference`. Where it does not, what it emits is error concealment or nothing:
/// no reference for the candidate, so its picture count is not pinned.
pub(super) fn reference_decodes(group: &Value) -> Result<bool, String> {
    if text(group.get("basis")) != Some(UNIMPLEMENTED) {
        return Err(format!(
            "a registered refusal states its basis: {UNIMPLEMENTED}"
        ));
    }
    match text(group.get("reference")) {
        Some("decodes") => Ok(true),
        Some(UNIMPLEMENTED) => Ok(false),
        _ => Err(format!(
            "a registered refusal states whether the reference decodes the feature or leaves it {UNIMPLEMENTED}"
        )),
    }
}

struct VideoException<'a> {
    sha256: &'a str,
    decoder: &'a str,
    output: &'a str,
    // The candidate's pictures before its refusal, the reference's pictures, and how
    // many of the candidate's equal the reference's first ones, on both comparison
    // paths. The reference's count is `None` where it does not decode the feature.
    pictures: [Option<i128>; 3],
    error: &'a str,
    reason: &'a str,
}

type VideoRefusals<'a> = BTreeMap<(&'a str, &'a str), VideoException<'a>>;

fn video_refusals(manifest: &Value) -> Result<VideoRefusals<'_>, String> {
    let mut refusals = BTreeMap::new();
    let lists: Vec<(&str, &Value)> = [REFUSALS, JUSTIFIED]
        .into_iter()
        .filter_map(|list| Some((list, manifest.get(list)?)))
        .collect();
    if lists.is_empty() {
        return Ok(refusals);
    }
    let vectors = manifest
        .get("vectors")
        .and_then(Value::as_array)
        .ok_or("registered video refusals need pinned vectors")?;
    let groups = lists.into_iter().flat_map(|(list, groups)| {
        groups
            .as_array()
            .unwrap_or_default()
            .iter()
            .map(move |group| (list, group))
    });
    for (list, group) in groups {
        if text(group.get("kind")) != Some(VIDEO_REFUSAL_KIND) {
            continue;
        }
        let reading = |key| refusal_line(group, key);
        let (reason, error) = (reading("reason")?, reading("detail")?);
        reading("clause")?;
        let reference_decodes = list == REFUSALS && reference_decodes(group)?;
        let cases = group
            .get("cases")
            .and_then(Value::as_array)
            .filter(|cases| !cases.is_empty())
            .ok_or("registered video refusal needs cases")?;
        for case in cases {
            let id = refusal_line(case, "id")?;
            let (lane, sha256) = vectors
                .iter()
                .find_map(|vector| {
                    let lane = text(vector.get("lane"))?;
                    (text(vector.get("name")) == Some(id) && matches!(lane, "h264" | "hevc"))
                        .then_some((lane, text(vector.get("sha256"))?))
                })
                .ok_or_else(|| format!("{id}: no pinned video vector"))?;
            let pictures = case
                .get("pictures")
                .and_then(Value::as_array)
                .and_then(|array| <&[_; 3]>::try_from(array).ok())
                .and_then(|[candidate, reference, equal]| {
                    Some([
                        python::int(candidate)?,
                        python::int(reference)?,
                        python::int(equal)?,
                    ])
                })
                .filter(|[a, b, equal]| *equal >= 0 && *equal <= (*a).min(*b))
                .map(|[candidate, reference, equal]| {
                    [
                        Some(candidate),
                        reference_decodes.then_some(reference),
                        Some(equal),
                    ]
                })
                .ok_or_else(|| format!("{id}: invalid picture counts"))?;
            let decoder = refusal_line(case, "decoder")?;
            if decoder == CONTINUED && pictures[0] != pictures[2] {
                return Err(format!(
                    "{id}: a decoder that goes on after its refusal pins the pictures before it"
                ));
            }
            let expected = VideoException {
                sha256,
                decoder,
                output: refusal_line(case, "output")?,
                pictures,
                error,
                reason,
            };
            if refusals.insert((lane, id), expected).is_some() {
                return Err(format!("{id}: duplicate registered video refusal"));
            }
        }
    }
    Ok(refusals)
}

fn refusal_line<'a>(row: &'a Value, key: &str) -> Result<&'a str, String> {
    text(row.get(key))
        .filter(|line| !line.trim().is_empty() && !line.contains('\n'))
        .ok_or_else(|| format!("registered video refusal needs {key}"))
}

struct InvalidAudioSession<'a> {
    sha256: &'a str,
    reason: &'a str,
    detail: &'a str,
}

fn invalid_audio_sessions(
    manifest: &Value,
) -> Result<BTreeMap<&str, InvalidAudioSession<'_>>, String> {
    let mut refusals = BTreeMap::new();
    if let Some(groups) = manifest.get(JUSTIFIED) {
        for group in groups.as_array().ok_or("open_refusals must be an array")? {
            if text(group.get("kind")) != Some("audio-session-grade") {
                continue;
            }
            let reason = refusal_line(group, "reason")?;
            refusal_line(group, "clause")?;
            let detail = refusal_line(group, "detail")?
                .strip_prefix("invalid data: ")
                .ok_or("an invalid audio session refusal needs an invalid data detail")?;
            if refusal_line(group, "class")? != "invalid" {
                return Err("audio session refusals require the invalid class".into());
            }
            let cases = group
                .get("cases")
                .and_then(Value::as_array)
                .filter(|cases| !cases.is_empty())
                .ok_or("an audio session refusal needs cases")?;
            for case in cases {
                let id = refusal_line(case, "id")?;
                let sha256 = refusal_line(case, "sha256")?;
                if !id.starts_with("session-")
                    || sha256.len() != 64
                    || !sha256
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    || refusals
                        .insert(
                            id,
                            InvalidAudioSession {
                                sha256,
                                reason,
                                detail,
                            },
                        )
                        .is_some()
                {
                    return Err(format!("{id}: invalid or duplicate audio session refusal"));
                }
            }
        }
    }
    Ok(refusals)
}

impl InvalidAudioSession<'_> {
    fn matches(&self, row: &Value, decoder: &Value, output: &Value) -> bool {
        let diagnostic = format!("Error: Invalid({:?})", self.detail);
        let refused = |phase: &Value, count: &str| {
            text(phase.get("status")) == Some("fail")
                && phase.get("ours_rc") == Some(&Value::int(1))
                && phase.get(count) == Some(&Value::int(0))
                && text(phase.get("ours_stderr_tail")).and_then(|tail| tail.lines().last())
                    == Some(diagnostic.as_str())
        };
        text(row.get("sha256")) == Some(self.sha256)
            && row.get("open_case") != Some(&Value::Bool(true))
            && refused(decoder, "ours_pcm_bytes")
            && refused(output, "samples_ours")
    }
}

impl VideoException<'_> {
    fn matches(&self, row: &Value, decoder: &Value, output: &Value) -> bool {
        // The planar decoder that reports its refusal and decodes on: its pictures
        // after the refusal are no decode of the stream, so only the equal ones before
        // it are pinned.
        let continued = self.decoder == CONTINUED;
        let counts = |section: &Value, keys: [&str; 3]| {
            keys.into_iter()
                .zip(self.pictures)
                .enumerate()
                .all(|(side, (key, expected))| match expected {
                    None => true,
                    Some(expected) if side == 0 && continued => section
                        .get(key)
                        .and_then(python::int)
                        .is_some_and(|pictures| pictures >= expected),
                    Some(expected) => section.get(key) == Some(&Value::int(expected)),
                })
        };
        let planar = if self.decoder == "ffmpeg-refused" {
            // Unframed output has no planar picture boundary. Both byte counts
            // must be zero. RGBA still counts complete pictures below.
            decoder.get("ours_bytes") == Some(&Value::int(0))
                && decoder.get("ffmpeg_bytes") == Some(&Value::int(0))
        } else {
            counts(decoder, ["frames_ours", "frames_ref", "frames_equal"])
        };
        text(row.get("sha256")) == Some(self.sha256)
            && !row.get("open_case").is_some_and(Value::truthy)
            && text(decoder.get("status")) == Some(self.decoder)
            && text(output.get("status")) == Some(self.output)
            && planar
            && counts(output, ["pictures_ours", "pictures_ref", "pictures_equal"])
            && decoder
                .get("ours_errors")
                .and_then(Value::as_array)
                .unwrap_or_default()
                .iter()
                .filter_map(|row| text(row.get("error")))
                .any(|error| error.contains(self.error))
    }
}

fn empty() -> Value {
    Value::Object(Vec::new())
}

fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.get(key)
}

fn text(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

/// The declared refusals a row's decoder errors name.
fn refusal(row: &Value, lane: &str) -> Vec<&'static str> {
    let empty = empty();
    let decoder = get(row, "decoder").unwrap_or(&empty);
    let errors = get(decoder, "ours_errors")
        .cloned()
        .unwrap_or(Value::Array(Vec::new()));
    let tail = text(get(decoder, "ours_stderr_tail")).unwrap_or_default();
    let all = format!("{}{tail}", json::to_python(&errors, None)).to_lowercase();
    declared_refusals(lane)
        .iter()
        .copied()
        .filter(|k| all.contains(&k.to_lowercase()))
        .collect()
}

/// Both video references must have produced usable pictures. Older reports have
/// frame counts and exits but omit some of the trailing byte counts.
fn complete_reference(section: &Value, count: &str, exit: &str, tail: &str) -> bool {
    section
        .get(count)
        .and_then(python::int)
        .is_some_and(|n| n > 0)
        && section.get(exit).and_then(python::int) == Some(0)
        && [tail, "ours_partial_bytes"]
            .iter()
            .all(|key| section.get(key).is_none_or(|n| python::equals_int(n, 0)))
}

fn video_allows_refusal(decoder: &Value, output: &Value) -> bool {
    let pictures = output.get("pictures_ours").and_then(python::int);
    let code = output.get("ours_rc").and_then(python::int);
    let no_output = pictures == Some(0) && matches!(code, Some(0 | 1));
    let exact_output = code == Some(0)
        && text(output.get("status")) == Some("pass")
        && pictures == output.get("pictures_ref").and_then(python::int)
        && pictures == output.get("pictures_equal").and_then(python::int);
    complete_reference(decoder, "frames_ref", "ffmpeg_rc", "ffmpeg_partial_bytes")
        && complete_reference(
            output,
            "pictures_ref",
            "reference_rc",
            "reference_partial_bytes",
        )
        && decoder.get("frames_ours").and_then(python::int) == Some(0)
        && matches!(decoder.get("ours_rc").and_then(python::int), Some(0 | 1))
        && (no_output || exact_output)
}

fn classify(row: &Value, lane: &str) -> String {
    let empty = empty();
    let decoder = get(row, "decoder").unwrap_or(&empty);
    let output = get(row, "output").unwrap_or(&empty);
    let ds = get(decoder, "status").or_else(|| get(row, "status"));
    let os = get(output, "status");
    let is = |v: Option<&Value>, s: &str| text(v) == Some(s);
    if super::correctness::output_only_lane(lane) {
        return if is(os, "pass") { "pass" } else { "FAIL" }.into();
    }
    if super::correctness::decoder_only_lane(lane) {
        return if is(ds, "pass") { "pass" } else { "FAIL" }.into();
    }
    let os_none = matches!(os, None | Some(Value::Null));
    if is(ds, "ffmpeg-refused") && (is(os, "reference-produced-nothing") || os_none) {
        // ours_frames counts every non-error JSON line, the example's summary included.
        let typed = get(decoder, "ours_errors")
            .and_then(Value::as_array)
            .unwrap_or_default()
            .iter()
            .any(|e| json::to_python(e, None).contains("nsupported"));
        let frames = get(decoder, "ours_frames").map_or(0.0, |v| v.as_f64().unwrap_or(0.0));
        return if typed || frames <= 1.0 {
            "refused-by-both".into()
        } else {
            "ffmpeg-refused-ours-decoded".into()
        };
    }
    let info = get(decoder, "ours_info").unwrap_or(&empty);
    let zero = |v: Option<&Value>| v.is_some_and(|v| python::equals_int(v, 0));
    if lane == "dts"
        && zero(get(info, "frames"))
        && zero(get(decoder, "ours_rc"))
        && !get(info, "errors").is_some_and(Value::truthy)
    {
        return "out-of-set (no core substream)".into();
    }
    if is(ds, "refused-unsupported") || is(ds, "fail") {
        let named = refusal(row, lane);
        if !named.is_empty() && video_allows_refusal(decoder, output) {
            return format!("out-of-set (typed refusal: {})", named.join(", "));
        }
    }
    if is(ds, "pass") && is(os, "pass") {
        return "pass".into();
    }
    "FAIL".into()
}

fn numbers(section: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .filter_map(|&k| {
                get(section, k)
                    .filter(|v| !matches!(v, Value::Null))
                    .map(|v| (k.to_owned(), v.clone()))
            })
            .collect(),
    )
}

/// The class of a row: [`classify`]'s, or `open` for a listed open case that
/// fails, a stream neither decoder decodes included. A listed case that does not
/// fail is returned as `Err` with its class.
fn class_of(row: &Value, lane: &str) -> Result<String, String> {
    let c = classify(row, lane);
    if !get(row, "open_case").is_some_and(Value::truthy) {
        Ok(c)
    } else if c == "FAIL" || c == "refused-by-both" {
        Ok("open".into())
    } else {
        Err(c)
    }
}

/// How a manifest lists an open vector: its one-line reading.
struct Listed<'a> {
    reading: &'a str,
}

/// The manifest a lane's vectors and their deviations are listed in.
fn manifest_of(lane: &str) -> &'static str {
    super::correctness::variant_manifest(lane).unwrap_or(super::derived::MANIFEST)
}

fn deviation_cases(document: &Value) -> impl Iterator<Item = (&Value, &str)> {
    super::correctness::deviations(document).flat_map(|(_, deviation)| {
        deviation
            .get("cases")
            .and_then(Value::as_array)
            .unwrap_or_default()
            .iter()
            .filter_map(move |case| Some((deviation, case.as_str()?)))
    })
}

fn listing_of<'a>(
    documents: &'a mut BTreeMap<&'static str, Value>,
    lane: &str,
    name: &str,
) -> Result<Option<Listed<'a>>, String> {
    let path = manifest_of(lane);
    let document = match documents.entry(path) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(json::read(&crate::root().join(path))?),
    };
    if let Some((deviation, _)) = deviation_cases(document).find(|(_, case)| *case == name) {
        // A deviation's reading, or what a policy difference leaves undecided.
        return ["reading", "policy"]
            .iter()
            .find_map(|key| deviation.get(key).and_then(Value::as_str))
            .map(|reading| Some(Listed { reading }))
            .ok_or_else(|| format!("{path}: {name} needs a deviation reading"));
    }
    let open = document
        .get("open_cases")
        .and_then(Value::as_array)
        .is_some_and(|cases| cases.iter().any(|case| case.as_str() == Some(name)));
    let reading = document
        .get("open_case_readings")
        .and_then(|readings| readings.get(name))
        .and_then(Value::as_str)
        .filter(|reading| !reading.trim().is_empty() && !reading.contains('\n'));
    match reading {
        Some(reading) if open => Ok(Some(Listed { reading })),
        // An open case of a base lane without a reading in the manifest keeps the
        // disposition recorded for its vector or lane.
        _ if super::correctness::variant_manifest(lane).is_none() && lane != "flac" => Ok(None),
        _ => Err(format!(
            "{path}: {name} needs a registered open-case disposition"
        )),
    }
}

/// Whether `manifest` still lists `name` under `open_deviations` or `open_cases`.
fn lists(manifest: &str, name: &str) -> Result<bool, String> {
    let document = json::read(&crate::root().join(manifest))?;
    Ok(deviation_cases(&document).any(|(_, case)| case == name)
        || document
            .get("open_cases")
            .and_then(Value::as_array)
            .is_some_and(|cases| cases.iter().any(|case| case.as_str() == Some(name))))
}

/// `summarize RUN.jsonl OUT.json`: classify every row, write the summary and
/// print the per-lane counts and each failure. Fails when a listed open case
/// does not fail or has no disposition, when a listed vector's row differs from
/// its pin, and with `require_pass` when any other vector fails, after writing the
/// summary. With `record_pins` the listed vectors of the run are recorded in
/// [`PINS`] instead of compared with it, and the pins of vectors no manifest lists
/// any more are dropped.
pub fn summarize(
    run: &str,
    out: &Path,
    require_pass: bool,
    record_pins: bool,
) -> Result<(), String> {
    let pins = Pins::load(&crate::root())?;
    summarize_with(run, out, require_pass, record_pins, Some(pins))
}

/// [`summarize`] against the given pins; without any, listed vectors are not pinned.
fn summarize_with(
    run: &str,
    out: &Path,
    require_pass: bool,
    record_pins: bool,
    mut pins: Option<Pins>,
) -> Result<(), String> {
    let source = fs::read_to_string(run).map_err(|e| format!("{run}: {e}"))?;
    let mut rows = Vec::new();
    for line in python::splitlines(&source) {
        rows.push(python::loads(line).ok_or_else(|| format!("{run}: not a JSON row"))?);
    }
    let mut per_lane: Vec<(String, Vec<(String, i64)>)> = Vec::new();
    let mut failures = Vec::new();
    let mut listed = Vec::new();
    let mut closed = Vec::new();
    let mut changed = Vec::new();
    let mut moved = Vec::new();
    let mut variant_manifests = BTreeMap::new();
    let target = super::memory::gate_target()?;
    let session_manifest = if rows
        .iter()
        .any(|row| text(get(row, "lane")).is_some_and(|lane| lane.starts_with("session-")))
    {
        json::read(Path::new(session::CASES))?
    } else {
        Value::Null
    };
    let session_refusals = session::registered_refusals(&session_manifest)?;
    let invalid_audio = invalid_audio_sessions(&session_manifest)?;
    let video_manifest = if rows
        .iter()
        .any(|row| matches!(text(get(row, "lane")), Some("h264" | "hevc")))
    {
        json::read(&crate::root().join(super::derived::MANIFEST))?
    } else {
        Value::Null
    };
    let video_refusals = video_refusals(&video_manifest)?;
    for row in &rows {
        let lane = text(get(row, "lane")).ok_or("row without lane")?.to_owned();
        let name = get(row, "name").cloned().unwrap_or(Value::Null);
        let empty = empty();
        let decoder = get(row, "decoder").unwrap_or(&empty);
        let output = get(row, "output").unwrap_or(&empty);
        let video = matches!(lane.as_str(), "h264" | "hevc");
        let expected = video_refusals.get(&(lane.as_str(), name.as_str().unwrap_or_default()));
        let session_refusal = session_refusals
            .get(name.as_str().unwrap_or_default())
            .filter(|_| matches!(lane.as_str(), "session-h264" | "session-hevc"));
        let audio_refusal = invalid_audio
            .get(name.as_str().unwrap_or_default())
            .filter(|_| lane.starts_with("session-"));
        let mut reading = None;
        let c = if let Some(refusal) = audio_refusal {
            if refusal.matches(row, decoder, output) {
                "registered refusal".into()
            } else {
                changed.push(format!(
                    "{} (expected invalid audio session: {})",
                    python::str(&name),
                    refusal.detail
                ));
                "FAIL".into()
            }
        } else if let Some(refusal) = session_refusal {
            if refusal.matches(row, decoder, output) {
                "registered refusal".into()
            } else {
                changed.push(format!(
                    "{} (expected {})",
                    python::str(&name),
                    refusal.reason
                ));
                "FAIL".into()
            }
        } else if let Some(expected) = expected {
            if expected.matches(row, decoder, output) {
                "registered refusal".into()
            } else {
                changed.push(format!(
                    "{} (expected input {}, {} / {} and {:?} candidate / reference / equal pictures; an unpinned count is None)",
                    python::str(&name),
                    expected.sha256,
                    expected.decoder,
                    expected.output,
                    expected.pictures,
                ));
                "FAIL".into()
            }
        } else {
            let class = class_of(row, &lane).unwrap_or_else(|c| {
                closed.push(format!("{} ({c})", python::str(&name)));
                c
            });
            if require_pass
                && video
                && text(get(row, "sha256")).is_some()
                && !matches!(class.as_str(), "pass" | "open")
            {
                "FAIL".into()
            } else if class == "open" {
                let name = name.as_str().unwrap_or_default();
                let manifest = manifest_of(&lane);
                let pinned = match &mut pins {
                    None => true,
                    Some(pins) if record_pins => {
                        pins.record(manifest, &lane, name, row, target);
                        true
                    }
                    Some(pins) => match pins.check(manifest, &lane, name, row, target) {
                        Ok(note) => {
                            if let Some(note) = note {
                                println!("NOTE {note}");
                            }
                            true
                        }
                        Err(differences) => {
                            moved.extend(differences);
                            false
                        }
                    },
                };
                reading =
                    listing_of(&mut variant_manifests, &lane, name)?.map(|listing| listing.reading);
                if pinned { class } else { "FAIL".into() }
            } else {
                class
            }
        };
        let class = c.split(" (").next().unwrap_or_default().to_owned();
        let at = per_lane
            .iter()
            .position(|(l, _)| *l == lane)
            .unwrap_or_else(|| {
                per_lane.push((lane.clone(), Vec::new()));
                per_lane.len() - 1
            });
        let counts = &mut per_lane[at].1;
        match counts.iter_mut().find(|(k, _)| *k == class) {
            Some(slot) => slot.1 += 1,
            None => counts.push((class, 1)),
        }
        let status = |v: &Value| get(v, "status").cloned().unwrap_or(Value::Null);
        if c == "FAIL" || c == "open" {
            let disposition = expected
                .map(|expected| expected.reason)
                .or(reading)
                .or_else(|| text(Some(&name)).and_then(disposition))
                .or_else(|| disposition(&lane));
            if c == "open" && disposition.is_none() {
                return Err(format!(
                    "open case {} has no disposition",
                    python::str(&name)
                ));
            }
            failures.push(Value::object([
                ("lane", Value::str(lane.as_str())),
                ("name", name.clone()),
                ("decoder", status(decoder)),
                ("output", status(output)),
                (
                    "decoder_numbers",
                    numbers(
                        decoder,
                        &[
                            "frames_ref",
                            "frames_ours",
                            "frames_equal",
                            "first_diff",
                            "worst_rms",
                            "worst_abs",
                            "ffmpeg_samples",
                            "ours_samples",
                        ],
                    ),
                ),
                (
                    "output_numbers",
                    numbers(
                        output,
                        &[
                            "pictures_ref",
                            "pictures_ours",
                            "pictures_equal",
                            "differing_pictures",
                            "max_abs",
                            "first_diff",
                            "max_abs_lsb",
                            "differing_samples",
                            "samples_ours",
                            "samples_ref",
                        ],
                    ),
                ),
                ("disposition", disposition.map_or(Value::Null, Value::str)),
                ("open_case", Value::Bool(c == "open")),
            ]));
        }
        let refusal_reason = audio_refusal
            .map(|refusal| refusal.reason)
            .or_else(|| session_refusal.map(|refusal| refusal.reason))
            .or_else(|| expected.map(|refusal| refusal.reason));
        let mut listed_row = vec![
            ("lane", Value::str(lane.as_str())),
            ("name", name),
            ("sha256", get(row, "sha256").cloned().unwrap_or(Value::Null)),
            ("classification", Value::str(c)),
            ("decoder", status(decoder)),
            ("output", status(output)),
        ];
        if let Some(reason) = refusal_reason {
            listed_row.push(("refusal_reason", Value::str(reason)));
        }
        listed.push(Value::object(listed_row));
    }
    per_lane.sort_by(|a, b| a.0.cmp(&b.0));
    let counts = |c: &[(String, i64)]| {
        Value::Object(c.iter().map(|(k, n)| (k.clone(), Value::int(*n))).collect())
    };
    let summary = Value::object([
        ("schema", Value::str(SUMMARY_SCHEMA)),
        ("run", Value::str(run)),
        ("vectors", Value::int(rows.len() as i64)),
        (
            "per_lane",
            Value::Object(
                per_lane
                    .iter()
                    .map(|(l, c)| (l.clone(), counts(c)))
                    .collect(),
            ),
        ),
        ("failures", Value::Array(failures.clone())),
        ("rows", Value::Array(listed)),
    ]);
    fs::write(out, json::to_python(&summary, Some(1)) + "\n")
        .map_err(|e| format!("{}: {e}", out.display()))?;
    for (lane, c) in &per_lane {
        println!("{lane} {}", python::repr(&counts(c)));
    }
    for f in &failures {
        let numbers = get(f, "output_numbers").cloned().unwrap_or(Value::Null);
        let worst = get(&numbers, "max_abs")
            .or_else(|| get(&numbers, "max_abs_lsb"))
            .cloned()
            .unwrap_or(Value::Null);
        let disposition: String = text(get(f, "disposition"))
            .unwrap_or_default()
            .chars()
            .take(60)
            .collect();
        let field = |k: &str| python::str(get(f, k).unwrap_or(&Value::Null));
        let open = get(f, "open_case").is_some_and(Value::truthy);
        println!(
            "{} {} {} {} {} {} {disposition}",
            if open { "OPEN" } else { "FAIL" },
            field("lane"),
            field("name"),
            field("decoder"),
            field("output"),
            python::str(&worst),
        );
    }
    if record_pins && let Some(pins) = &mut pins {
        let recorded: Vec<(String, String)> = pins
            .recorded()
            .map(|(manifest, _, name)| (manifest.to_owned(), name.to_owned()))
            .collect();
        let mut gone = Vec::new();
        for (manifest, name) in recorded {
            if !lists(&manifest, &name)? {
                gone.push((manifest, name));
            }
        }
        pins.retain(|manifest, name| !gone.iter().any(|(m, n)| m == manifest && n == name));
        pins.write()?;
        println!("recorded {} pins in {PINS}", pins.recorded().count());
    }
    if !changed.is_empty() {
        return Err(format!(
            "registered refusal dispositions changed: {}",
            changed.join(", ")
        ));
    }
    if !moved.is_empty() {
        return Err(format!(
            "listed vectors differ from their pins in {PINS}:\n{}",
            moved.join("\n")
        ));
    }
    if !closed.is_empty() {
        return Err(format!(
            "listed open cases no longer fail; remove them from the manifest's open_cases: {}",
            closed.join(", ")
        ));
    }
    let failed: Vec<String> = failures
        .iter()
        .filter(|f| !get(f, "open_case").is_some_and(Value::truthy))
        .map(|f| python::str(get(f, "name").unwrap_or(&Value::Null)))
        .collect();
    if require_pass && !failed.is_empty() {
        return Err(format!(
            "{} vectors fail and are not listed open cases: {}",
            failed.len(),
            failed.join(", ")
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(text: &str) -> Value {
        json::parse(text).unwrap()
    }

    #[test]
    fn registered_audio_refusal_requires_both_outputs_to_refuse_without_pcm() {
        let refusal = InvalidAudioSession {
            sha256: "pinned input",
            reason: "invalid channel element",
            detail: "unexpected channel element",
        };
        let run = row(r#"{"sha256":"pinned input"}"#);
        let decode = row(
            r#"{"status":"fail","ours_rc":1,"ours_pcm_bytes":0,"ours_stderr_tail":"Error: Invalid(\"unexpected channel element\")\n"}"#,
        );
        let device = |samples, diagnostic| {
            Value::object([
                ("status", Value::str("fail")),
                ("ours_rc", Value::int(1)),
                ("samples_ours", Value::int(samples)),
                ("ours_stderr_tail", Value::str(diagnostic)),
            ])
        };
        let diagnostic = "Error: Invalid(\"unexpected channel element\")\n";
        assert!(refusal.matches(&run, &decode, &device(0, diagnostic)));
        assert!(!refusal.matches(&run, &decode, &device(1, diagnostic)));
        assert!(!refusal.matches(&run, &decode, &device(0, "unrelated refusal")));
    }

    #[test]
    fn classifies_refusals_and_failures() {
        assert_eq!(
            classify(
                &row(r#"{"decoder":{"status":"pass"}}"#),
                "aac-container-priming"
            ),
            "pass"
        );
        assert_eq!(
            classify(&row(r#"{"decoder":{"status":"pass"}}"#), "aac-mov"),
            "pass"
        );
        assert_eq!(
            classify(
                &row(r#"{"decoder":{"status":"ffmpeg-refused"}}"#),
                "aac-mov"
            ),
            "FAIL"
        );
        assert_eq!(
            classify(
                &row(
                    r#"{"decoder": {"status": "ffmpeg-refused", "ours_errors": [], "ours_frames": 3}, "output": {"status": "reference-produced-nothing"}}"#
                ),
                "h264"
            ),
            "ffmpeg-refused-ours-decoded"
        );
        assert_eq!(
            classify(
                &row(
                    r#"{"decoder": {"status": "refused-unsupported", "frames_ref": 1, "frames_ours": 0, "ffmpeg_rc": 0, "ours_rc": 1, "ours_errors": [{"error": "Unsupported 4:2:2 Chroma"}]}, "output": {"status": "fail", "pictures_ref": 1, "pictures_ours": 0, "reference_rc": 0, "ours_rc": 0}}"#
                ),
                "h264"
            ),
            "out-of-set (typed refusal: 4:2:2, chroma)"
        );
        assert_eq!(
            classify(
                &row(
                    r#"{"decoder": {"status": "fail", "ours_rc": 0, "ours_info": {"frames": 0}}, "output": {"status": "pass"}}"#
                ),
                "dts"
            ),
            "out-of-set (no core substream)"
        );
        assert_eq!(
            classify(&row(r#"{"status": "input-hash-mismatch"}"#), "aac"),
            "FAIL"
        );
    }

    #[test]
    fn older_refusal_rows_require_a_successful_nonempty_planar_reference() {
        for (count, code, expected) in [
            (1, 0, "out-of-set (typed refusal: bit depth)"),
            (0, 0, "FAIL"),
            (1, 3, "FAIL"),
        ] {
            let input = row(&format!(
                r#"{{"decoder":{{"status":"refused-unsupported","frames_ref":{count},
                "ffmpeg_rc":{code},"frames_ours":0,"ours_rc":1,"ours_errors":[{{"error":"unsupported bit depth"}}]}},
                "output":{{"status":"fail","pictures_ref":1,"pictures_ours":0,"reference_rc":0,"ours_rc":0}}}}"#
            ));
            assert_eq!(classify(&input, "hevc"), expected);
        }
    }

    #[test]
    fn open_cases_must_keep_failing() {
        let open =
            r#"{"open_case": true, "decoder": {"status": "fail"}, "output": {"status": "pass"}}"#;
        assert_eq!(class_of(&row(open), "aac").unwrap(), "open");
        let passing =
            r#"{"open_case": true, "decoder": {"status": "pass"}, "output": {"status": "pass"}}"#;
        assert_eq!(class_of(&row(passing), "aac").unwrap_err(), "pass");
        let unlisted = r#"{"decoder": {"status": "fail"}, "output": {"status": "pass"}}"#;
        assert_eq!(class_of(&row(unlisted), "aac").unwrap(), "FAIL");
        let neither = r#"{"open_case": true, "decoder": {"status": "ffmpeg-refused", "ours_errors": [], "ours_frames": 1},
            "output": {"status": "reference-produced-nothing"}}"#;
        assert_eq!(class_of(&row(neither), "hevc").unwrap(), "open");
    }

    #[test]
    fn video_registrations_match_the_pinned_manifest() {
        let manifest = row(include_str!(
            "../../../harness/codecs/correctness-manifest.json"
        ));
        let registered = video_refusals(&manifest).unwrap();
        // 35 refusals of features not implemented, and one stream the standard forbids.
        assert_eq!(registered.len(), 36);
        assert_eq!(
            registered
                .keys()
                .filter(|(lane, _)| *lane == "h264")
                .count(),
            24
        );
        assert_eq!(
            registered
                .keys()
                .filter(|(lane, _)| *lane == "hevc")
                .count(),
            12
        );
        // The forbidden stream pins no picture of the reference.
        assert_eq!(
            registered[&("hevc", "EXT_A_ericsson_3.bit")].pictures,
            [Some(0), None, Some(0)]
        );
    }

    #[test]
    fn strict_video_summary_requires_the_registered_result() {
        let dir = crate::files::scratch("summary-video");
        fs::create_dir_all(&dir).unwrap();
        let run = dir.join("run.jsonl");
        let out = dir.join("summary.json");
        let manifest = json::read(&crate::root().join(super::super::derived::MANIFEST)).unwrap();
        let registered_cases = video_refusals(&manifest).unwrap();
        let pin = registered_cases[&("h264", "FM1_FT_E.264")].sha256;
        let registered = r#"{"lane":"h264","name":"FM1_FT_E.264","sha256":"PIN",
            "decoder":{"status":"decoder-error","frames_ours":119,"frames_ref":305,
            "frames_equal":119,"ours_errors":[{"error":"unsupported: flexible macroblock ordering"}]},
            "output":{"status":"fail","pictures_ours":119,"pictures_ref":305,"pictures_equal":119}}"#
            .replace('\n', "")
            .replace("PIN", pin);
        fs::write(&run, &registered).unwrap();
        summarize(run.to_str().unwrap(), &out, true, false).unwrap();
        for changed in [
            registered.replace(pin, "wrong-input"),
            registered.replace("decoder-error", "failed-exit"),
            registered.replace("\"frames_ours\":119", "\"frames_ours\":118"),
            registered.replace("\"pictures_equal\":119", "\"pictures_equal\":118"),
        ] {
            fs::write(&run, changed).unwrap();
            let error = summarize(run.to_str().unwrap(), &out, true, false).unwrap_err();
            assert!(
                error.contains("registered refusal dispositions changed"),
                "{error}"
            );
        }
        let unregistered = r#"{"lane":"h264","name":"new.264","sha256":"pin",
            "decoder":{"status":"ffmpeg-refused","ours_frames":1},
            "output":{"status":"reference-produced-nothing"}}"#
            .replace('\n', "");
        fs::write(&run, unregistered).unwrap();
        let error = summarize(run.to_str().unwrap(), &out, true, false).unwrap_err();
        assert!(error.contains("new.264"), "{error}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn summary_fails_when_an_open_case_passes() {
        let dir = std::env::temp_dir().join(format!("summary-open-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let run = dir.join("run.jsonl");
        let out = dir.join("summary.json");
        let line = |status: &str| {
            format!(
                r#"{{"lane": "aac", "name": "aac-sce-in-stereo.adts", "open_case": true, "decoder": {{"status": "{status}"}}, "output": {{"status": "pass"}}}}"#
            )
        };
        fs::write(&run, line("fail") + "\n").unwrap();
        summarize_with(run.to_str().unwrap(), &out, true, false, None).unwrap();
        let unpinned = summarize(run.to_str().unwrap(), &out, true, false).unwrap_err();
        assert!(unpinned.contains("has no pin"), "{unpinned}");
        fs::write(&run, line("pass") + "\n").unwrap();
        let error = summarize(run.to_str().unwrap(), &out, false, false).unwrap_err();
        assert!(error.contains("no longer fail"), "{error}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn require_pass_fails_on_an_unlisted_failure() {
        let dir = std::env::temp_dir().join(format!("summary-require-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let run = dir.join("run.jsonl");
        let out = dir.join("summary.json");
        let line = |status: &str| {
            format!(
                r#"{{"lane": "dts", "name": "dts.core.dts", "decoder": {{"status": "{status}"}}, "output": {{"status": "pass"}}}}"#
            )
        };
        fs::write(&run, line("fail") + "\n").unwrap();
        summarize(run.to_str().unwrap(), &out, false, false).unwrap();
        let error = summarize(run.to_str().unwrap(), &out, true, false).unwrap_err();
        assert!(error.contains("dts.core.dts"), "{error}");
        fs::write(&run, line("pass") + "\n").unwrap();
        summarize(run.to_str().unwrap(), &out, true, false).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
