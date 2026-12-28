"""Track selection and bridge modes over authored playback fixtures."""

from playback import authored

FEATURES = ("bridge-access-units", "bridge-mp4-packets",
            "bridge-matroska-discovery", "bridge-av1-low-overhead")


def access(root):
    fixtures = root / "crates/playback/tests/fixtures"
    range_inputs = root / ".research/mp4-range-fixtures"
    mkv = fixtures / "mkv-feed"

    def rows(path, mode, layout, tracks, fetched=False):
        media = authored(root, path)
        if fetched:
            media["rights"] = "fetched-not-redistributed"
        source = {"source": f"fate-suite/mov/{path.name}"} if fetched else {}
        label = path.stem.replace("_", "-")
        for index, specification in tracks:
            coding = specification.split("-")
            yield {"id": f"{mode}-{label}-{index}-{specification}",
                   "profile": f"{layout}-{specification}", **media,
                   "arguments": [layout, str(index), *coding], **source}

    avc_aac = ((0, "h264"), (1, "aac"))
    hevc_aac = ((0, "hevc"), (1, "aac"))
    for name in ("regular-avc-aac", "variable-aac-duration", "fragmented-avc-aac",
                 "fragmented-aac-media-clock"):
        yield from rows(range_inputs / f"{name}.mp4", "range", "mp4", avc_aac)
    for name in ("dvh1", "dvhe"):
        yield from rows(range_inputs / f"{name}.mp4", "range", "mp4", hevc_aac)
    yield from rows(range_inputs / "dav1.mp4", "range", "mp4", ((0, "av1"),))
    for suffix in ("edit", "seek-boundary", "trimmed-end", "rescaled-edit", "cropped-edit",
                   "long-roll", "video-composition-offset"):
        yield from rows(range_inputs / f"avc-opus-{suffix}.mp4", "range", "mp4", ((0, "h264"),))
    for suffix in ("surround", "minimal-wave", "reordered", "fragmented", "7-1"):
        yield from rows(range_inputs / f"avc-aac-quicktime-{suffix}.mov", "range", "mp4", avc_aac)
    yield from rows(range_inputs / "avc-aac-rtp-hints.mp4", "range", "mp4",
                    ((0, "h264"), (2, "aac")))
    yield from rows(range_inputs / "avc-aac-program.mov", "range", "mp4", avc_aac)
    for name in ("fragmented-subtitles", "fragmented-subtitle-edit", "avc-leading-edit",
                 "avc-leading-edit-trimmed", "avc-unrepresentable-edit",
                 "avc-signed-endpoint-edit", "avc-leading-edit-short-reordered",
                 "forward-avc-empty-edit-overlapping-sync"):
        yield from rows(range_inputs / f"{name}.mp4", "range", "mp4", avc_aac)
    for name in ("mp4-init-nonkeyframe.mp4", "mov_stream_shorter_than_movie.mov"):
        yield from rows(range_inputs / "mov" / name, "range", "mp4", avc_aac, fetched=True)
    for name in ("encoded-avc-aac-front", "encoded-hevc-aac-front", "encoded-avc-aac-native-seek",
                 "encoded-avc-aac-indexed-seek", "forward-aac-priming", "forward-aac-tail-trim",
                 "forward-aac-fractional-edit", "forward-fragment-aac-edit",
                 "forward-fragment-aac-late-track", "forward-fragment-aac-short",
                 "forward-avc-empty-edit", "forward-avc-empty-edit-trimmed",
                 "forward-avc-empty-edit-single-sync", "forward-avc-empty-edit-rounded-end"):
        tracks = hevc_aac if name == "encoded-hevc-aac-front" else avc_aac
        yield from rows(fixtures / "mp4" / f"{name}.mp4", "forward", "mp4", tracks)

    declared = ((0, "aac"), (0, "aac-declared"))
    for name, tracks in (
        ("aac-mpeg2-lc-laced", declared), ("aac-mpeg2-lc", declared),
        ("aac-mpeg4-lc-ambiguous-layout", ((0, "aac"),)),
        ("aac-mpeg4-lc-empty-private", ((0, "aac"),)),
        ("aac-mpeg4-lc-timed", declared), ("aac-mpeg4-lc", declared),
        ("audio-mixed-discovery", ((0, "aac"), (1, "aac"))),
        ("avc-reordered-discovery", ((0, "h264"),)),
    ):
        yield from rows(mkv / f"{name}.mkv", "mkv-feed", "mkv", tracks)
    for path in sorted(mkv.glob("hevc-*.mkv")):
        yield from rows(path, "mkv-feed", "mkv", ((0, "hevc"),))
    yield from rows(mkv / "three-tracks.mkv", "mkv-feed", "mkv", (*avc_aac, (2, "aac")))
    yield from rows(fixtures / "av1/six-frames.mp4", "mp4", "mp4", ((0, "av1"),))
    yield from rows(fixtures / "av1/six-frames.webm", "webm", "mkv", ((0, "av1"),))


def discovery(root):
    fixtures = root / "crates/playback/tests/fixtures"
    mkv = fixtures / "mkv-feed"
    compact = ("aac-mpeg2-lc-laced", "aac-mpeg2-lc", "aac-mpeg4-lc-ambiguous-layout",
               "aac-mpeg4-lc-empty-private", "aac-mpeg4-lc-timed", "aac-mpeg4-lc")

    def row(label, path, mode):
        return {"id": label, "profile": mode, **authored(root, path), "arguments": [mode]}

    for name in compact:
        yield row(name, mkv / f"{name}.mkv", "compact")
    for name in ("audio-bad-first-discovery", "audio-mixed-discovery", "avc-reordered-discovery"):
        yield row(name, mkv / f"{name}.mkv", "full")
    for path in sorted(mkv.glob("hevc-*.mkv")):
        yield row(path.stem, path, "full")
        if path.stem == "hevc-indexed-seek":
            yield row(f"{path.stem}-seek", path, "seek")
    yield row("three-tracks", mkv / "three-tracks.mkv", "compact")
    for path in sorted((fixtures / "matroska-subtitle-probe").glob("*.mkv")):
        yield row(f"pgs-{path.stem}", path, "full")
    yield row("avc-pgs-early-canvas", root / "harness/fixtures/playback/avc-pgs-early-canvas.mkv", "full")
    dvb = root / ".research/subtitle-corpus/dvb"
    yield row("matroska-dvb-source-dts",
              dvb / "research/mkv-bitmap-dvb-v1--valid-video-carrier.mkv", "full")
    yield {"id": "matroska-dvb-ancillary", **authored(root, dvb / "pages-ancillary.mkv"),
           "arguments": ["full"], "profile": "full"}


def cases(root, load, feature):
    if feature == "bridge-access-units":
        yield from access(root)
    elif feature == "bridge-matroska-discovery":
        yield from discovery(root)
    elif feature == "bridge-av1-low-overhead":
        profiles = {"range-dav1-0-av1": "dolby-entry", "mp4-six-frames-0-av1": "mp4",
                    "webm-six-frames-0-av1": "mkv"}
        for row in load("bridge-access-units")["cases"]:
            if row["id"] in profiles:
                yield {**row, "profile": profiles[row["id"]]}
    else:
        for row in load("bridge-access-units")["cases"]:
            prefix = row["id"].split("-")[0]
            if prefix in ("range", "forward") and row["profile"] == "mp4-aac":
                yield {**row, "profile": prefix}
