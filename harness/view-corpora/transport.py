"""Physical transport cases expanded over grants, polling and observer forms."""

import json
from pathlib import Path

from playback import authored

GRANTS = ("1", "7", "184", "whole")
POLL_ENTRIES = ("poll", "feed", "feed-carriers", "compact", "compact-observed")
OBSERVER_ENTRIES = ("unregistered", "input-bound", "compact")
COMPACT_SCOPE = {"carriage-ac3-dvb", "carriage-eac3-dvb",
                 "carriage-ac3-direct", "carriage-eac3-direct"}
UNREGISTERED_SCOPE = COMPACT_SCOPE | {
    "pmt-version-wrap-retypes-pid", "carriage-aac-adts-direct",
    "carriage-aac-latm-direct", "carriage-hevc-direct", "pes-audio-zero-length-invalid",
}
FEATURES = {
    "ts-pes-assembler": GRANTS,
    "ts-source-poll": POLL_ENTRIES,
    "ts-observer-forms": OBSERVER_ENTRIES,
}


def cases(directory, feature):
    inputs = json.loads((directory / "transport-inputs.json").read_text())
    for fixture in inputs:
        label = fixture["id"]
        flags = fixture.get("flags", [])
        media = {k: fixture[k] for k in ("file", "sha256", "rights", "companions")
                 if k in fixture}
        for entry in FEATURES[feature]:
            parameters = list(flags)
            if feature == "ts-observer-forms":
                parameters = [flag for flag in flags if flag != "--source-clocks"]
                if entry == "unregistered" and (label in UNREGISTERED_SCOPE or "--dvb" in flags):
                    parameters.insert(0, "--scope-refusal")
                if entry == "compact" and (label in COMPACT_SCOPE or "--dvb" in flags):
                    parameters.insert(0, "--scope-refusal")
            requests = {"requests": fixture["requests"]} if "requests" in fixture else {}
            yield {"id": f"{label}-{entry}", "profile": label, **media,
                   "arguments": [fixture["width"], fixture["program"], entry, *parameters],
                   **requests}

WIRE_AUDIO = {
    "au-dvb-ac3-discontinuity-two-frames-1", "au-dvb-ac3-final-au-at-eof",
    "au-dvb-ac3-multiple-per-pes", "au-dvb-ac3-one",
}
WIRE_WINDOWS = ("1", "7", "4096")


def packet_cases(root, load, directory):
    fixtures = {}
    for line in (directory / "packet-inputs.tsv").read_text().splitlines():
        file, grid, *alias = line.split("\t")
        label = alias[0] if alias else Path(file).stem
        fixtures[file] = (label, grid, authored(root, root / file))
    for case in load("mpegts-access-units")["cases"]:
        for source in (case, *case.get("entities", ())):
            file = source["file"]
            if not file.startswith(".research/fixtures-mpegts-access-units/"):
                continue
            label = Path(file).stem
            if label not in WIRE_AUDIO:
                media = {"file": file, "sha256": source["sha256"], "rights": case["rights"]}
                fixtures.setdefault(file, (label, "grid", media))
    for file, (label, grid, media) in sorted(fixtures.items()):
        width = "192" if file.endswith(".m2ts") else "188"
        for window in WIRE_WINDOWS:
            flags = ["grid"] if grid == "grid" or grid == window else []
            yield {"id": f"{label}-w{window}",
                   "profile": f"ts{width}-w{window}", **media,
                   "arguments": [width, window, *flags]}


def reader_cases(load, directory):
    fixtures = json.loads((directory / "transport-inputs.json").read_text())
    requests = {case["id"]: case["requests"] for case in fixtures if "requests" in case}
    for case in load("mpegts-access-units")["cases"]:
        case.pop("reference_result_sha256", None)
        label = case["id"]
        if label in requests:
            case["requests"] = requests[label]
        if "entities" in case:
            if label.startswith("hls-"):
                case["single_input_reference_refusal"] = (
                    "no single-input reference operation for more than one media entity"
                )
            case["resolve_entity_paths"] = True
        yield case


