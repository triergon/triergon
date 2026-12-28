"""Input and operation matrices for playback source and media-clock views."""

import hashlib
import re
from functools import cache
from pathlib import Path


def inherited(manifest, feature):
    document = manifest(feature)
    directory = Path(document.get("directory", "."))
    for case in document["cases"]:
        if feature == "matroska-startup-seek":
            file, pin = case["source"], case["source_sha256"]
        else:
            file, pin = str(directory / case["file"]), case["sha256"]
        media = {"file": file, "sha256": pin, "rights": case["rights"]}
        if "licence" in case:
            media["licence"] = case["licence"]
        yield case, media


@cache
def prepared_inputs(root):
    lines = (root / "harness/view-corpora/prepared-inputs.tsv").read_text().splitlines()
    pins = dict(line.split("\t") for line in lines)
    if len(pins) != len(lines):
        raise ValueError("duplicate path in the prepared input inventory")
    return pins


def authored(root, path):
    file = path.relative_to(root).as_posix()
    pin = prepared_inputs(root).get(file) if file.startswith(".research/") else None
    if pin is None:
        with path.open("rb") as stream:
            pin = hashlib.file_digest(stream, "sha256").hexdigest()
    return {"file": file, "sha256": pin, "rights": "authored-synthetic"}


def row(id, media, arguments):
    return {"id": id, "profile": arguments[0], **media, "arguments": arguments}


def cases(root, manifest, feature):
    fixtures = root / "crates/playback/tests/fixtures"
    ts = fixtures / "ts"
    source = []
    clocks = []
    for name in ("mp4-forward", "matroska-startup-seek", "ts-program"):
        for case, media in inherited(manifest, name):
            id = case["id"]
            if name == "matroska-startup-seek":
                args = ["matroska"]
            elif name == "ts-program":
                width, pids = case["arguments"][0].split(":")
                # The replay is exercised by the separately indexed M2TS source.
                if id == "m2ts-replay-avc-aac-00-program":
                    continue
                args = [width, ",".join(item.split("=")[0] for item in pids.split(","))]
            else:
                args = ["mp4" if case["arguments"] == ["regular"] else "mp4-progressive"]
                if re.search(r"ctts|cts|edit|priming|tail-trim|late-track|unknown-clock",
                             Path(media["file"]).name):
                    clocks.append(row(id, media, [*args, "clock"]))
            source.append(row(f"{name}-{id}", media, args))
    for path in sorted((fixtures / "progressive").glob("*.mp4")):
        source.append(row(f"progressive-{path.stem}", authored(root, path), ["mp4-progressive"]))
    for path in sorted(ts.iterdir()):
        mode = {".ts": "ts188", ".m2ts": "m2ts192"}.get(path.suffix)
        if mode:
            source.append(row(f"source-{path.stem}", authored(root, path), [mode]))

    first, second = [authored(root, ts / f"hls-contiguous-part-{part}.ts") for part in ("a", "b")]
    entity = row("ts-contiguous-entities", first,
                 ["ts-entities", str(ts.relative_to(root)), Path(second["file"]).name])
    entity["entities"] = [{k: media[k] for k in ("file", "sha256")} for media in (first, second)]
    source.append(entity)
    for name in ("bad-ctts-count-mismatch.mov", "bad-stts-count-mismatch.mov"):
        path = root / "crates/isobmff/tests/fixtures" / name
        media = authored(root, path)
        for layout in ("mp4", "mp4-timing-policy"):
            label = f"{layout}-{path.stem}"
            source.append(row(label, media, [layout]))
            clocks.append(row(label, media, [layout, "clock"]))

    for group, paths in (
        (fixtures / "raw-video", ("avc-80x48.h264", "avc-short.h264")),
        (root / "crates/framing/fixtures/raw-annex-b",
         ("avc-aud0.h264", "avc-aud1.h264", "hevc-aud0.hevc", "hevc-aud1.hevc", "hevc-eos.hevc")),
    ):
        for name in paths:
            path = group / name
            mode = "raw-avc" if path.suffix == ".h264" else "raw-hevc"
            source.append(row(f"raw-{path.stem}", authored(root, path), [mode]))
    if feature == "mp4-source-clock":
        return clocks

    # Reuse the first representative of identical input and operation only. The
    # ordered-entity case carries its companion in the identity.
    seen = set()
    unique = []
    for case in source:
        identity = (case["sha256"], tuple(case["arguments"]),
                    tuple(part["sha256"] for part in case.get("entities", ())))
        if identity in seen:
            continue
        seen.add(identity)
        unique.append(case)
    return unique


