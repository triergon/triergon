"""Build the ordered ISO BMFF suites from their movie and seek inventories."""

import json

SCHEDULES = {
    "ordinary": ["65536", "0", "memory", "4096"],
    "tiny": ["1", "0", "memory", "3"],
}
MODES = ("open", "native-index")
FEATURES = ("isobmff-open-index", "isobmff-seek")
COMPATIBILITY = ["--bounded-timing", "--bounded-sync", "--terminal-media-prefix"]


def common(row, feature, input, options, view):
    id = f'{row["case"]}-{row["mode"]}-{row["schedule"]}'
    return {
        **row, "input": input, "candidate_leading_arguments": options,
        "alias_of": None,
        "id": id, "profile": id, "file": input["path"], "sha256": input["sha256"],
        "operation": {"name": feature, "view": view, "prefix": row["mode"] + "-",
                      "arguments": row["arguments"], "candidate_options": options},
    }


def open_index(inputs, movies):
    index = 0
    for label, file, *policy in movies:
        refusal = "refusal" in policy
        options = ["--recover-regular-tables"] if "recover" in policy else COMPATIBILITY
        aliases = next((item for item in policy if isinstance(item, list)), [None] * 4)
        schedules_and_modes = ((schedule, mode)
                               for schedule in SCHEDULES for mode in MODES)
        for (schedule, mode), alias in zip(schedules_and_modes, aliases, strict=True):
            outcome = "refusal" if refusal else "output"
            row = {"index": index, "case": label, "schedule": schedule,
                   "arguments": SCHEDULES[schedule], "reference_exit_code_in_trace": int(refusal),
                   "mode": mode, "outcome": outcome}
            row = common(row, FEATURES[0], inputs[file], options, "ordered-trace-and-packet-fold")
            row["alias_of"] = alias
            yield row
            index += 1


def seek(inputs, keys):
    for index, (label, file, arguments, schedule, request, *state) in enumerate(keys):
        refusal = "refusal" in state
        options, view = {
            "range-plan": (["--range-plan"], "range-plan-source-packets"),
            "seek": ([] if "strict" in state else COMPATIBILITY,
                     "ordered-trace-and-packet-fold"),
        }[request]
        row = {"index": index, "case": label, "request": request, "mode": "seek",
               "schedule": schedule, "arguments": [*arguments, *SCHEDULES[schedule]],
               "reference_exit_code_in_trace": int(refusal),
               "outcome": "refusal" if refusal else "output"}
        yield common(row, FEATURES[1], inputs[file], options, view)


def manifest(directory, feature):
    path = directory / feature / "suite.json"
    document = json.loads(path.read_text())
    rows = open_index if feature == FEATURES[0] else seek
    return {**document["manifest"],
            "cases": list(rows(document["inputs"], document["operations"]))}