def wire_fields(root, load):
    rows = []
    for case in load("ts-packets")["cases"]:
        width, window, *_ = case["arguments"]
        rows.append({**case, "arguments": [width, window, "fields"]})
        if case["id"] == "null-run-w4096":
            rows.append({**case, "id": "null-run-compact", "profile": "compact-null-run",
                         "arguments": [width, window, "compact"]})
    candidates = set(case["file"] for case in rows)
    for case in load("mpegts-access-units")["cases"]:
        for source in (case, *case.get("entities", ())):
            file = source["file"]
            label = Path(file).stem
            if label not in WIRE_AUDIO or file in candidates:
                continue
            media = {"file": file, "sha256": source["sha256"], "rights": case["rights"]}
            rows.extend(wire_input(label, "188", media))
            candidates.add(file)
    for file in sorted((root / "crates/playback/tests/fixtures/ts").iterdir()):
        if file.suffix not in (".ts", ".m2ts"):
            continue
        media = authored(root, file)
        if media["file"] not in candidates:
            width = "192" if file.suffix == ".m2ts" else "188"
            rows.extend(wire_input(f"playback-{file.stem}", width, media))
    return sorted(rows, key=lambda case: case["file"])


def wire_input(label, width, media):
    for window in WIRE_WINDOWS:
        yield {"id": f"{label}-w{window}", "profile": f"ts{width}-w{window}", **media,
               "arguments": [width, window, "fields"]}


def seek_index(load):
    for case in load("mpegts-previous-picture")["cases"]:
        if case["id"].startswith("avc-hevc-"):
            continue
        if any(arg.startswith("split=") for arg in case["arguments"]):
            continue
        yield {k: case[k] for k in ("id", "profile", "file", "sha256", "rights", "arguments")}


def bounded_time(root, paired):
    inputs = root / ".research/fixtures-transport-views"
    wrap = root / "crates/playback/tests/fixtures/ts/pts-wrap-forward.ts"
    crossing, linear, half = (inputs / f"clock-{mode}.ts"
                              for mode in ("crossing", "linear", "half-period"))
    cases = (
        ("source-wrap", wrap, "ref-pes", "256", "0", "pts90", "0", "2700"),
        ("access-unit-wrap", crossing, "ref-au", "257", "0", "pts90", "0", "2700"),
        ("linear", linear, "ref-au", "257", "0", "pts90", "90000", "600000"),
    ) if paired else (
        ("legacy-absent-dts", wrap, "pes", "256", "0", "pts90", "0", "2700"),
        ("negative-wrap", crossing, "au", "257", "0", "pts90", "0", "2700"),
        ("positive-wrap", crossing, "au", "257", "0", "pts90", "8589934592", "2700"),
        ("inclusive-bound", linear, "au", "257", "0", "pts90", "90000", "600"),
        ("outside-one-pcr-tick", linear, "au", "257", "0", "pcr27", "27000001", "598"),
        ("fractional-anchor-boundary", linear, "au", "257", "0", "pcr27", "27000001", "599"),
        ("half-period", half, "au", "257", "0", "pts90", "0", "300"),
        ("half-period-fraction", half, "au", "257", "0", "pcr27", "1", "1288490188799"),
        ("wrong-clock-epoch", crossing, "au", "257", "1", "pts90", "0", "2700"),
    )
    for label, file, mode, pid, epoch, unit, anchor, radius in cases:
        yield {"id": label, "profile": label, **authored(root, file),
               "arguments": [mode, pid, "1", "1", pid, epoch, unit, anchor, radius]}


