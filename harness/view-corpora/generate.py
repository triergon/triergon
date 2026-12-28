#!/usr/bin/env python3
"""Expand input inventories and operation variants into comparison cases."""

import argparse
from hashlib import sha256
import json
from pathlib import Path
import re

import bridge
import elementary
import hls
import isobmff
import isobmff_suites
import playback
import subtitles
import transport

DIRECTORY = Path(__file__).resolve().parent
FEATURES = DIRECTORY.parent / "features"
ROOT = DIRECTORY.parent.parent
MEDIA_PREFIXES = ("32", "2048", "65536", "whole")
VIEWS_PREFIXES = (
    ("4", "4"), ("8", "7"), ("188", "47"), ("377", "188"),
    ("389", "192"), ("2048", "1024"), ("whole", "4096"),
)
VIEWS_MODES = {
    "facade-probe": ("bytes", "blocking", "sequential"),
    "playback-probe": ("playback", "raw"),
}
PLAYBACK = ("playback-source-view", "mp4-source-clock")
TRANSPORT_CASES = {
    "ts-fault-facts": transport.fault_facts,
    "ts-recovery-trace": transport.recovery,
}
AUTHORED_PLAYBACK = {
    "playback-mp4-seek": playback.mp4_seek,
    "mp4-forward": playback.forward,
    "playback-track-selection": playback.selection,
}
SUBTITLE_VIEWS = {
    "carriage-trace": subtitles.carriage,
    "vobsub-index": subtitles.vobsub,
}
DERIVED = {
    "ts-reader-container": "ts-reader-views",
    "ts-catalogue": "ts-psi-readers",
}
PSI_POLICIES = {"pat-incomplete-version", "pmt-descriptor-overrun",
                "pmt-multi-section-forbidden", "mpegts-ts188-basic"}
PIN_FIELDS = ("expected", "candidate_expected", "expected_by_target",
              "candidate_expected_by_target", "expected_time_outputs",
              "expected_memory_outputs")


def inventory(name):
    for line in (DIRECTORY / f"{name}.tsv").read_text().splitlines():
        label, file, sha256, rights, *profile = line.split("\t")
        yield label, {"file": file, "sha256": sha256, "rights": rights}, profile


def cases(feature):
    if feature == "media-probe":
        for label, media, (mode,) in inventory("media"):
            for prefix in MEDIA_PREFIXES:
                yield {"id": f"{label}-{prefix}", "profile": mode,
                       **media, "required": True, "arguments": [mode, prefix]}
        return
    for number, media, () in inventory("views"):
        name = Path(media["file"]).name.lower()
        label = re.sub(r"[^a-z0-9]+", "-", name).strip("-")
        for prefix, window in VIEWS_PREFIXES:
            for mode in VIEWS_MODES[feature]:
                yield {"id": f"{mode}-{number}-{label}-{prefix}", "profile": mode,
                       **media, "arguments": [mode, prefix, window]}


def load(feature):
    path = FEATURES / feature / "corpus.json"
    if not path.is_file() and path.with_name("pins.json").is_file():
        return manifest(feature)
    document = json.loads(path.read_text())
    for case in document["cases"]:
        for key in PIN_FIELDS:
            case.pop(key, None)
    return document


def variant_rows(feature):
    for case in load(DERIVED[feature])["cases"]:
        yield case
        if feature == "ts-catalogue" and case["id"] in PSI_POLICIES:
            yield {**case, "id": case["id"] + "-compat", "profile": "psi-compatibility",
                   "arguments": [*case["arguments"][:-1], "compatible"]}


