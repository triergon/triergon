"""Source and MOV projections of authored sample descriptions."""

import json

from playback import authored

FEATURES = ("quicktime-sound-description", "mov-pcm-packets", "isobmff-dts-entry-source")
PCM = "quicktime-pcm-samples"
DTS = "isobmff-dts-signalling"


def variants(root, feature):
    inventory = root / "harness/view-corpora/isobmff-variant-pins.json"
    return json.loads(inventory.read_text())[feature]


def variant(feature, name, sha256):
    if feature == PCM and name in ("sound-v1.mov", "sound-v2.mov"):
        file = f"harness/features/{feature}/variants/{name}"
    else:
        file = f".research/isobmff-packet-controls/{feature}/{name}"
    return {"file": file, "sha256": sha256, "rights": "authored-synthetic"}


def pcm(root, feature):
    fixtures = root / "crates/isobmff/tests/fixtures/qt-pcm"
    for path in sorted(fixtures.glob("*.mov")):
        yield {"id": path.stem, "profile": "pcm", **authored(root, path),
               "arguments": ["65536", "4096"]}
    inputs = variants(root, PCM)
    names = ("compression-and-packet-size", "fractional-rate", "partial-frame",
             "raw-16bit-4ch", "raw-8bit-0ch", "raw-8bit-3ch", "sound-v1", "sound-v2",
             "sowt-16bit-2ch", "sowt-24bit-7ch", "sowt-32bit-8ch", "twos-24bit-5ch",
             "twos-32bit-6ch", "twos-8bit-1ch")
    if feature == "mov-pcm-packets":
        names = (*names, "twos-8bit-1ch-adjacent")
    for name in names:
        file = f"{name}.mov"
        yield {"id": name, "profile": "pcm", **variant(PCM, file, inputs[file]),
               "arguments": ["65536", "4096"]}


def dts(root):
    inputs = variants(root, DTS)
    for name, digest in sorted(inputs.items()):
        yield {"id": name.removesuffix(".mov"), "profile": "dts-entry",
               **variant(DTS, name, digest), "arguments": ["65536", "4096"]}
    fixtures = root / "crates/isobmff/tests/fixtures"
    controls = (
        *(fixtures / "private-catalogue" / f"{name}.mov"
          for name in ("ddts-layout-ff00", "ddts-only-size-19", "ddts-only-size-20",
                       "ddts-only-size-7", "dOps-valid-after-ddts")),
        *(fixtures / "encoded-edit" / f"{name}.mp4"
          for name in ("original", "audio0", "audio1024", "audio2048", "video0", "video2673")),
        *(fixtures / "range-encoded-edits" / filename
          for filename in ("leading-ac3.mp4", "leading-eac3.mp4", "quicktime-avc.mov",
                           "aac-program-edit.mov", "avc-opus-edit.mp4")),
    )
    for path in controls:
        yield {"id": path.stem, "profile": "controls", **authored(root, path),
               "arguments": ["65536", "4096"]}
    yield {"id": "dtsc-mismatched-format", "profile": "mismatched",
           **variant(DTS, "dtsc.mov", inputs["dtsc.mov"]),
           "arguments": ["65536", "4096", "mismatched-format"]}