TRANSPORT_DATA = "crates/mpegts/tests/data"
SELECTED_MODE = (
    "transport-tei", "transport-scrambled", "pes-timestamp-marker",
    "pes-forbidden-time-flags", "pcr-extension-invalid",
)
ADMISSION = {
    "psi-crc-invalid", "psi-pointer-overrun", "psi-length-over-policy",
    "psi-pending-not-current", "pat-atomic-two-sections", "pat-incomplete-version",
    "pat-network-pid-not-track", "psi-pointer-finishes-old-starts-new",
    "psi-two-sections-one-payload", "pmt-opaque-language-descriptors",
    "pmt-descriptor-overrun", "pmt-multi-section-forbidden",
    "psi-stuffing-tail-invalid", "psi-truncated-eof",
}


def fault_case(root, path, mode, label=None, pid="256"):
    label = label or path.stem
    return {"id": label, "profile": label, **authored(root, path),
            "arguments": ["1", pid, mode]}


def recovery(root):
    data = root / TRANSPORT_DATA
    yield fault_case(root, data / "native-pes-v1/opcr-without-pcr-invalid.ts",
                     "opcr", "opcr-without-pcr")
    for path in sorted((data / "selected-faults-v1").glob("*.ts")):
        yield fault_case(root, path, "selected")
    for label in (*SELECTED_MODE, "pcr-timeline-discontinuity"):
        yield fault_case(root, data / f"{label}.ts", "selected")
    for label in ("carriage-ac3-dvb", "carriage-eac3-dvb",
                  "carriage-ac3-direct", "carriage-eac3-direct"):
        yield fault_case(root, data / f"{label}.ts", "audio", pid="257")
    for path in sorted((data / "dvb").glob("*.ts"), key=lambda path: path.stem):
        yield fault_case(root, path, "dvb")
    yield fault_case(root, root / ".research/fixtures-transport-views/selected-pmt-rebind.ts",
                     "selected")


def fault_facts(root):
    data = root / TRANSPORT_DATA
    for path in sorted((data / "selected-faults-v1").glob("*.ts")):
        yield fault_case(root, path, "faults")
    yield fault_case(root, data / "native-pes-v1/opcr-without-pcr-invalid.ts", "faults")
    for directory in ("native-nonpass-v1", "packet-completion-v1"):
        for path in sorted((data / directory).glob("*.ts")):
            yield fault_case(root, path, "faults")
    for path in sorted(data.glob("*.ts")):
        if path.stem.startswith(("pat-", "pcr-", "pes-", "pmt-", "psi-", "transport-")):
            control = path.stem in ADMISSION or path.stem == "pmt-version-wrap-retypes-pid"
            mode = "control" if control else "faults"
            yield fault_case(root, path, mode)
    for name in ("false188-7.bin", "opaque-PES-1-carrier-192-tail-3.m2ts",
                 "original-valid-rebind-188.ts", "original-valid-rebind-192.m2ts",
                 "seventh-sync-zero.bin"):
        path = data / "native-input-v1" / name
        yield fault_case(root, path, "input188" if path.suffix == ".ts" else "input192")
    for label in (*SELECTED_MODE[:2], "transport-partial-final-packet", "transport-sync-loss",
                  SELECTED_MODE[-1], *SELECTED_MODE[2:4], "pes-finite-truncated-eof",
                  "pes-finite-extra-payload"):
        yield fault_case(root, data / f"{label}.ts", "opaque", f"opaque-{label}")


