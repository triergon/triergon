"""Subtitle charset and rotation comparison matrices."""

import json

from playback import authored

FEATURES = ("charset-streams", "charset-packets", "libass-rotations")
SINGLE_BYTE_AND_UNICODE = (
    ("utf-8", "UTF-8"), ("utf-16", "UTF-16"), ("utf-16be", "UTF-16BE"),
    ("utf-16le", "UTF-16LE"), ("ascii", "US-ASCII"), ("iso-8859-1", "ISO-8859-1"),
    ("cp1251", "CP1251"), ("cp1252", "CP1252"),
)
MULTIBYTE = (
    ("gbk", "GBK"), ("big5", "BIG5"), ("shift_jis", "SHIFT_JIS"), ("euc-kr", "EUC-KR"),
    ("cp932", "CP932"), ("cp949", "CP949"), ("cp950", "CP950"),
    ("big5-receiver", "BIG5"), ("kr-c1", "EUC-KR"), ("kr-receiver", "EUC-KR"),
    ("cp932-receiver", "CP932"), ("cp950-receiver", "CP950"),
    ("gbk-receiver", "GBK"), ("shift_jis-receiver", "SHIFT_JIS"),
)
SHARED_STREAMS = {"cp950-receiver", "gbk-receiver", "shift_jis-receiver"}
INVALID_STREAMS = ("utf-8", "utf-16", "gbk", "big5", "shift_jis", "euc-kr")


def stream_cases(root):
    inputs = root / "harness/features/charset-streams/inputs"
    matrix = authored(root, inputs / "matrix.bin")
    for profile, label in (*SINGLE_BYTE_AND_UNICODE, *MULTIBYTE):
        yield stream_row(profile + "-bytes", profile, label, "bytes", matrix)
        if (profile, label) in MULTIBYTE:
            yield stream_row(profile + "-pairs", profile, label, "pairs", matrix)
        stem = profile.removesuffix("-receiver") if profile in SHARED_STREAMS else profile
        for size in ("1024", "8192", "65536"):
            yield stream_row(f"{profile}-{size}", profile, label, "stream",
                             authored(root, inputs / f"{stem}-{size}.bin"))
    labels = dict((*SINGLE_BYTE_AND_UNICODE, *MULTIBYTE))
    for profile in INVALID_STREAMS:
        id = f"{profile}-invalid"
        yield stream_row(id, profile, labels[profile], "stream",
                         authored(root, inputs / f"{id}.bin"))


def stream_row(id, profile, label, mode, media):
    return {"id": id, "profile": profile, **media, "arguments": [profile, label, mode]}


def packet_cases(root):
    directory = root / "harness/features/charset-packets/inputs"
    encodings = ("iso-8859-1", "windows-1251", "windows-1252", "shift_jis", "euc-kr",
                 "big5", "cp932", "cp949", "cp950", "gbk", "latin1")
    for file in sorted(directory.glob("charset-*.assp")):
        id = file.stem
        if id.startswith("charset-label-"):
            label = id.removeprefix("charset-label-")
        else:
            label = next(encoding for encoding in encodings
                         if id.startswith(f"charset-{encoding}-"))
        yield {"id": id, "profile": "receiver", **authored(root, file),
               "arguments": ["glibc", label, "packet"]}


def rotations(root):
    corpus = json.loads((root / "harness/fonts/corpus.json").read_text())
    family = "croscorefonts-1.31.0/Arimo-Regular.ttf"
    source, font = next((source, file) for source in corpus["sources"]
                        for file in source["files"] if file["path"] == family)
    for size in ("54", "81"):
        for letter in ("capital", "small"):
            for operation in ("lower", "upper", "advance", "extents"):
                yield {"id": f"{operation}-{letter}-{size}", "profile": operation,
                       "file": family, "sha256": font["sha256"], "rights": "reviewed-licence",
                       "licence": source["licence"], "arguments": [size, letter, operation]}


CONFIGURATION_CASES = ("tx3g-configuration", "tx3g-config-oracle")
TEXT_CASES = ("text-extraction-oracle", "renderer-context")
ASS_TEXT = (
    "ass-raw-order-overrides", "ass-ssa-empty-layer", "ass-private-verbatim",
    "ass-unknown-charset-opaque", "ass-empty-not-clear", "ass-known-duration-unknown-start",
    "ass-private-present-empty", "ass-invalid-utf8-unvalidated",
)


def configuration(root, feature):
    input_base = root / "crates/subtitles/tests/mov-text-fixtures"
    authored_base = root / "harness/features/tx3g-configuration/authored"
    recorded = json.loads((input_base / "PROVENANCE.json").read_text())
    oracle = feature == "tx3g-config-oracle"
    mode = "defaults" if oracle else "ass-header"
    for label, fixture in sorted(recorded.items()):
        config = fixture["case"]["config"]
        if not config and not (oracle or label == "bad-two"):
            continue
        path = input_base / label / "extradata.bin" if config else authored_base / "absent.bin"
        yield {"id": label, "profile": "recorded", **authored(root, path), "arguments": [mode]}

    authored_cases = (
        "base", "empty-fonts", "duplicate-font-id", "utf16-font", "face", "alpha",
        "sample-entry", "box-to-end", "extended-box", "opaque-box", "uuid-box",
        "duplicate-table", "flag-high", "h-left", "h-right", "h-center", "v-top",
        "v-center", "v-bottom", "background-red", "background-green", "background-blue",
        "background-alpha", "top-min", "left-min", "bottom-max", "right-max",
        "default-range", "missing-font", "face-high", "font-size-zero", "font-size-high",
        "bad-justification", *(f"truncated-{i:02}" for i in range(48)),
    )
    modes = {"utf16-font": "unicode", "sample-entry": "sample-entry"}
    omitted = {"base", "utf16-font", "sample-entry", "h-left", "v-bottom",
               "truncated-00", "truncated-47"}
    for name in authored_cases:
        if oracle or name not in omitted:
            path = authored_base / f"{name}.bin"
            yield {"id": f"authored-{name}", "profile": "authored", **authored(root, path),
                   "arguments": [modes.get(name, mode)]}