def delivery(load):
    files = []
    for row in load("mp4-forward")["cases"]:
        fields = ("id", "file", "sha256", "rights", "arguments")
        files.append({key: row[key] for key in fields})
    for row in load("matroska-startup-seek")["cases"]:
        fields = ("id", "sha256", "rights", "source", "source_sha256")
        files.append({**{key: row[key] for key in fields},
                      "file": str(Path(".research/startup-seek-fixtures") / row["file"]),
                      "arguments": ["matroska"]})
    for form in ("fifo", "ready", "pump"):
        for row in files:
            id = f"{form}-{row['id']}"
            fields = ("file", "sha256", "rights")
            source = {key: row[key] for key in ("source", "source_sha256") if key in row}
            yield {"id": id, "profile": id, **{key: row[key] for key in fields}, **source,
                   "arguments": [form, *row["arguments"]]}


ENCODED_INDEX = (
    "forward-aac-priming.mp4", "forward-aac-tail-trim.mp4",
    "forward-aac-fractional-edit.mp4", "forward-avc-empty-edit.mp4",
    "encoded-avc-aac-native-seek.mp4", "forward-avc-empty-edit-trimmed.mp4",
    "encoded-avc-aac-indexed-seek.mp4",
)
TERMINAL_MOVIES = (
    "bad-chunk-offset-outside-source.mov", "bad-truncate-final-byte.mov", "bad-zero-timescale.mov",
    "encoded-avc-aac-front.mp4", "encoded-hevc-aac-front.mp4", "f-ctts-v1.mp4",
    "f-description-change.mp4", "f-explicit.mp4", "f-multitrack.mp4", "f-no-second-tfdt.mp4",
    "r-ctts-v1.mov", "r-description-change.mov", "r-edits-repeat.mov", "r-end-co64.mov",
    "r-front-stco.mov", "r-multiple-mdats.mov", "r-multitrack.mov", "r-negative-cts.mov",
    "r-subtitle-tx3g.mov",
)
TERMINAL_CONTROLS = (
    "empty-at-end", "empty-plus-one-byte", "empty-plus31opaque", "empty-plus32771opaque",
    "short-before-empty", "empty-before-two-nonempty", "one-empty-between-nonempty",
    "two-nonempty-then-empty",
)


def terminal_cases(root, path, label, seekable):
    media = authored(root, path)
    for size in ("known", "unknown"):
        for window in ("1", "7", "4096"):
            for grant in ("1", "4096"):
                id = f"terminal-{label}-pipe-{size}-{window}-{grant}"
                yield {"id": id, "profile": id, **media,
                       "arguments": ["terminal", "pipe", size, window, grant]}
    if seekable:
        id = f"terminal-{label}-file-known-7-4096"
        yield {"id": id, "profile": id, **media,
               "arguments": ["terminal", "file", "known", "7", "4096"]}


def index(root, load):
    fixtures = root / "crates/playback/tests/fixtures"
    for row in load("mp4-forward")["cases"]:
        mode, = row["arguments"]
        if row["id"] == "progressive-fragment-aac-short":
            mode = "progressive-edited-recovery"
        yield {**row, "arguments": ["index", mode]}
    for name in ENCODED_INDEX:
        file = fixtures / "mp4" / name
        id = f"encoded-range-{file.stem}"
        yield {"id": id, "profile": id, **authored(root, file),
               "arguments": ["index-encoded-range", "regular"]}
    for directory in ("open-ended", "progressive"):
        for file in sorted((fixtures / directory).glob("*.mp4")):
            yield from terminal_cases(root, file, f"{directory}--{file.stem}", True)
    for name in TERMINAL_MOVIES:
        file = fixtures / "mp4" / name
        yield from terminal_cases(root, file, f"mp4--{file.stem}", True)
    for name in TERMINAL_CONTROLS:
        file = fixtures / "native-terminal-controls" / f"{name}.mp4"
        yield from terminal_cases(root, file, name, False)