def manifest(feature):
    if feature == "ts-epoch-index-seek":
        rows = list(transport.seek_index(load))
    elif feature in ("ts-bounded-time", "ts-bounded-time-oracle"):
        rows = list(transport.bounded_time(ROOT, feature == "ts-bounded-time"))
    elif feature in ("matroska-audio-clocks", "matroska-legacy-aac"):
        rows = list(playback.matroska_audio(ROOT, feature == "matroska-legacy-aac"))
    elif feature == "playback-catalogue-replacement":
        rows = list(playback.replacement(ROOT))
    elif feature == "playback-delivery":
        rows = list(playback.delivery(load))
    elif feature == "playback-mov-index":
        rows = list(playback.index(ROOT, load))
    elif feature == "playback-ts-open":
        rows = list(playback.ts_open(ROOT, load))
    elif feature in AUTHORED_PLAYBACK:
        rows = list(AUTHORED_PLAYBACK[feature](ROOT))
    elif feature in PLAYBACK:
        rows = playback.cases(ROOT, load, feature)
    elif feature in isobmff_suites.FEATURES:
        return isobmff_suites.manifest(FEATURES, feature)
    elif feature == "isobmff-dts-entry-source":
        rows = list(isobmff.dts(ROOT))
    elif feature in isobmff.FEATURES:
        rows = list(isobmff.pcm(ROOT, feature))
    elif feature in bridge.FEATURES:
        rows = list(bridge.cases(ROOT, load, feature))
    elif feature in elementary.FEATURES:
        rows = list(elementary.cases(ROOT, feature))
    elif feature == "libass-rotations":
        return {"schema": 1, "directory": ".research/fonts/files",
                "cases": list(subtitles.rotations(ROOT))}
    elif feature == "charset-streams":
        rows = list(subtitles.stream_cases(ROOT))
    elif feature == "charset-packets":
        rows = list(subtitles.packet_cases(ROOT))
    elif feature in subtitles.CONFIGURATION_CASES:
        rows = list(subtitles.configuration(ROOT, feature))
    elif feature == "text-extraction-oracle":
        rows = list(subtitles.extraction(ROOT))
    elif feature == "renderer-context":
        rows = list(subtitles.context(ROOT))
    elif feature in SUBTITLE_VIEWS:
        rows = list(SUBTITLE_VIEWS[feature](ROOT, load))
    elif feature == "hls-segments":
        return {"schema": 1, "cases": list(hls.segment_manifest(ROOT))}
    elif feature in hls.FEATURES:
        rows = list(hls.cases(ROOT, load, feature))
    elif feature == "ts-packets":
        rows = list(transport.packet_cases(ROOT, load, DIRECTORY))
    elif feature == "ts-reader-views":
        rows = list(transport.reader_cases(load, DIRECTORY))
    elif feature == "ts-packet-fields":
        rows = transport.wire_fields(ROOT, load)
    elif feature == "facade-mpegts":
        rows = list(transport.facade(ROOT, load))
    elif feature == "ts-psi-readers":
        rows = list(transport.psi(load))
    elif feature == "mpegts-dts-legacy":
        file = "dts/dts.ts"
        source = f"fate/{file}"
        samples = json.loads((ROOT / "harness/fate/samples.json").read_text())
        pin = next(row["sha256"] for row in samples["samples"] if row["path"] == source)
        directory = ".research/fate-samples"
        label = "fate-dts-private-data"
        return {"schema": 1, "directory": directory, "cases": [
            {"id": label, "profile": label, "file": file, "source": f"fate-suite/{file}",
             "sha256": pin, "rights": "fetched-not-redistributed",
             "arguments": ["188", "1", "--dts-core=256", "--ignore-pcr-reserved-bits"]},
        ]}
    elif feature in TRANSPORT_CASES:
        rows = list(TRANSPORT_CASES[feature](ROOT))
    elif feature in transport.FEATURES:
        rows = list(transport.cases(DIRECTORY, feature))
    elif feature in DERIVED:
        rows = list(variant_rows(feature))
    else:
        rows = list(cases(feature))
    return {"schema": 1, "directory": ".", "cases": rows}


def check(feature):
    original = load(feature)
    generated = manifest(feature)
    if generated != original:
        for i, (left, right) in enumerate(zip(generated["cases"], original["cases"]), 1):
            if left != right:
                raise SystemExit(f"{feature}: row {i} differs: {left!r} != {right!r}")
        raise SystemExit(f"{feature}: manifest keys or row counts differ")
    return len(generated["cases"])


def canonical(feature, manifest):
    if feature != isobmff_suites.FEATURES[0]:
        return json.dumps(manifest, indent=2) + "\n"
    header = {key: value for key, value in manifest.items() if key != "cases"}
    rows = ",\n".join("    " + json.dumps(row) for row in manifest["cases"])
    return json.dumps(header, indent=2)[:-2] + ',\n  "cases": [\n' + rows + '\n  ]\n}\n'


def split(feature):
    """Extract recorded folds after reproducing the complete manifest bytes."""
    path = FEATURES / feature / "corpus.json"
    original = path.read_bytes()
    recorded = json.loads(original)
    generated = manifest(feature)
    pins = {}
    for row, pinned in zip(generated["cases"], recorded["cases"], strict=True):
        label = row["id"]
        if label != pinned["id"] or label in pins:
            raise SystemExit(f"{feature}: case order or identity changed at {label}")
        pin = {key: value for key, value in pinned.items() if key in PIN_FIELDS}
        pins[label] = pin
        row.update(pin)
    if canonical(feature, generated).encode() != original:
        raise SystemExit(f"{feature}: generated manifest bytes differ")
    return {"schema": "triergon.views.pins.v1",
            "manifest_sha256": sha256(original).hexdigest(),
            "pins": pins}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    authored = ("ts-epoch-index-seek", "ts-bounded-time", "ts-bounded-time-oracle",
                "matroska-audio-clocks", "matroska-legacy-aac", "playback-catalogue-replacement")
    features = (
        "media-probe", *VIEWS_MODES, *PLAYBACK, *DERIVED, *hls.FEATURES,
        *subtitles.FEATURES, *transport.FEATURES, *TRANSPORT_CASES,
        "ts-packets", "ts-reader-views", "ts-packet-fields", "facade-mpegts", "ts-psi-readers",
        "mpegts-dts-legacy", "playback-delivery",
        "playback-mov-index",
        "playback-ts-open", *AUTHORED_PLAYBACK, "hls-segments", *isobmff.FEATURES,
        *isobmff_suites.FEATURES,
        *bridge.FEATURES, *elementary.FEATURES, *subtitles.CONFIGURATION_CASES,
        *subtitles.TEXT_CASES, *SUBTITLE_VIEWS,
        *authored,
    )
    parser.add_argument("feature", choices=features)
    parser.add_argument("--check", action="store_true", help="check the recorded manifest")
    parser.add_argument("--split", action="store_true", help="extract folds from an identical manifest")
    args = parser.parse_args()
    if args.check:
        print(f"{args.feature}: {check(args.feature)} cases match")
    elif args.split:
        document = split(args.feature)
        print("{")
        for key in ("schema", "manifest_sha256"):
            print(f"  {json.dumps(key)}: {json.dumps(document[key])},")
        print('  "pins": {')
        print(",\n".join(f"    {json.dumps(label)}: {json.dumps(pin)}"
                         for label, pin in document["pins"].items()))
        print("  }\n}")
    else:
        print(json.dumps(manifest(args.feature), indent=2))


if __name__ == "__main__":
    main()
