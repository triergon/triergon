"""Push windows and packet views over the segment inputs."""

from pathlib import Path

from playback import authored

FEATURES = ("hls-push-input", "hls-aac-clocks", "hls-unit-packets", "hls-compact-push")
WINDOWS = ("1", "188", "4096")
PROGRESSIVE = ("continuous-44100", "reordered-48000", "later-entry-48000",
               "duplicate-control-44100", "legal-duplicate-44100")


def cases(root, load, feature):
    segments = load("hls-segments")["cases"]
    for segment in segments:
        id = segment["id"]
        video, audio = segment["arguments"]
        media = {"file": str(Path("harness/fixtures/hls") / segment["file"]),
                 "sha256": segment["sha256"], "rights": segment["rights"]}
        avc_aac = (video, audio) == ("avc", "aac")
        if feature == "hls-push-input":
            for window in WINDOWS:
                for mode in ("media", "segment") if avc_aac else ("media",):
                    yield {"id": f"{id}-{mode}-{window}",
                           "profile": f"{mode}-{video}-{audio}-{window}", **media,
                           "arguments": ["push", mode, video, audio, window]}
        elif avc_aac or feature == "hls-aac-clocks" and audio == "aac":
            mode = "segment" if avc_aac else "media"
            operation = view_operation(feature)
            yield {"id": id, "profile": f"{mode}-{video}-{audio}", **media,
                   "arguments": [operation, mode, video, audio, "4096"]}

    if feature != "hls-push-input":
        for id in PROGRESSIVE:
            path = root / "harness/features/progressive-ts188/inputs" / f"{id}.ts"
            yield {"id": id, "profile": id, **authored(root, path),
                   "arguments": [view_operation(feature), "progressive", "avc", "aac", "4096"]}


def view_operation(feature):
    return {"hls-aac-clocks": "clocks", "hls-unit-packets": "packets",
            "hls-compact-push": "compact"}[feature]


def segment_manifest(root):
    fixtures = root / "harness/fixtures/hls"
    series = []
    for audio in ("aac", "ac3", "eac3"):
        for video in ("avc", "hevc"):
            series.extend((f"replay-{video}-{audio}-{i:02}", "vod", video, audio)
                          for i in range(10))
    for audio in ("ac3", "eac3"):
        for video in ("avc", "hevc"):
            series.append((f"dvb-preview-{video}-{audio}", "system-b", video, audio))
    series.extend((
        ("dvb-avc-ac3-44100", "system-b", "avc", "ac3"),
        ("dvb-hevc-eac3-32000", "system-b", "hevc", "eac3"),
        ("entry-hevc-aac-44100-00", "closed-gop-vod", "hevc", "aac"),
        ("entry-hevc-aac-44100-01", "closed-gop-vod", "hevc", "aac"),
        ("entry-avc-eac3-32000-00", "closed-gop-vod", "avc", "eac3"),
        ("entry-avc-eac3-32000-01", "closed-gop-vod", "avc", "eac3"),
        ("allocating-control", "allocation-control", "avc", "aac"),
    ))
    for label, source, video, audio in series:
        file = f"{label}.ts"
        media = authored(root, fixtures / file)
        yield {"id": label, "profile": label, **media, "file": file,
               "source": source, "arguments": [video, audio]}