def matroska_audio(root, legacy):
    fixtures = root / "crates/playback/tests/fixtures"
    mkv = fixtures / "mkv-feed"
    if legacy:
        entries = [(profile, mkv / f"aac-{profile}.mkv", "aac")
                   for profile in ("mpeg2-lc", "mpeg4-lc", "mpeg2-lc-laced", "mpeg4-lc-timed")]
    else:
        mixed = mkv / "audio-mixed-discovery.mkv"
        entries = [("aac-pair", mixed, "aac"), ("audio-mixed", mixed, "all"),
                   ("dolby-pair", mixed, "dolby"),
                   ("dolby-bad-first", mkv / "audio-bad-first-discovery.mkv", "all")]
        entries.extend((file.stem, file, "all")
                       for file in sorted((fixtures / "dolby-clock").glob("*.mkv")))
    for label, path, mode in entries:
        yield {"id": label, "profile": label, **authored(root, path),
               "arguments": [mode]}


def replacement(root):
    directory = root / "crates/playback/tests/fixtures/mp4"
    for mode, count, first, second in (
        ("prepare", "3", "r-multitrack.mov", "f-multitrack.mp4"),
        ("replace", "2", "f-multitrack.mp4", "r-description-change.mov"),
        ("replace", "5", "encoded-avc-aac-front.mp4", "encoded-hevc-aac-front.mp4"),
    ):
        path = directory / first
        label = f"{mode}-{path.stem}"
        yield {"id": label, "profile": label, **authored(root, path),
               "arguments": [mode, count, str(directory.relative_to(root)), second],
               "companions": [authored(root, directory / second)]}


def ts_open(root, load):
    fixtures = root / "crates/playback/tests/fixtures/ts"
    hls = root / "harness/fixtures/hls"
    regular = (
        ("ts188-basic", "256=avc"),
        ("program-eof-avc-aac", "256=avc,257=aac"),
        ("program-pmt-retype", "256=avc,257=audio"),
        ("program-private-avc-dvb", "256=avc,257=dvb-ac3,258=dvbsub"),
        ("carriage-aac-adts-direct", "257=aac"),
        ("carriage-hevc-direct", "257=hevc"),
        ("pts-negative-against-dts", "256=avc"),
        ("transport-partial-final-packet", "256=avc"),
        ("pmt-opaque-language-descriptors", "256=avc"),
    )

    def view(label, path, mode, binding, width="ts188"):
        return {"id": label, "profile": label, **authored(root, path),
                "arguments": [mode, f"{width}:{binding}"]}

    for label, binding in regular:
        yield view(label, fixtures / f"{label}.ts", "segment", binding)
    for segment in load("hls-segments")["cases"]:
        video, audio = segment["arguments"]
        if audio == "aac" and segment["source"] in ("vod", "closed-gop-vod"):
            yield view(segment["id"], hls / segment["file"], "segment", f"256={video},257=audio")
    for segment, track, binding in (
        ("replay-avc-aac-00", "video", "256=avc"),
        ("replay-avc-aac-00", "audio", "257=aac"),
        ("replay-hevc-aac-00", "video", "256=hevc"),
        ("entry-hevc-aac-44100-01", "video", "256=hevc"),
    ):
        path = root / "harness/fixtures/ts-program" / f"{segment}.m2ts"
        yield view(f"m2ts-{segment}-{track}", path, "startup", binding, "m2ts192")
    yield view("private-audio-dvb-ac3", fixtures / "program-private-avc-dvb.ts",
               "private-audio", "257=dvb-ac3")
    for label, binding in (regular[0], *regular[4:]):
        yield view(f"startup-{label}", fixtures / f"{label}.ts", "startup", binding)


def selection(root):
    fixtures = root / "crates/playback/tests/fixtures"
    range_inputs = root / ".research/mp4-range-fixtures"
    mkv = fixtures / "mkv-feed"
    three = mkv / "three-tracks.mkv"
    hls = fixtures / "hls"
    for label, path, layout, *arguments in (
        ("mkv-selected-video", three, "matroska", "video=1"),
        ("mkv-video-and-audio", three, "matroska", "video=1,audio=2"),
        ("mkv-reordered-video", mkv / "avc-reordered-discovery.mkv", "matroska", "video=1"),
        ("mkv-switch-audio", three, "matroska", "video=1,audio=2", "20", "1", "600",
         "video=1,audio=3"),
        ("mp4-selected-video", range_inputs / "regular-avc-aac.mp4", "mp4", "video=1"),
        ("mp4-selected-audio", range_inputs / "fragmented-avc-aac.mp4", "mp4", "audio=2"),
        ("mp4-selected-subtitle", fixtures / "mp4/fragmented-subtitles.mp4", "mp4",
         "video=1,subtitle=4"),
        ("ts-selected-video", hls / "media-00.ts", "ts188", "video=256"),
        ("ts-selected-audio", hls / "media-01.ts", "ts188", "audio=257"),
    ):
        yield {"id": label, "profile": label, **authored(root, path),
               "arguments": [layout, *arguments]}