def extraction(root):
    fixtures = root / "crates/subtitles/tests/text-fixtures/fixtures"
    cases = json.loads((fixtures / "manifest.json").read_text())["cases"]
    profiles = {"Tx3g": "tx3g", "Utf8Packet": "utf8", "MatroskaWebVtt": "vtt",
                "OpaqueAss": "ass"}

    def ratio(value):
        return f"{value[0]}/{value[1]}" if value is not None else "-"

    for case in cases:
        profile = profiles[case["format"]]
        clock = case["clock"]
        clock_arg = ":".join(str(clock[k]) for k in (
            "numerator", "denominator", "pts_ticks", "dts_ticks", "duration_ticks",
        )) if clock else "-"
        addition = case["addition"]
        addition_arg = "-"
        if addition:
            data = (fixtures / addition["path"]).read_bytes()
            addition_arg = f'{addition["id"]}:{data.hex()}'
        input_limit = case["input_limit"]
        yield {"id": case["id"], "profile": profile,
               **authored(root, fixtures / case["input"]),
               "arguments": ["raw", profile, ratio(case["start"]), ratio(case["duration"]),
                             clock_arg, str(input_limit) if input_limit is not None else "-",
                             addition_arg]}


def context(root):
    inputs = root / "harness/features/text-extraction/inputs"
    authored_inputs = root / "harness/features/renderer-context/authored"
    authored_streams = (
        "ass-stream-basic", "ass-stream-fonts", "ass-stream-read-order-overflow",
        "ass-stream-read-order", "ass-stream-styles", "ass-render-stream-change",
        "ass-render-stream-fallback", "ass-render-stream-fonts",
    )
    for profile, directory, cases in (
        ("text-attachments", inputs, ASS_TEXT),
        ("attachments", authored_inputs, ("attachments",)),
        ("streams", authored_inputs, authored_streams),
    ):
        for label in cases:
            yield {"id": label, "profile": profile, **authored(root, directory / f"{label}.mkv"),
                   "arguments": []}


def carriage(root, load):
    source = load("text-extraction")["cases"]
    original_count = sum(1 for _ in extraction(root))
    for case in source[:original_count]:
        mode = case["arguments"][0]
        yield {**case, "profile": mode, "arguments": [mode, "header"]}

    fixtures = root / "crates/subtitles/tests/text-fixtures/fixtures/input"
    streams = {
        "srt": ("basic", "crlf-multiline", "unicode-no-normalization", "overlap-order",
                "wide-hours-profile", "utf8-bom", "utf16be-bom", "utf16le-bom",
                "explicit-utf16be", "end-before-start", "sequence-missing",
                "fraction-width", "overlong-utf8", "lone-surrogate"),
        "vtt": ("short-timestamps", "id-settings", "crlf-multiline", "cr-lines",
                "utf8-bom", "payload-markup-exact", "metadata-order", "note-between-cues",
                "tab-separators", "wide-hours", "overlap-order", "header-annotation",
                "empty-document", "bad-signature", "utf16-refused", "zero-interval-strict",
                "surrogate-utf8", "missing-fraction"),
    }
    for kind, names in streams.items():
        for name in names:
            file = fixtures / f"{kind}-{name}.{kind}"
            media = authored(root, file)
            for projection in ("header", "streaminfo"):
                yield {"id": f"{file.stem}-{projection}", "profile": kind, **media,
                       "arguments": [kind, projection]}
    for case in source[original_count:]:
        mode = case["arguments"][0]
        yield {**case, "profile": mode, "arguments": [mode, "header"]}


def vobsub(root, load):
    prefix = ".research/subtitle-corpus"
    source = load("subtitle-dvd")["cases"]
    for case in source:
        if not case["file"].endswith(".idx"):
            continue
        file = f'{prefix}/{case["file"]}'
        companions = [{**item, "file": f'{prefix}/{item["file"]}'}
                      for item in case["companions"]]
        sub_picture = next(item["file"] for item in companions if item["file"].endswith(".sub"))
        yield {"id": case["id"], "profile": "existing", "file": file,
               "sha256": case["sha256"], "rights": case["rights"],
               "arguments": [file, sub_picture], "source": case["source"],
               "companions": companions}
    basic = source[0]["companions"][0]
    sub = {**basic, "file": f'{prefix}/{basic["file"]}'}
    for name in ("multi", "default-first", "default-out-of-range", "delay-across-track",
                 "missing-index", "malformed-id", "large-index", "crlf", "long-timestamp"):
        path = root / "harness/features/vobsub-index/authored" / f"{name}.idx"
        media = authored(root, path)
        yield {"id": name, "profile": "authored", **media,
               "arguments": [media["file"], sub["file"]], "companions": [sub]}
