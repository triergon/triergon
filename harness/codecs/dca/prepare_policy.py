"""Generate and verify the authored DTS decoder-policy inputs."""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[3]
MANIFEST = ROOT / "harness/codecs/pcm-policies.json"
DIRECTORY = ".research/dca-pcm-policy/"


def prepare(writer, root):
    vectors = json.loads(MANIFEST.read_text())["vectors"]
    destination = root / DIRECTORY
    destination.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=destination) as stage:
        for row in vectors:
            file = row["path"]
            if row["lane"] != "dts-filter-policy" or not file.startswith(DIRECTORY):
                continue
            name = file.removeprefix(DIRECTORY)
            if Path(name).name != name or not name.endswith(".dts"):
                raise ValueError(f"invalid DTS policy fixture path: {file}")
            temporary = Path(stage) / name
            subprocess.run([writer, temporary.stem, temporary], check=True)
            data = temporary.read_bytes()
            if len(data) != row["bytes"] or hashlib.sha256(data).hexdigest() != row["sha256"]:
                raise ValueError(f"{file} differs from its fixture pin")
            temporary.replace(destination / name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("writer", type=Path, help="compiled write_stream example")
    parser.add_argument("--root", type=Path, default=ROOT, help="output root for fixtures")
    args = parser.parse_args()
    prepare(args.writer.resolve(), args.root.resolve())


if __name__ == "__main__":
    main()