def forward(root):
    fixtures = root / "crates/playback/tests/fixtures"
    regular = (
        ("mp4", "mov", ("r-ctts-v1", "r-description-change", "r-edits-repeat",
                         "r-end-co64", "r-front-stco", "r-unknown-movie-duration",
                         "r-multiple-mdats", "r-multitrack", "r-negative-cts", "r-subtitle-tx3g")),
        ("mp4", "mp4", ("f-ctts-v1", "f-description-change", "f-explicit", "f-multitrack",
                         "f-no-second-tfdt", "encoded-avc-aac-front", "encoded-hevc-aac-front",
                         "encoded-avc-aac-native-seek", "encoded-avc-aac-indexed-seek")),
        ("open-ended", "mp4", ("opaque-tail-terminal", "pending-terminal", "regular-terminal",
                                 "unknown-clock-terminal")),
    )
    progressive = (
        ("progressive", "mp4", ("pending-description", "pending-pair", "pending-reverse-ranges",
                                  "pending-two-mdats", "pending-unknown-clock",
                                  "ten-sequential-batches")),
        ("mp4", "mp4", ("encoded-avc-aac-front", "encoded-hevc-aac-front", "f-ctts-v1",
                         "f-description-change", "f-explicit", "f-multitrack", "f-no-second-tfdt")),
        ("open-ended", "mp4", ("pending-terminal", "unknown-clock-terminal")),
        ("native-terminal-controls", "mp4", ("first-source-clock-unknown",)),
    )
    for mode, groups in (("regular", regular), ("progressive", progressive)):
        for directory, extension, names in groups:
            for name in names:
                path = fixtures / directory / f"{name}.{extension}"
                label = f"{mode}-{name.removeprefix('r-') if name == 'r-unknown-movie-duration' else name}"
                yield {"id": label, "profile": label, **authored(root, path),
                       "arguments": [mode]}
    for name in ("aac-priming", "aac-tail-trim", "aac-fractional-edit", "fragment-aac-edit",
                 "fragment-aac-late-track", "fragment-aac-short", "fragment-mp3-edit",
                 "leading-video-edit", "leading-video-edit-trimmed", "leading-video-edit-single-sync",
                 "leading-video-edit-rounded-end", "leading-video-edit-overlapping-sync"):
        label = f"progressive-{name}"
        stem = name.replace("leading-video-edit", "avc-empty-edit")
        path = fixtures / "mp4" / f"forward-{stem}.mp4"
        mode = "progressive-edited-recovery" if name == "fragment-aac-short" else "progressive-edited"
        yield {"id": label, "profile": label, **authored(root, path), "arguments": [mode]}


