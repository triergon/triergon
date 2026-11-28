"""Source and MOV projections of authored sample descriptions."""

from playback import authored

FEATURES = ("quicktime-sound-description", "mov-pcm-packets", "isobmff-dts-entry-source")


def pcm(root, feature):
    fixtures = root / "crates/isobmff/tests/fixtures/qt-pcm"
    variants = root / "harness/features/quicktime-pcm-samples/variants"
    paths = (
        *sorted(fixtures.glob("*.mov")),
        *(variants / f"{name}.mov" for name in (
            "compression-and-packet-size", "fractional-rate", "partial-frame",
            "raw-16bit-4ch", "raw-8bit-0ch", "raw-8bit-3ch", "sound-v1", "sound-v2",
            "sowt-16bit-2ch", "sowt-24bit-7ch", "sowt-32bit-8ch", "twos-24bit-5ch",
            "twos-32bit-6ch", "twos-8bit-1ch",
        )),
    )
    if feature == "mov-pcm-packets":
        paths = (*paths, variants / "twos-8bit-1ch-adjacent.mov")
    for path in paths:
        yield {"id": path.stem, "profile": "pcm", **authored(root, path),
               "arguments": ["65536", "4096"]}


def dts(root):
    variants = root / "harness/features/isobmff-dts-signalling/variants"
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
    for profile, paths in (("dts-entry", sorted(variants.glob("*.mov"))), ("controls", controls)):
        for path in paths:
            yield {"id": path.stem, "profile": profile, **authored(root, path),
                   "arguments": ["65536", "4096"]}
    yield {"id": "dtsc-mismatched-format", "profile": "mismatched",
           **authored(root, variants / "dtsc.mov"), "arguments": ["65536", "4096", "mismatched-format"]}
