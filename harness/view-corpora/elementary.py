"""Ogg page, track and elementary metadata comparisons."""

from pathlib import Path

from playback import authored

FEATURES = ("ogg-pages", "ogg-tracks", "elementary-metadata-wire")
VORBIS = (
    "1.0-test_small.ogg", "1.0.1-test_small.ogg", "6.ogg", "beta3-test_small.ogg",
    "beta4-test_small.ogg", "chain-test1_small.ogg", "chain-test2_small.ogg",
    "highrate-test_small.ogg", "lsp-test2_small.ogg", "lsp-test3_small.ogg",
    "lsp-test4_small.ogg", "lsp-test_small.ogg", "mono_small.ogg", "moog_small.ogg",
    "rc1-test_small.ogg", "rc2-test2_small.ogg", "rc2-test_small.ogg",
    "rc3-test_small.ogg", "sleepzor_small.ogg", "test-short2_small.ogg",
    "vorbis_chapter_extension_demo.ogg",
)
SYNTHETIC_OGG = (
    "a_flac.oga", "a_opus.opus", "a_vorbis.ogg", "b_opus.opus", "b_vorbis.ogg",
    "chain_opus.opus", "chain_vorbis.ogg", "crc_bad.opus", "flac_51_24.oga",
    "lost_page.opus", "mc_opus.opus", "mux2.opus", "truncated.opus",
)
SPEEX = ("speex_nb.spx", "speex_wb.spx", "speex_uwb_stereo.spx",
         "speex_skeleton.spx", "chain_speex.spx")


def ogg_inputs():
    for filename in VORBIS:
        yield filename.replace("_", "-"), f"fate-samples/vorbis/{filename}", True
    for filename in SYNTHETIC_OGG:
        yield filename.replace("_", "-"), f"ogg-generated/{filename}", False
    for relative in ("ogg/bear.ogv", "ogg/empty_theora_packets.ogv", "vp3/offset_test.ogv",
                     "ogg-flac/chained-meta.ogg", "ogg-opus/chained-meta.ogg",
                     "ogg-vorbis/chained-meta.ogg"):
        directory, filename = relative.split("/")
        name = filename.replace("_", "-")
        if filename == "chained-meta.ogg":
            name = f"{directory}-{name}"
        yield name, f"fate-samples/{relative}", True
    for filename in SPEEX:
        yield filename.replace("_", "-"), f"speex-generated/{filename}", False


def row(root, label, path, profile, fetched=False, arguments=()):
    media = authored(root, root / ".research" / path)
    if fetched:
        media["rights"] = "fetched-not-redistributed"
    return {"id": label, "profile": profile, **media, "required": True,
            "arguments": list(arguments)}


def ogg(root, pages):
    inputs = list(ogg_inputs())
    if not pages:
        for label, path, fetched in inputs:
            yield row(root, label, path, "reader", fetched=fetched)
        for name in ("comment-fields", "comment-long", "comment-picture", "bad-comment",
                     "opus-family-255", "theora-30000-1001", "theora-0-0",
                     "comment-valid-picture"):
            filename = f'{name}.{"ogv" if name.startswith("theora") else "opus"}'
            yield row(root, name, f"ogg-page-inputs/{filename}", "authored",
                      fetched=name.startswith("theora"))
        return

    wire_sources = {}
    for label, path, fetched in inputs:
        filename = Path(path).name
        if filename == "speex_skeleton.spx":
            profile = "reference-refusal"
        else:
            profile = "remux"
            if filename == "chained-meta.ogg":
                filename = label
            path = f"ogg-page-inputs/page-a-{filename}"
        yield row(root, f"remux-{label}", path, profile, fetched=fetched)
        wire_sources[label] = path
    for label in ("wire-flags", "wire-short-4", "wire-short-26", "wire-short-28",
                  "wire-short-65537"):
        yield row(root, label, f"ogg-page-inputs/{label}.ogg", "wire", arguments=("wire",))
    for label in ("lost-page.opus", "speex-uwb-stereo.spx", "speex-skeleton.spx",
                  "chain-speex.spx"):
        yield row(root, f"wire-remux-{label}", wire_sources[label], "wire", arguments=("wire",))


def metadata(root):
    authored_inputs = "elementary-reader-authored"
    for directory, names in (
        (authored_inputs, ("flac-extra.flac", "id3v1-plain.mp3", "id3v1-track.mp3", "apev2.mp3",
                           "flac-id3v2.flac", "mp3-id3v2.mp3", "aac-id3v2.aac",
                           "ac3-id3v2.ac3", "eac3-id3v2.eac3")),
        ("elementary", ("flac_default.flac", "flac_small_blocks.flac", "mp3_vbr_xing.mp3",
                        "mp3_cbr_info.mp3", "adts_51.aac", "adts_lc.aac", "ac3_stereo.ac3",
                        "ac3_51.ac3", "eac3_stereo.eac3", "eac3_51.eac3")),
        ("elementary/crafted", ("mp3_name_lame.mp3",)),
        (authored_inputs, ("mp3-vbri.mp3", "mp3-id3-utf16.mp3")),
    ):
        for filename in names:
            stem, coding = filename.rsplit(".", 1)
            if directory == authored_inputs:
                label = stem
            elif directory == "elementary/crafted":
                label = f"crafted-{filename.replace('_', '-')}"
            else:
                label = filename.replace("_", "-")
            yield row(root, label, f"{directory}/{filename}", coding, arguments=(coding, "wire"))


def cases(root, feature):
    if feature == "elementary-metadata-wire":
        return metadata(root)
    return ogg(root, pages=feature == "ogg-pages")