def mp4_seek(root):
    ranges = root / ".research/mp4-range-fixtures"
    fixtures = root / "crates/playback/tests/fixtures/mp4"

    def make(label, file, mode, stamp, companion=False):
        media = authored(root, file)
        if file.parent == ranges / "mov":
            media.update(rights="fetched-not-redistributed", source=f"fate-suite/mov/{file.name}")
        row = {"id": label, "profile": label, **media, "arguments": [mode, "1", str(stamp)]}
        if companion:
            row["companions"] = [authored(root, file.with_name(file.name + ".native-seek"))]
        return row

    def open_and_seek(file, label, seeks, demux=True):
        yield make(f"{label}-open", file, "open", 0)
        for suffix, stamp in seeks:
            id = f"{label}-{suffix}"
            yield make(id, file, "sync", stamp)
            if demux:
                yield make(f"demux-{id}", file, "demux", stamp)

    for label, filename, stamp, demux in (
        ("regular", "regular-avc-aac.mp4", 28000, True),
        ("variable", "variable-aac-duration.mp4", 28000, True),
        ("fragmented", "fragmented-avc-aac.mp4", 4096, True),
        ("fragmented-rescaled", "fragmented-aac-media-clock.mp4", 4096, True),
        ("dvh1", "dvh1.mp4", 40, False), ("dvhe", "dvhe.mp4", 40, False),
        ("dav1", "dav1.mp4", 16384, True), ("opus", "avc-opus-edit.mp4", 32000, True),
    ):
        seeks = (("before-sync", 4095),) if label == "fragmented" else ()
        yield from open_and_seek(ranges / filename, label, (*seeks, ("seek", stamp)), demux)
    boundary = ranges / "avc-opus-seek-boundary.mp4"
    yield make("opus-seek-edit-boundary", boundary, "sync", 32000)
    yield make("demux-opus-seek-edit-boundary", boundary, "demux", 32000)
    yield make("opus-trim-end", ranges / "avc-opus-trimmed-end.mp4", "open", 0)
    yield make("opus-trim-rescaled", ranges / "avc-opus-rescaled-edit.mp4", "open", 0)
    yield from open_and_seek(ranges / "avc-opus-cropped-edit.mp4", "opus-crop", (("seek", 32000),))
    for part, filename, stamp in (
        ("start", "edit", 0), ("seek", "edit", 32000), ("edit-boundary", "seek-boundary", 32000),
        ("long-roll", "long-roll", 41000),
        ("composition-offset", "video-composition-offset", 32000),
    ):
        yield make(f"opus-recovery-{part}", ranges / f"avc-opus-{filename}.mp4", "opus-roll", stamp)
    for label, filename, stamp, demux in (
        ("quicktime-aac", "avc-aac-quicktime-surround.mov", 26880, True),
        ("quicktime-aac-minimal-wave", "avc-aac-quicktime-minimal-wave.mov", 26880, True),
        ("quicktime-aac-reordered", "avc-aac-quicktime-reordered.mov", 26880, True),
        ("quicktime-aac-fragmented", "avc-aac-quicktime-fragmented.mov", 4096, False),
        ("quicktime-aac-7-1", "avc-aac-quicktime-7-1.mov", 26880, True),
        ("rtp-hints", "avc-aac-rtp-hints.mp4", 26880, True),
        ("aac-program", "avc-aac-program.mov", 24000, True),
    ):
        yield from open_and_seek(ranges / filename, label, (("seek", stamp),), demux)
    subtitle_seeks = (("seek-start", 0), ("seek-during-cue", 24576), ("seek-after-cue", 60000))
    for label, demux in (("fragmented-subtitles", False), ("fragmented-subtitle-edit", True)):
        yield from open_and_seek(ranges / f"{label}.mp4", label, subtitle_seeks, demux)
    yield from open_and_seek(ranges / "avc-leading-edit.mp4", "leading-video-edit",
                            (("seek", 28000), ("seek-before-sync", 17535), ("seek-at-sync", 17536)))
    yield from open_and_seek(ranges / "avc-leading-edit-trimmed.mp4",
                            "leading-video-edit-trimmed", (("seek", 17536),))
    for label, filename in (
        ("unrepresentable-video-edit-audio-only", "avc-unrepresentable-edit.mp4"),
        ("signed-video-edit-endpoint-audio-only", "avc-signed-endpoint-edit.mp4"),
        ("leading-video-edit-short-reordered", "avc-leading-edit-short-reordered.mp4"),
    ):
        yield make(label, ranges / filename, "open", 0)
    for label, filename, stamp in (
        ("leading-video-edit-overlapping-sync", "forward-avc-empty-edit-overlapping-sync.mp4", 27),
        ("fate-non-sync-prefix", "mov/mp4-init-nonkeyframe.mp4", 91091),
        ("fate-shorter-track", "mov/mov_stream_shorter_than_movie.mov", 9216),
    ):
        yield from open_and_seek(ranges / filename, label, (("seek", stamp),))
    for filename, mode, stamp in (
        ("r-multitrack.mov", "sync", 3500), ("f-multitrack.mp4", "sync", 3500),
        ("r-edits-repeat.mov", "demux", 1500), ("r-description-change.mov", "sync", 3500),
        ("encoded-avc-aac-native-seek.mp4", "sync", 28672),
    ):
        yield make(f"native-{Path(filename).stem}", fixtures / filename, mode, stamp, companion=True)
    for label, filename, mode, stamp in (
        ("source-fragment-before-sync", "fragmented-avc-aac.mp4", "progressive-sync", 4095),
        ("source-fragment-at-sync", "fragmented-avc-aac.mp4", "progressive-sync", 4096),
        ("demux-fragment-leading-edit", "fragmented-subtitle-edit.mp4", "progressive-demux", 24576),
        ("movie-repeat-edit", "r-edits-repeat.mov", "movie", 1500),
        ("movie-leading-empty-edit", "forward-avc-empty-edit.mp4", "movie", 0),
        ("movie-mapped-edit", "forward-avc-empty-edit.mp4", "movie", 3000),
        ("checkpoint-discard", "avc-aac-quicktime-fragmented.mov", "discard", 4096),
    ):
        yield make(label, fixtures / filename, mode, stamp)