def facade(root, load):
    native = json.loads((root / TRANSPORT_DATA / "manifest.json").read_text())["cases"]
    for case in native:
        if case["kind"] != "ts" or case["id"].startswith("hls-"):
            continue
        label = case["id"]
        arguments = [str(case["stride"]), "1"]
        if label in ADMISSION:
            arguments.append("admission")
        yield {"id": label, "profile": label, "file": f'{TRANSPORT_DATA}/{case["path"]}',
               "sha256": case["sha256"], "rights": "authored-synthetic", "arguments": arguments}
    harness = root / "harness/fixtures/mpegts"
    data = root / TRANSPORT_DATA
    paths = (
        harness / "pat-pointer-then-clean-pusi.ts", harness / "pmt-pointer-then-clean-pusi.ts",
        *(data / "continuity-v1" / f"{name}.ts" for name in (
            "di-continuous-pes-payload", "di-continuous-pes-header",
            "di-continuous-adaptation-only", "di-duplicate-complete", "di-duplicate-start",
            "di-continuous-pat", "di-continuous-pmt", "partial-start-duplicate",
            "partial-middle-duplicate", "interleaved-other-pid-duplicate",
        )),
        data / "continuity-v1/m2ts-prefix-only-duplicate.m2ts",
        *(data / "continuity-v1" / f"{name}.ts" for name in (
            "same-content-new-counters", "loss-then-clean-pusi", "loss-at-clean-pusi",
            "opcr-change-is-not-duplicate", "third-middle-copy-then-clean",
        )),
        data / "native-pes-v1/opcr-without-pcr-invalid.ts",
        *(harness / f"duplicate-middle-low-occupancy-{kind}.ts"
          for kind in ("finite", "unbounded")),
        *(harness / f"finite-continuation-body-{length}.ts"
          for length in (400, 401, 408, 409, 414, 415)),
    )
    for path in paths:
        yield {"id": path.stem, "profile": path.stem, **authored(root, path),
               "arguments": ["192" if path.suffix == ".m2ts" else "188", "1"]}
    codecs = ("avc", "hevc", "adts-aac-lc", "latm-aac-lc", "mpeg1", "mpeg2")
    for case in load("mpegts-access-units")["cases"]:
        label = case["id"]
        if not label.startswith(tuple(f"au-{codec}-" for codec in codecs)):
            continue
        arguments = list(case["arguments"])
        if label in ("au-latm-aac-lc-three-frames-in-pes", "au-latm-aac-lc-header-across-pes"):
            arguments.append("loas")
        if label.startswith("au-mpeg1-layer1-44100-"):
            arguments.append("layer1")
        media = {field: case[field] for field in ("file", "sha256", "rights")}
        yield {"id": label, "profile": Path(case["file"]).stem, **media, "arguments": arguments}


WIRE_ONLY = {
    "adaptation-183-payload", "adaptation-183", "adaptation-184", "adaptation-fields",
    "lost-sync", "null-run", "pcr-anchored", "pcr-reserved", "reserved-afc", "tail-187",
    "video-descriptor-flags",
}
DECLARED_NAMESPACE = {
    "carriage-ac3-direct": "atsc", "carriage-eac3-direct": "atsc",
    "carriage-ac3-dvb": "dvb", "carriage-eac3-dvb": "dvb", "program-pmt-retype": "dvb",
}


def psi(load):
    bindings = {}
    for feature in ("mpegts-pes", "mpegts-access-units", "ts-program"):
        for case in load(feature)["cases"]:
            mode, *rest = case["arguments"]
            program = rest[0] if mode in ("188", "192") else "1"
            namespace = ("dvb" if "--dvb" in rest or "dvb" in mode else
                         "atsc" if "--atsc" in rest else "unspecified")
            for entity in (case, *case.get("entities", ())):
                path = entity["file"]
                if path not in bindings or namespace != "unspecified":
                    bindings[path] = (program, namespace)
    for case in load("ts-packets")["cases"]:
        path = case["file"]
        stem = Path(path).stem
        width, window, *_ = case["arguments"]
        if window != "1" or stem in WIRE_ONLY:
            continue
        program, namespace = bindings.get(path, ("1", "dvb" if "dvb" in path else "unspecified"))
        media = {key: case[key] for key in ("file", "sha256", "rights")}
        label = case["id"].removesuffix("-w1")
        yield {"id": label, "profile": f"ts{width}", **media,
               "arguments": [width, program, namespace, "strict"]}
        declared = DECLARED_NAMESPACE.get(stem)
        if declared is not None and declared != namespace:
            yield {"id": f"{label}-{declared}", "profile": declared, **media,
                   "arguments": [width, program, declared, "strict"]}
