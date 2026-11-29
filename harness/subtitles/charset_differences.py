#!/usr/bin/env python3
"""Compare the ordered byte and pair differences of the strict charset profiles."""

import hashlib
import json
from pathlib import Path
import subprocess
import sys

FEATURE = Path(__file__).resolve().parents[1] / "features/charset-streams"
HEADER = (
    "# Every differing byte or pair in the AArch64 strict-profile matrices.\n"
    "# Results are decoded Unicode scalars or the first refused byte offset.\n"
    "profile\tinput_hex\tcandidate\treference\n"
)
SCHEDULES = (("bytes", 2), ("pairs", 4))


def results(worker, profile, mode, count):
    completed = subprocess.run(
        [worker, "charset-trace", str(FEATURE / "inputs/matrix.bin"), profile,
         profile.upper(), mode],
        text=True, stdout=subprocess.PIPE, check=True,
    )
    *rows, fold = completed.stdout.splitlines()
    fold = json.loads(fold)
    if len(rows) != count or fold.get("packets") != count or fold.get("eof") is not True:
        raise ValueError(f"{profile}/{mode}: {worker} did not finish its matrix")
    for index, line in enumerate(rows):
        kind, label, value, *payload = line.split()
        if int(label) != index:
            raise ValueError(f"{profile}/{mode}: {worker} did not emit ordered rows")
        if kind == "8" and not payload:
            yield f"refused@{int(value)}"
        elif kind == "3" and len(payload) <= 1:
            text = bytes.fromhex(payload[0]) if payload else b""
            if len(text) != int(value):
                raise ValueError(f"{profile}/{mode}: incomplete decoded bytes from {worker}")
            yield "+".join(f"U+{ord(char):04X}" for char in text.decode("utf-8"))
        else:
            raise ValueError(f"{profile}/{mode}: invalid observation from {worker}: {line}")


def compare(candidate, reference, profile, mode, width):
    count = 1 << (width * 4)
    left = results(candidate, profile, mode, count)
    right = results(reference, profile, mode, count)
    return [
        f"{profile}\t{index:0{width}x}\t{a}\t{b}\n"
        for index, (a, b) in enumerate(zip(left, right, strict=True))
        if a != b
    ]


def main(candidate, reference, output):
    pins = json.loads((FEATURE / "reviewed-mappings.json").read_text())
    path = Path(output)
    path.mkdir(parents=True)
    failures = []
    with (path / "reviewed-mappings.tsv").open("x", encoding="utf-8", newline="") as report:
        report.write(HEADER)
        for profile, expected in pins.items():
            for mode, width in SCHEDULES:
                rows = compare(candidate, reference, profile, mode, width)
                report.writelines(rows)
                digest = hashlib.sha256("".join(rows).encode()).hexdigest()
                if expected[mode] != {"count": len(rows), "difference_sha256": digest}:
                    failures.append(f"{profile}/{mode}: {len(rows)} differences, SHA-256 {digest}")
    if failures:
        return "\n".join(failures)
    return None


if __name__ == "__main__":
    if len(sys.argv) != 4:
        raise SystemExit("usage: charset_differences.py CANDIDATE REFERENCE OUTPUT")
    try:
        raise SystemExit(main(*sys.argv[1:]))
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        raise SystemExit(str(error)) from error
