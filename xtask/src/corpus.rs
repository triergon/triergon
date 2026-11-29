//! Authored media corpora and their manifests.
//!
//! Every fixture is built from authored structures, our own synthetic codec
//! packets (one recorded reference trace) and zlib streams; nothing is
//! downloaded. Manifests record each file's SHA-256, so regenerating proves the
//! inputs unchanged.

use std::fs;
use std::path::{Path, PathBuf};

use crate::ebml::{cat, element as e, float64, header, int8, uint as u, vint};
use crate::files::{unhex, write};
use crate::json::{self, Value};
use crate::pyrandom::PyRandom;
use crate::sha256;
use crate::zlib::{self, Strategy};

/// The recorded reference trace whose packets the fixtures reuse.
const SOURCE_TRACE: &str = "harness/fixtures/avc-aac-sub-reference.json";

const SEGMENT: u32 = 0x18538067;
const INFO: u32 = 0x1549A966;
const TRACKS: u32 = 0x1654AE6B;
const CLUSTER: u32 = 0x1F43B675;

/// Where generators read inputs (`root`) and write fixtures and manifests (`out`).
pub struct Paths {
    pub root: PathBuf,
    pub out: PathBuf,
}

impl Paths {
    pub(crate) fn at(root: &Path) -> Self {
        Self {
            root: root.into(),
            out: root.into(),
        }
    }

    pub(crate) fn fixtures(&self, dir: &str) -> Result<PathBuf, String> {
        let path = self.out.join(".research").join(dir);
        fs::create_dir_all(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(path)
    }

    pub(crate) fn manifest(&self, name: &str, value: &Value) -> Result<PathBuf, String> {
        let path = self.out.join("harness").join(name);
        json::write(&path, value)?;
        Ok(path)
    }
}

/// Generate every corpus family; returns one summary line per family.
pub fn generate_all(paths: &Paths) -> Result<Vec<String>, String> {
    let source = Source::load(&paths.root)?;
    Ok(vec![
        base(paths)?,
        header_removal(paths, &source)?,
        zlib_matrix(paths, &source)?,
        seek(paths, &source)?,
        colour(paths, &source)?,
        catalogue(paths, &source)?,
        crate::matroska_views::generate(&paths.out)?,
        crate::codec_views::generate_bits(paths)?,
        format!(
            "Generated {} font store scripts",
            crate::fixtures::font_store::generate(paths)?.len()
        ),
        crate::playback_views::generate(paths)?,
        crate::isobmff_views::seek::generate_controls(paths)?,
        crate::isobmff_views::packets::generate(paths)?,
        playback_capsules(paths)?,
        subtitle_palette_fixtures(paths)?,
        mp4_range(paths)?,
        crate::transport_fixtures::generate(paths)?,
        crate::transport_fixtures::dts_hd::generate(paths, None)?,
        dts_view_fixtures(paths)?,
        crate::framing_views::nal::fixtures(paths, false)?,
        crate::framing_views::config::fixtures(paths, false)?,
        crate::transport_views::fixtures(paths)?,
        crate::isobmff_views::index::fixtures(paths, false)?,
        crate::transport_fixtures::eac3_probe::generate(paths, None)?,
    ])
}

fn dts_view_fixtures(paths: &Paths) -> Result<String, String> {
    // Gate images supply the pinned streams. Scratch and fixture-only runs
    // generate just the authored subset without that external input.
    if paths.root == paths.out && paths.root.join(".research/codec-derived/dts").is_dir() {
        crate::views::fixtures(&paths.root, crate::views::Family::Framing, Some("dts"))?;
        Ok("Prepared authored and pinned DTS view fixtures".into())
    } else {
        crate::framing_views::dts::gate_fixtures(&paths.root, &paths.out)?;
        Ok("Generated authored DTS view fixtures".into())
    }
}

fn subtitle_palette_fixtures(paths: &Paths) -> Result<String, String> {
    use std::process::Command;

    let dvd = paths.fixtures("subtitle-corpus/dvd")?;
    crate::process::run(
        Command::new("python3")
            .arg("-B")
            .arg(paths.root.join("harness/subtitles/dvd_streams.py"))
            .arg("--ifo-offset-fixtures")
            .arg(dvd),
    )?;
    crate::process::run(
        Command::new("python3")
            .arg("-B")
            .arg(paths.root.join("harness/subtitles/palette_sweep.py"))
            .arg("--output-root")
            .arg(&paths.out),
    )?;
    Ok("Generated DVD IFO companions and PGS and DVB palette sweeps".into())
}

fn mp4_range(paths: &Paths) -> Result<String, String> {
    const CONTROL: &str = "regular-avc-aac.mp4";
    const VARIABLE: &str = "variable-aac-duration.mp4";
    const FRAGMENTED: &str = "fragmented-avc-aac.mp4";
    const RESCALED: &str = "fragmented-aac-media-clock.mp4";
    let output = paths.fixtures("mp4-range-fixtures")?;
    let seed = paths
        .root
        .join("crates/isobmff/tests/fixtures/encoded-edit/original.mp4");
    let control = fs::read(&seed).map_err(|e| format!("{}: {e}", seed.display()))?;
    if sha256::hex(&control) != "7f2f92cb0e7a97920828fc9f79daeec2471a58d990572305d7aa08c30fb512fd" {
        return Err("MP4 range seed changed".into());
    }
    let mut variable = control.clone();
    // The AAC stts has separate runs for the second and last samples.
    // Move 256 ticks between them, preserving total duration and media bytes.
    variable[83_729..83_733].copy_from_slice(&1272_u32.to_be_bytes());
    variable[83_745..83_749].copy_from_slice(&272_u32.to_be_bytes());
    write(&output.join(CONTROL), &control)?;
    write(&output.join(VARIABLE), &variable)?;
    let seed = paths
        .root
        .join("crates/playback/tests/fixtures/mp4")
        .join(FRAGMENTED);
    let fragmented = fs::read(&seed).map_err(|e| format!("{}: {e}", seed.display()))?;
    if sha256::hex(&fragmented)
        != "a258b6b9f59997eff8fb806503d1ca42c70f9be2d3cb81aa60c80fc319be5fe7"
    {
        return Err("fragmented MP4 range seed changed".into());
    }
    let mut rescaled = fragmented.clone();
    // Use a 44.1 kHz mdhd clock with the original 48 kHz AAC configuration.
    rescaled[833..837].copy_from_slice(&44_100_u32.to_be_bytes());
    write(&output.join(FRAGMENTED), &fragmented)?;
    write(&output.join(RESCALED), &rescaled)?;
    let mut cases: Vec<_> = [
        (
            "regular-open",
            CONTROL,
            &control,
            None,
            237,
            81_478,
            994_214_068_017_485_484_u64,
        ),
        (
            "regular-seek",
            CONTROL,
            &control,
            Some("28000"),
            185,
            62_763,
            15_577_132_028_095_841_482,
        ),
        (
            "variable-open",
            VARIABLE,
            &variable,
            None,
            237,
            81_478,
            1_650_792_575_122_043_820,
        ),
        (
            "variable-seek",
            VARIABLE,
            &variable,
            Some("28000"),
            186,
            62_932,
            1_562_922_133_773_717_379,
        ),
        (
            "fragmented-open",
            FRAGMENTED,
            &fragmented,
            None,
            93,
            39_981,
            7_927_680_340_045_287_421,
        ),
        (
            "fragmented-before-sync",
            FRAGMENTED,
            &fragmented,
            Some("4095"),
            93,
            39_981,
            7_927_680_340_045_287_421,
        ),
        (
            "fragmented-seek",
            FRAGMENTED,
            &fragmented,
            Some("4096"),
            74,
            30_999,
            2_297_253_848_353_618_229,
        ),
        (
            "fragmented-rescaled-open",
            RESCALED,
            &rescaled,
            None,
            93,
            39_981,
            16_257_532_825_513_011_650,
        ),
        (
            "fragmented-rescaled-seek",
            RESCALED,
            &rescaled,
            Some("4096"),
            75,
            31_255,
            16_684_294_720_659_653_080,
        ),
    ]
    .into_iter()
    .map(|(id, file, data, seek, packets, bytes, digest)| {
        mp4_range_case(id, file, data, seek, (packets, bytes, digest))
    })
    .collect();
    cases.extend(mp4_range_entries(paths, &output)?);
    let opus_file = "avc-opus-edit.mp4";
    let boundary_file = "avc-opus-seek-boundary.mp4";
    let tail_file = "avc-opus-trimmed-end.mp4";
    let rescaled_file = "avc-opus-rescaled-edit.mp4";
    let crop_file = "avc-opus-cropped-edit.mp4";
    let seed = paths
        .root
        .join("crates/isobmff/tests/fixtures/range-encoded-edits")
        .join(opus_file);
    let opus = fs::read(&seed).map_err(|e| format!("{}: {e}", seed.display()))?;
    if sha256::hex(&opus) != "109d8d19991c550fc5381c26c8a7fe9f1f006fa400a80d84ea31675cc0e0c18a" {
        return Err("MP4 Opus seed changed".into());
    }
    let mut boundary = opus.clone();
    // At a two-second video landing this puts the second audio candidate
    // exactly on the receiver's earlier search timestamp.
    boundary[1512..1516].copy_from_slice(&528_i32.to_be_bytes());
    let mut tail = opus.clone();
    // The audio edit ends inside a coded packet, while the video continues.
    for offset in [1420, 1508] {
        tail[offset..offset + 4].copy_from_slice(&1003_u32.to_be_bytes());
    }
    let mut rescaled = tail.clone();
    // Double the Opus media clock and all media ticks, leaving dOps unchanged.
    for (offset, value) in [
        (1512, 672_u32),
        (1548, 96_000),
        (1552, 307_968),
        (1784, 2016),
        (1792, 1920),
        (1800, 672),
    ] {
        rescaled[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    }
    let mut crop = opus.clone();
    // Crop 1.1 seconds from the front. Make the first duration run span 20
    // packets so the retained and original run boundaries differ.
    for (offset, value) in [
        (1420, 2050_u32),
        (1508, 2050),
        (1512, 52_800),
        (1552, 154_896),
        (1780, 20),
        (1788, 140),
    ] {
        crop[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    }
    write(&output.join(opus_file), &opus)?;
    write(&output.join(boundary_file), &boundary)?;
    write(&output.join(tail_file), &tail)?;
    write(&output.join(rescaled_file), &rescaled)?;
    write(&output.join(crop_file), &crop)?;
    cases.extend([
        mp4_range_case(
            "opus-open",
            opus_file,
            &opus,
            None,
            (241, 65_677, 15_624_301_091_816_995_394),
        ),
        mp4_range_case(
            "opus-seek",
            opus_file,
            &opus,
            Some("32000"),
            (92, 25_673, 5_125_035_269_830_725_090),
        ),
        mp4_range_case(
            "opus-seek-edit-boundary",
            boundary_file,
            &boundary,
            Some("32000"),
            (91, 25_535, 8_414_310_448_937_091_467),
        ),
        mp4_range_case(
            "opus-trim-end",
            tail_file,
            &tail,
            None,
            (131, 50_269, 5_934_296_594_475_595_056),
        ),
        mp4_range_case(
            "opus-trim-rescaled",
            rescaled_file,
            &rescaled,
            None,
            (131, 50_269, 7_154_259_262_571_099_376),
        ),
        mp4_range_case(
            "opus-crop-open",
            crop_file,
            &crop,
            None,
            (233, 64_822, 8_468_210_823_864_242_940),
        ),
        mp4_range_case(
            "opus-crop-seek",
            crop_file,
            &crop,
            Some("32000"),
            (33, 17_176, 15_900_364_185_324_428_767),
        ),
    ]);
    let long_roll_file = "avc-opus-long-roll.mp4";
    let composition_file = "avc-opus-video-composition-offset.mp4";
    let mut long_roll = opus.clone();
    // Request six preceding packets in the seed's Opus roll description.
    long_roll[2872..2874].copy_from_slice(&(-6_i16).to_be_bytes());
    let composition = mp4_opus_composition_fixture(&opus);
    write(&output.join(long_roll_file), &long_roll)?;
    write(&output.join(composition_file), &composition)?;
    cases.extend([
        mp4_range_case(
            "opus-recovery-start",
            opus_file,
            &opus,
            ["0", "opus-roll"],
            (241, 65_677, 10_527_166_544_542_341_228),
        ),
        mp4_range_case(
            "opus-recovery-seek",
            opus_file,
            &opus,
            ["32000", "opus-roll"],
            (95, 26_088, 15_507_622_761_405_975_333),
        ),
        mp4_range_case(
            "opus-recovery-edit-boundary",
            boundary_file,
            &boundary,
            ["32000", "opus-roll"],
            (95, 26_088, 5_937_862_538_032_964_389),
        ),
        mp4_range_case(
            "opus-recovery-long-roll",
            long_roll_file,
            &long_roll,
            ["41000", "opus-roll"],
            (97, 26_371, 17_550_833_167_330_169_510),
        ),
        mp4_range_case(
            "opus-recovery-composition-offset",
            composition_file,
            &composition,
            ["32000", "opus-roll"],
            (93, 25_808, 16_784_415_058_963_717_857),
        ),
    ]);
    let surround_file = "avc-aac-quicktime-surround.mov";
    let minimal_wave_file = "avc-aac-quicktime-minimal-wave.mov";
    let surround_seed = paths
        .root
        .join("crates/playback/tests/fixtures/mp4")
        .join(surround_file);
    let surround =
        fs::read(&surround_seed).map_err(|e| format!("{}: {e}", surround_seed.display()))?;
    if sha256::hex(&surround) != "5f94b5c969cd70d5b98facc5e32cc587036591a39de4291b035edeb9a11762b5"
    {
        return Err("QuickTime surround AAC range seed changed".into());
    }
    let mut minimal_wave = surround.clone();
    // Replace the optional wave format and marker atoms with free boxes of equal size.
    minimal_wave[1989..1993].copy_from_slice(b"free");
    minimal_wave[2001..2005].copy_from_slice(b"free");
    write(&output.join(surround_file), &surround)?;
    write(&output.join(minimal_wave_file), &minimal_wave)?;
    let open = (289, 174_560, 8_952_730_278_029_084_733);
    let seek = (145, 85_958, 4_047_899_442_073_086_333);
    cases.extend([
        mp4_range_case("quicktime-aac-open", surround_file, &surround, [], open),
        mp4_range_case(
            "quicktime-aac-seek",
            surround_file,
            &surround,
            ["26880"],
            seek,
        ),
        mp4_range_case(
            "quicktime-aac-minimal-wave-open",
            minimal_wave_file,
            &minimal_wave,
            [],
            open,
        ),
        mp4_range_case(
            "quicktime-aac-minimal-wave-seek",
            minimal_wave_file,
            &minimal_wave,
            ["26880"],
            seek,
        ),
    ]);
    let reordered_file = "avc-aac-quicktime-reordered.mov";
    let reordered_seed = surround_seed.with_file_name(reordered_file);
    let reordered =
        fs::read(&reordered_seed).map_err(|e| format!("{}: {e}", reordered_seed.display()))?;
    if sha256::hex(&reordered) != "946ac59417d07672df8b151a4c24093d1cc241453c8a9835cafe5fdb1aa3ed0b"
    {
        return Err("Reordered QuickTime AAC range seed changed".into());
    }
    write(&output.join(reordered_file), &reordered)?;
    cases.extend([
        mp4_range_case(
            "quicktime-aac-reordered-open",
            reordered_file,
            &reordered,
            [],
            (274, 61_802, 11_057_392_877_255_542_627),
        ),
        mp4_range_case(
            "quicktime-aac-reordered-seek",
            reordered_file,
            &reordered,
            ["26880"],
            (141, 30_781, 3_570_639_560_812_143_604),
        ),
    ]);
    let fragmented_file = "avc-aac-quicktime-fragmented.mov";
    let fragmented_seed = surround_seed.with_file_name(fragmented_file);
    let fragmented =
        fs::read(&fragmented_seed).map_err(|e| format!("{}: {e}", fragmented_seed.display()))?;
    if sha256::hex(&fragmented)
        != "be592508645005099c312154a45504c5bb5be002d9616cc94af399394e493b83"
    {
        return Err("Fragmented QuickTime AAC range seed changed".into());
    }
    write(&output.join(fragmented_file), &fragmented)?;
    cases.extend([
        mp4_range_case(
            "quicktime-aac-fragmented-open",
            fragmented_file,
            &fragmented,
            [],
            (93, 39_981, 1_939_830_974_683_508_522),
        ),
        mp4_range_case(
            "quicktime-aac-fragmented-seek",
            fragmented_file,
            &fragmented,
            ["4096"],
            (73, 30_733, 1_084_237_239_961_408_002),
        ),
    ]);
    let eight_channel_file = "avc-aac-quicktime-7-1.mov";
    let eight_channel_seed = surround_seed.with_file_name(eight_channel_file);
    let eight_channel = fs::read(&eight_channel_seed)
        .map_err(|e| format!("{}: {e}", eight_channel_seed.display()))?;
    if sha256::hex(&eight_channel)
        != "005afe6563563ff5af1eee044f68759a188fe75079cf9e74745d43d5b2231c3c"
    {
        return Err("QuickTime 7.1 AAC range seed changed".into());
    }
    write(&output.join(eight_channel_file), &eight_channel)?;
    cases.extend([
        mp4_range_case(
            "quicktime-aac-7-1-open",
            eight_channel_file,
            &eight_channel,
            [],
            (274, 92_570, 4_686_448_036_394_174_807),
        ),
        mp4_range_case(
            "quicktime-aac-7-1-seek",
            eight_channel_file,
            &eight_channel,
            ["26880"],
            (141, 47_093, 5_018_453_331_173_239_581),
        ),
    ]);
    let hinted_file = "avc-aac-rtp-hints.mp4";
    let hinted_seed = paths
        .root
        .join("crates/playback/tests/fixtures/mp4")
        .join(hinted_file);
    let hinted = fs::read(&hinted_seed).map_err(|e| format!("{}: {e}", hinted_seed.display()))?;
    if sha256::hex(&hinted) != "93188e58d7231bd9d90d97af6db4a0813cbaf2645cc577ca27b5ed94f7975273" {
        return Err("RTP hint MP4 range seed changed".into());
    }
    write(&output.join(hinted_file), &hinted)?;
    cases.extend([
        mp4_range_case(
            "rtp-hints-open",
            hinted_file,
            &hinted,
            [],
            (289, 72_260, 16_322_489_954_875_018_336),
        ),
        mp4_range_case(
            "rtp-hints-seek",
            hinted_file,
            &hinted,
            ["26880"],
            (145, 35_398, 5_283_456_504_139_288_625),
        ),
    ]);
    let program_file = "avc-aac-program.mov";
    let program_seed = paths
        .root
        .join("crates/playback/tests/fixtures/mp4")
        .join(program_file);
    let program =
        fs::read(&program_seed).map_err(|error| format!("{}: {error}", program_seed.display()))?;
    if sha256::hex(&program) != "94d4bb82ba6895b4b1de5408ea028b0643eaf838a211724343ab6d09ff9c7cd9" {
        return Err("AAC program range seed changed".into());
    }
    write(&output.join(program_file), &program)?;
    cases.extend([
        mp4_range_case(
            "aac-program-open",
            program_file,
            &program,
            [],
            (174, 91_514, 9_360_453_060_203_789_492),
        ),
        mp4_range_case(
            "aac-program-seek",
            program_file,
            &program,
            ["24000"],
            (102, 54_337, 7_863_734_754_543_817_612),
        ),
    ]);
    for (name, hash, folds) in [
        (
            "fragmented-subtitles",
            "0ceb6b7d7773a8cec5d2f963219da627625266976db03abec2e2cb81ad9941f1",
            [
                (229, 47_344, 17_268_720_163_590_035_113),
                (229, 47_344, 17_268_720_163_590_035_113),
                (172, 35_623, 9_383_543_265_607_670_677),
                (60, 11_998, 2_935_735_271_173_150_781),
            ],
        ),
        (
            "fragmented-subtitle-edit",
            "b87060c003dda2d673805d7860206f70902280aa1a67b6b30bde8092cd30faef",
            [
                (228, 47_342, 4_913_362_454_912_207_988),
                (228, 47_342, 4_913_362_454_912_207_988),
                (173, 35_629, 17_500_664_033_615_905_035),
                (61, 12_004, 15_718_313_594_074_699_357),
            ],
        ),
    ] {
        let file = format!("{name}.mp4");
        let source = paths
            .root
            .join("crates/playback/tests/fixtures/mp4")
            .join(&file);
        let bytes = fs::read(&source).map_err(|error| format!("{}: {error}", source.display()))?;
        if sha256::hex(&bytes) != hash {
            return Err(format!("Fragmented subtitle range seed changed: {file}"));
        }
        write(&output.join(&file), &bytes)?;
        for ((operation, target), expected) in [
            ("open", None),
            ("seek-start", Some("0")),
            ("seek-during-cue", Some("24576")),
            ("seek-after-cue", Some("60000")),
        ]
        .into_iter()
        .zip(folds)
        {
            cases.push(mp4_range_case(
                &format!("{name}-{operation}"),
                &file,
                &bytes,
                target,
                expected,
            ));
        }
    }
    let leading_video_file = "avc-leading-edit.mp4";
    let leading_video = leading_video_edit_fixture(&control);
    write(&output.join(leading_video_file), &leading_video)?;
    cases.extend([
        mp4_range_case(
            "leading-video-edit-open",
            leading_video_file,
            &leading_video,
            [],
            (237, 81_478, 9_596_315_584_292_083_372),
        ),
        mp4_range_case(
            "leading-video-edit-seek",
            leading_video_file,
            &leading_video,
            ["28000"],
            (181, 62_042, 5_378_275_097_212_072_522),
        ),
        mp4_range_case(
            "leading-video-edit-seek-before-sync",
            leading_video_file,
            &leading_video,
            ["17535"],
            (237, 81_478, 9_596_315_584_292_083_372),
        ),
        mp4_range_case(
            "leading-video-edit-seek-at-sync",
            leading_video_file,
            &leading_video,
            ["17536"],
            (181, 62_042, 5_378_275_097_212_072_522),
        ),
    ]);
    let trimmed_file = "avc-leading-edit-trimmed.mp4";
    let mut trimmed = leading_video.clone();
    // Start the media edit exactly on the second sync sample's source CTS.
    trimmed[81_782..81_786].copy_from_slice(&18_672_u32.to_be_bytes());
    write(&output.join(trimmed_file), &trimmed)?;
    cases.extend([
        mp4_range_case(
            "leading-video-edit-trimmed-open",
            trimmed_file,
            &trimmed,
            [],
            (225, 69_726, 580_711_317_104_354_027),
        ),
        mp4_range_case(
            "leading-video-edit-trimmed-seek",
            trimmed_file,
            &trimmed,
            ["17536"],
            (169, 50_686, 5_242_818_698_675_809_095),
        ),
    ]);
    let unrepresentable_file = "avc-unrepresentable-edit.mp4";
    let unrepresentable = wide_video_edit_fixture(&leading_video, (1_u64 << 59) - 64, 4_000);
    write(&output.join(unrepresentable_file), &unrepresentable)?;
    cases.push(mp4_range_case(
        "unrepresentable-video-edit-audio-only",
        unrepresentable_file,
        &unrepresentable,
        [],
        (189, 32_517, 3_117_005_324_307_362_295),
    ));
    let signed_endpoint_file = "avc-signed-endpoint-edit.mp4";
    let mut exact_clock = leading_video.clone();
    // Use the video time base as the movie time base. Scale the audio
    // edit to preserve its duration while putting the video end at i64::MAX.
    exact_clock[81_554..81_558].copy_from_slice(&16_000_u32.to_be_bytes());
    exact_clock[81_558..81_562].copy_from_slice(&(4_096_u32 * 16).to_be_bytes());
    let audio_edit = exact_clock[81_790..]
        .windows(4)
        .position(|kind| kind == b"elst")
        .expect("audio edit list")
        + 81_790;
    let span = audio_edit + 12..audio_edit + 16;
    let duration = u32::from_be_bytes(exact_clock[span.clone()].try_into().expect("edit duration"));
    exact_clock[span].copy_from_slice(&(duration * 16).to_be_bytes());
    let signed_endpoint = wide_video_edit_fixture(&exact_clock, i64::MAX as u64 - 64_000, 64_000);
    write(&output.join(signed_endpoint_file), &signed_endpoint)?;
    cases.push(mp4_range_case(
        "signed-video-edit-endpoint-audio-only",
        signed_endpoint_file,
        &signed_endpoint,
        [],
        (189, 32_517, 3_117_005_324_307_362_295),
    ));
    let short_file = "avc-leading-edit-short-reordered.mp4";
    let mut short = leading_video.clone();
    // Cut between presentation ticks 1328 and 1344 relative to the
    // second sync sample, leaving a reordered decode tail.
    short[81_778..81_782].copy_from_slice(&84_u32.to_be_bytes());
    short[81_782..81_786].copy_from_slice(&18_672_u32.to_be_bytes());
    write(&output.join(short_file), &short)?;
    cases.push(mp4_range_case(
        "leading-video-edit-short-reordered",
        short_file,
        &short,
        [],
        (202, 47_093, 7_610_120_524_339_765_167),
    ));
    let overlapping_file = "forward-avc-empty-edit-overlapping-sync.mp4";
    let overlapping = fs::read(
        paths
            .root
            .join("crates/playback/tests/fixtures/mp4")
            .join(overlapping_file),
    )
    .map_err(|error| format!("{overlapping_file}: {error}"))?;
    write(&output.join(overlapping_file), &overlapping)?;
    cases.extend([
        mp4_range_case(
            "leading-video-edit-overlapping-sync-open",
            overlapping_file,
            &overlapping,
            [],
            (18, 2_827, 2_951_212_463_114_411_726),
        ),
        mp4_range_case(
            "leading-video-edit-overlapping-sync-seek",
            overlapping_file,
            &overlapping,
            ["27"],
            (17, 2_651, 7_260_646_860_981_280_469),
        ),
    ]);
    cases.extend(mp4_range_fate_cases(&paths.root)?);
    let count = cases.len();
    paths.manifest(
        "features/mp4-range/corpus.json",
        &Value::object([
            ("schema", Value::int(1)),
            ("directory", Value::str(".research/mp4-range-fixtures")),
            ("cases", Value::Array(cases)),
        ]),
    )?;
    Ok(format!("MP4 range corpus: {count} playback comparisons"))
}

// The pinned seed's media precedes the movie box, so chunk offsets stay put.
fn leading_video_edit_fixture(seed: &[u8]) -> Vec<u8> {
    let leading = [96, u32::MAX, 1 << 16].map(u32::to_be_bytes).concat();
    let mut data = seed.to_vec();
    for at in [81_526, 81_642, 81_742, 81_750] {
        let size = u32::from_be_bytes(seed[at..at + 4].try_into().expect("box size"));
        data[at..at + 4].copy_from_slice(&(size + leading.len() as u32).to_be_bytes());
    }
    // Extend the movie and video track durations to include the delay.
    for at in [81_558, 81_678] {
        data[at..at + 4].copy_from_slice(&4096_u32.to_be_bytes());
    }
    data[81_762..81_766].copy_from_slice(&2_u32.to_be_bytes());
    data.splice(81_766..81_766, leading);
    data
}

fn wide_video_edit_fixture(seed: &[u8], gap: u64, duration: u64) -> Vec<u8> {
    let mut data = seed.to_vec();
    for at in [81_526, 81_642, 81_742, 81_750] {
        let size = u32::from_be_bytes(seed[at..at + 4].try_into().expect("box size"));
        data[at..at + 4].copy_from_slice(&(size + 16).to_be_bytes());
    }
    data[81_758] = 1;
    let mut edits = Vec::new();
    for (duration, media_start) in [(gap, -1_i64), (duration, 2_672)] {
        edits.extend(duration.to_be_bytes());
        edits.extend(media_start.to_be_bytes());
        edits.extend((1_u32 << 16).to_be_bytes());
    }
    data.splice(81_766..81_790, edits);
    data
}

fn mp4_opus_composition_fixture(seed: &[u8]) -> Vec<u8> {
    // Move the second video keyframe's presentation by 40 ms. Keep decode
    // timing and payloads intact and account for the added box in chunk offsets.
    let mut offsets = [40_u32.to_be_bytes(), *b"ctts", [0; 4], 3_u32.to_be_bytes()].concat();
    for (count, ticks) in [(50_u32, 0_u32), (1, 640), (29, 0)] {
        offsets.extend_from_slice(&count.to_be_bytes());
        offsets.extend_from_slice(&ticks.to_be_bytes());
    }
    let grow = offsets.len() as u32;
    let mut data = seed.to_vec();
    for at in [32, 148, 284, 369, 433] {
        let size = u32::from_be_bytes(seed[at..at + 4].try_into().expect("box size"));
        data[at..at + 4].copy_from_slice(&(size + grow).to_be_bytes());
    }
    for table in [1048, 2508] {
        let count = u32::from_be_bytes(
            seed[table + 12..table + 16]
                .try_into()
                .expect("chunk count"),
        );
        for at in (table + 16..).step_by(4).take(count as usize) {
            let chunk = u32::from_be_bytes(seed[at..at + 4].try_into().expect("chunk offset"));
            data[at..at + 4].copy_from_slice(&(chunk + grow).to_be_bytes());
        }
    }
    data.splice(1384..1384, offsets);
    data
}

fn mp4_range_case<'a>(
    id: &str,
    file: &str,
    data: &[u8],
    arguments: impl IntoIterator<Item = &'a str>,
    expected: (u32, u32, u64),
) -> Value {
    authored(
        id,
        file,
        data,
        vec![
            ("arguments", Value::strings(arguments)),
            ("expected", mp4_range_expected(expected)),
        ],
    )
}

fn mp4_range_expected((packets, bytes, digest): (u32, u32, u64)) -> Value {
    Value::object([
        ("packets", Value::int(packets)),
        ("bytes", Value::int(bytes)),
        ("digest", Value::int(digest)),
    ])
}

fn mp4_range_fate_cases(root: &Path) -> Result<Vec<Value>, String> {
    let registry = json::read(&root.join("harness/fate/samples.json"))?;
    let samples = registry
        .get("samples")
        .and_then(Value::as_array)
        .ok_or("missing FATE sample registry")?;
    let mut cases = Vec::new();
    for (file, operations) in [
        (
            "mov/mp4-init-nonkeyframe.mp4",
            [
                (
                    "fate-non-sync-prefix-open",
                    None,
                    (293, 1_158_487, 4_548_821_196_215_711_946),
                ),
                (
                    "fate-non-sync-prefix-seek",
                    Some("91091"),
                    (72, 317_984, 3_463_143_097_373_344_921),
                ),
            ],
        ),
        (
            "mov/mov_stream_shorter_than_movie.mov",
            [
                (
                    "fate-shorter-track-open",
                    None,
                    (97, 74_078, 17_037_965_405_558_180_766),
                ),
                (
                    "fate-shorter-track-seek",
                    Some("9216"),
                    (97, 74_078, 17_037_965_405_558_180_766),
                ),
            ],
        ),
    ] {
        let path = format!("fate/{file}");
        let sha256 = samples
            .iter()
            .find(|sample| sample.get("path").and_then(Value::as_str) == Some(&path))
            .and_then(|sample| sample.get("sha256").and_then(Value::as_str))
            .ok_or_else(|| format!("missing FATE sample hash for {file}"))?;
        for (id, target, expected) in operations {
            cases.push(Value::object([
                ("id", Value::str(id)),
                ("profile", Value::str(id)),
                ("file", Value::str(file)),
                ("sha256", Value::str(sha256)),
                ("rights", Value::str("fetched-not-redistributed")),
                ("source", Value::str(format!("fate-suite/{file}"))),
                ("arguments", Value::strings(target)),
                ("expected", mp4_range_expected(expected)),
            ]));
        }
    }
    Ok(cases)
}

fn mp4_range_entries(paths: &Paths, output: &Path) -> Result<Vec<Value>, String> {
    let seed = |name: &str, expected: &str| {
        let file = paths.root.join("crates/playback/tests/fixtures").join(name);
        let bytes = fs::read(&file).map_err(|error| format!("{}: {error}", file.display()))?;
        if sha256::hex(&bytes) != expected {
            return Err(format!("MP4 range seed changed: {name}"));
        }
        Ok(bytes)
    };
    let hevc = seed(
        "mp4/encoded-hevc-aac-front.mp4",
        "94113774ce6260e885c685713a1e4a35c76d997ba49c0d62a669396649d3d6f9",
    )?;
    let av1 = seed(
        "av1/six-frames.mp4",
        "76383e7d9d646a2873ed6e8af7e52b48903b7a9a1fc95f1d807575b90c66b9c6",
    )?;
    // Retag the sole video sample description in each pinned seed. The
    // decoder configuration and samples are the original authored bytes.
    let mut cases = Vec::new();
    for (tag, source, offset, original, seek, open_fold, seek_fold) in [
        (
            "dvh1",
            &hevc,
            421,
            b"hvc1",
            "40",
            (4, 3438, 265_368_919_262_385_015),
            (4, 3438, 265_368_919_262_385_015),
        ),
        (
            "dvhe",
            &hevc,
            421,
            b"hvc1",
            "40",
            (4, 3438, 6_289_861_727_786_914_679),
            (4, 3438, 6_289_861_727_786_914_679),
        ),
        (
            "dav1",
            &av1,
            461,
            b"av01",
            "16384",
            (6, 4097, 1_285_709_537_707_954_380),
            (3, 2192, 4_884_662_521_198_875_690),
        ),
    ] {
        let mut data = source.clone();
        let entry = data
            .get_mut(offset..offset + 4)
            .ok_or("missing MP4 range sample entry")?;
        if entry != original {
            return Err("unexpected MP4 range sample entry".into());
        }
        entry.copy_from_slice(tag.as_bytes());
        let file = format!("{tag}.mp4");
        write(&output.join(&file), &data)?;
        cases.push(mp4_range_case(
            &format!("{tag}-open"),
            &file,
            &data,
            None,
            open_fold,
        ));
        cases.push(mp4_range_case(
            &format!("{tag}-seek"),
            &file,
            &data,
            Some(seek),
            seek_fold,
        ));
    }
    Ok(cases)
}

/// One manifest row for an authored fixture.
pub(crate) fn authored(name: &str, file: &str, data: &[u8], extra: Vec<(&str, Value)>) -> Value {
    let mut row = vec![
        ("id", Value::str(name)),
        ("profile", Value::str(name)),
        ("file", Value::str(file)),
        ("sha256", Value::str(sha256::hex(data))),
        ("rights", Value::str("authored-synthetic")),
    ];
    row.extend(extra);
    Value::object(row)
}

/// Packets and codec configuration of the recorded reference trace.
pub struct Source {
    data: Value,
}

impl Source {
    pub fn load(root: &Path) -> Result<Self, String> {
        let trace = json::read(&root.join(SOURCE_TRACE))?;
        let data = trace
            .get("data")
            .cloned()
            .ok_or("source trace has no data")?;
        Ok(Source { data })
    }

    fn list(&self, key: &str) -> &[Value] {
        self.data
            .get(key)
            .and_then(Value::as_array)
            .unwrap_or_default()
    }

    fn packet(&self, keep: impl Fn(&Value) -> bool) -> Result<Vec<u8>, String> {
        let packet = self
            .list("packets")
            .iter()
            .find(|p| keep(p))
            .ok_or("no matching source packet")?;
        unhex(
            packet
                .get("payload")
                .and_then(Value::as_str)
                .ok_or("packet without payload")?,
        )
    }

    fn track_field(&self, keep: impl Fn(&Value) -> bool, field: &str) -> Result<Vec<u8>, String> {
        let track = self
            .list("tracks")
            .iter()
            .find(|t| keep(t))
            .ok_or("no matching source track")?;
        unhex(
            track
                .get(field)
                .and_then(Value::as_str)
                .ok_or("track without codec private data")?,
        )
    }

    fn on_track(index: i64) -> impl Fn(&Value) -> bool {
        move |p| p.get("track").and_then(Value::as_f64) == Some(index as f64)
    }

    /// The first AAC packet.
    fn audio_packet(&self) -> Result<Vec<u8>, String> {
        self.packet(Self::on_track(1))
    }

    /// The first video packet, and the first video key frame.
    fn video_packet(&self, key: bool) -> Result<Vec<u8>, String> {
        let on_video = Self::on_track(0);
        self.packet(move |p| on_video(p) && (!key || p.get("key").is_some_and(Value::truthy)))
    }
}

// ---------------------------------------------------------------------------
// Base corpus: canonical encoded fixtures plus structural edge cases.

const STRUCTURAL: [&str; 8] = [
    "unknown-cluster",
    "xiph-lace",
    "fixed-lace",
    "ebml-lace",
    "negative-block-time",
    "blockgroup-reference",
    "codec-delay",
    "discard-padding",
];

pub fn structural(profile: &str) -> Vec<u8> {
    let mut track = cat([
        &u(0xD7, 1),
        &u(0x73C5, 1),
        &u(0x83, 2),
        &e(0x86, b"A_PCM/INT/LIT"),
    ]);
    track.extend(u(0x23E383, 1_000_000));
    track.extend(e(
        0xE1,
        &cat([
            &u(0x9F, 1),
            &u(0x6264, 16),
            &e(0xB5, &8000f64.to_be_bytes()),
        ]),
    ));
    if profile == "codec-delay" {
        track.extend(u(0x56AA, 2_000_000));
    }
    let tracks = e(TRACKS, &e(0xAE, &track));
    let flags = match profile {
        "xiph-lace" => 0x82,
        "fixed-lace" => 0x84,
        "ebml-lace" => 0x86,
        _ => 0x80,
    };
    let relative: i16 = if profile == "negative-block-time" {
        -4
    } else {
        0
    };
    let mut block = cat([b"\x81", &relative.to_be_bytes(), &[flags]]);
    match profile {
        "xiph-lace" => block.extend(cat([b"\x02\x02\x02", &[0, 1, 2, 3, 4, 5]])),
        "fixed-lace" => block.extend(cat([b"\x02", &[0, 1, 2, 3, 4, 5]])),
        "ebml-lace" => block.extend(cat([b"\x02\x82\xbf", &[0, 1, 2, 3, 4, 5]])),
        _ => block.extend(b"\x00\x01"),
    }
    let payload = if matches!(profile, "blockgroup-reference" | "discard-padding") {
        let mut group = cat([&e(0xA1, &block), &u(0x9B, 1)]);
        if profile == "blockgroup-reference" {
            group.extend(e(0xFB, b"\xff"));
        } else {
            group.extend(e(0x75A2, &1_000_000i32.to_be_bytes()));
        }
        cat([&u(0xE7, 0), &e(0xA0, &group)])
    } else {
        cat([&u(0xE7, 0), &e(0xA3, &block)])
    };
    let cluster = if profile == "unknown-cluster" {
        cat([
            b"\x1f\x43\xb6\x75\xff",
            &payload,
            &e(CLUSTER, &cat([&u(0xE7, 10), &e(0xA3, &block)])),
        ])
    } else {
        e(CLUSTER, &payload)
    };
    cat([
        &header(),
        b"\x18\x53\x80\x67\x01\xff\xff\xff\xff\xff\xff\xff",
        &e(INFO, &u(0x2AD7B1, 1_000_000)),
        &tracks,
        &cluster,
    ])
}

fn base(paths: &Paths) -> Result<String, String> {
    let output = paths.fixtures("fixtures")?;
    let seeds = paths.root.join("harness/fixtures/encoded");
    let canonical = json::read(&seeds.join("manifest.json"))?;
    let mut cases = Vec::new();
    for case in canonical
        .get("cases")
        .and_then(Value::as_array)
        .unwrap_or_default()
    {
        let field = |key: &str| {
            case.get(key)
                .and_then(Value::as_str)
                .ok_or(format!("canonical case without {key}"))
        };
        let (id, name, sha) = (field("id")?, field("file")?, field("sha256")?);
        if name.contains('/') || name.contains('\\') || name == ".." || name.is_empty() {
            return Err("invalid canonical fixture name".into());
        }
        let seed = fs::read(seeds.join(name)).map_err(|e| format!("{name}: {e}"))?;
        if sha256::hex(&seed) != sha {
            return Err(format!("canonical fixture changed: {name}"));
        }
        let path = output.join(name);
        if path.exists() {
            let cached = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            if sha256::hex(&cached) != sha {
                return Err(format!("cached fixture changed: {name}"));
            }
        } else {
            write(&path, &seed)?;
        }
        cases.push((id.to_owned(), name.to_owned()));
    }
    for profile in STRUCTURAL {
        let name = format!("{profile}.mkv");
        write(&output.join(&name), &structural(profile))?;
        cases.push((profile.to_owned(), name));
    }
    let mut rows = Vec::new();
    for (id, name) in &cases {
        let data = fs::read(output.join(name)).map_err(|e| format!("{name}: {e}"))?;
        rows.push(authored(id, name, &data, vec![]));
    }
    // The generator label is recorded corpus data and stays as first written.
    let manifest = Value::object([
        ("schema", Value::int(1)),
        (
            "status",
            Value::str("original synthetic corpus, not upstream FATE execution"),
        ),
        ("generator", Value::str("tools/generate-corpus.py")),
        ("cases", Value::Array(rows)),
    ]);
    let path = paths.manifest("features/matroska-demux/corpus.json", &manifest)?;
    Ok(format!(
        "Materialized {} cases: {}",
        cases.len(),
        path.display()
    ))
}

// ---------------------------------------------------------------------------
// Header removal (ContentCompAlgo 3).

fn audio_track(codec: &[u8], private: &[u8], rate: f64, encodings: &[u8]) -> Vec<u8> {
    cat([
        &u(0xD7, 1),
        &u(0x73C5, 1),
        &u(0x83, 2),
        &e(0x86, codec),
        &e(0x63A2, private),
        &u(0x23E383, 1_000_000),
        &e(
            0xE1,
            &cat([&u(0x9F, 1), &u(0x6264, 16), &float64(0xB5, rate)]),
        ),
        encodings,
    ])
}

fn single_block_file(track: &[u8], block: &[u8]) -> Vec<u8> {
    let segment = cat([
        &e(INFO, &u(0x2AD7B1, 1_000_000)),
        &e(TRACKS, &e(0xAE, track)),
        &e(CLUSTER, &cat([&u(0xE7, 0), &e(0xA3, block)])),
    ]);
    cat([&header(), &e(SEGMENT, &segment)])
}

pub fn header_removal_case(
    source: &Source,
    scope: u64,
    lace: bool,
    aac: bool,
) -> Result<Vec<u8>, String> {
    let stripped: &[u8] = if aac { b"\x11\x88" } else { b"\x55\xaa" };
    let private: &[u8] = if aac {
        b"\x56\xe5\x00"
    } else if scope & 2 != 0 {
        b"cd"
    } else {
        b""
    };
    let encoding = e(
        0x6D80,
        &e(
            0x6240,
            &cat([
                &u(0x5032, scope),
                &e(0x5034, &cat([&u(0x4254, 3), &e(0x4255, stripped)])),
            ]),
        ),
    );
    let (codec, rate): (&[u8], f64) = if aac {
        (b"A_AAC", 48000.0)
    } else {
        (b"A_PCM/INT/LIT", 8000.0)
    };
    let track = audio_track(codec, private, rate, &encoding);
    let block = if aac {
        cat([b"\x81\x00\x00\x80", &source.audio_packet()?])
    } else if lace {
        b"\x81\x00\x00\x84\x01\x00\x01\x02\x03".to_vec()
    } else {
        b"\x81\x00\x00\x80".to_vec()
    };
    Ok(single_block_file(&track, &block))
}

fn header_removal(paths: &Paths, source: &Source) -> Result<String, String> {
    let output = paths.fixtures("header-fixtures")?;
    let mut rows = Vec::new();
    for (name, scope, lace, aac) in [
        ("header-empty", 1, false, false),
        ("header-lace", 1, true, false),
        ("header-private", 2, false, true),
        ("header-both", 3, false, false),
    ] {
        let data = header_removal_case(source, scope, lace, aac)?;
        let file = format!("{name}.mkv");
        write(&output.join(&file), &data)?;
        rows.push(authored(name, &file, &data, vec![]));
    }
    let count = rows.len();
    paths.manifest(
        "features/matroska-header-removal/corpus.json",
        &Value::object([("schema", Value::int(1)), ("cases", Value::Array(rows))]),
    )?;
    Ok(format!("Generated {count} header-removal cases"))
}

// ---------------------------------------------------------------------------
// zlib content compression (ContentCompAlgo 0).

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Stored,
    Fixed,
    Dynamic,
}

#[derive(Clone, Copy, Debug)]
pub struct ZlibCase {
    pub kind: Kind,
    pub scope: u64,
    /// 0 none, 1 Xiph, 2 fixed-size, 3 EBML lacing.
    pub lace: u8,
    pub aac: bool,
    pub mixed: bool,
    pub empty: bool,
}

impl Default for ZlibCase {
    fn default() -> Self {
        ZlibCase {
            kind: Kind::Dynamic,
            scope: 1,
            lace: 0,
            aac: false,
            mixed: false,
            empty: false,
        }
    }
}

fn deflate(data: &[u8], kind: Kind) -> Result<Vec<u8>, String> {
    match kind {
        Kind::Stored => zlib::compress(data, 0, Strategy::Default),
        Kind::Fixed => zlib::compress(data, 6, Strategy::Fixed),
        Kind::Dynamic => zlib::compress(data, 6, Strategy::Default),
    }
}

pub fn zlib_case(source: &Source, c: ZlibCase) -> Result<Vec<u8>, String> {
    let mut payload = if c.empty {
        Vec::new()
    } else if c.kind == Kind::Stored {
        let mut rng = PyRandom::new(1951);
        (0..32_768).map(|_| rng.byte()).collect()
    } else {
        let mut unit =
            b"bounded zlib track, signed timestamps, cues and decoder preroll. ".to_vec();
        unit.extend(0..32u8);
        unit.repeat(256)
    };
    if c.aac {
        payload = source.audio_packet()?;
    }
    let mut private: Vec<u8> = if c.aac {
        b"\x11\x88\x56\xe5\x00".to_vec()
    } else {
        b"abcd".to_vec()
    };
    let stripped: Vec<u8> = if c.mixed {
        payload[..4.min(payload.len())].to_vec()
    } else {
        Vec::new()
    };
    let encoded = if c.scope & 1 != 0 {
        deflate(&payload[stripped.len()..], c.kind)?
    } else {
        payload.clone()
    };
    if c.scope & 2 != 0 {
        private = deflate(&private, c.kind)?;
    }
    let mut entries = e(
        0x6240,
        &cat([
            &u(0x5031, u64::from(c.mixed)),
            &u(0x5032, c.scope),
            &e(0x5034, &u(0x4254, 0)),
        ]),
    );
    if c.mixed {
        entries.extend(e(
            0x6240,
            &cat([
                &u(0x5031, 0),
                &u(0x5032, 1),
                &e(0x5034, &cat([&u(0x4254, 3), &e(0x4255, &stripped)])),
            ]),
        ));
    }
    let (codec, rate): (&[u8], f64) = if c.aac {
        (b"A_AAC", 48000.0)
    } else {
        (b"A_PCM/INT/LIT", 8000.0)
    };
    let track = audio_track(codec, &private, rate, &e(0x6D80, &entries));
    // Two equal-size frames, testing each legal lacing scheme independently.
    let twice = encoded.repeat(2);
    let body = match c.lace {
        1 => {
            let size = encoded.len();
            let mut sizes = vec![255u8; size / 255];
            sizes.push((size % 255) as u8);
            cat([b"\x01", &sizes, &twice])
        }
        2 => cat([b"\x01", &twice]),
        3 => cat([b"\x01", &vint(encoded.len() as u64, None), &twice]),
        _ => encoded,
    };
    let block = cat([b"\x81\x00\x00", &[0x80 | (c.lace * 2)], &body]);
    Ok(single_block_file(&track, &block))
}

fn delivery_contract(
    id: &str,
    directory: &str,
    operation: &str,
    contract: &[&str],
    profiles: Vec<Value>,
) -> Value {
    Value::object([
        ("schema", Value::int(1)),
        ("id", Value::str(id)),
        ("runner", Value::str("cargo xtask report")),
        ("corpus_directory", Value::str(directory)),
        ("operation", Value::str(operation)),
        ("contract", Value::strings(contract.iter().copied())),
        ("required_profiles", Value::Array(profiles)),
        (
            "required_targets",
            Value::strings([
                "aarch64-unknown-linux-gnu",
                "thumbv7neon-unknown-linux-gnueabihf",
            ]),
        ),
        ("minimum_pairs", Value::int(30)),
        ("confidence", Value::float(0.95)),
        (
            "pending_module_requirements",
            Value::strings([
                "remaining container features",
                "complete applicable FATE coverage",
                "deferred targets",
            ]),
        ),
    ])
}

fn profiles_of(rows: &[Value]) -> Vec<Value> {
    rows.iter()
        .filter_map(|r| r.get("profile").cloned())
        .collect()
}

fn zlib_matrix(paths: &Paths, source: &Source) -> Result<String, String> {
    let output = paths.fixtures("zlib-fixtures")?;
    let d = ZlibCase::default();
    let mut matrix = vec![
        (
            "zlib-stored".to_owned(),
            ZlibCase {
                kind: Kind::Stored,
                ..d
            },
        ),
        (
            "zlib-fixed".to_owned(),
            ZlibCase {
                kind: Kind::Fixed,
                ..d
            },
        ),
        ("zlib-dynamic".to_owned(), d),
        ("zlib-empty".to_owned(), ZlibCase { empty: true, ..d }),
        (
            "zlib-private".to_owned(),
            ZlibCase {
                scope: 2,
                aac: true,
                ..d
            },
        ),
        ("zlib-both".to_owned(), ZlibCase { scope: 3, ..d }),
        ("zlib-mixed".to_owned(), ZlibCase { mixed: true, ..d }),
    ];
    for (name, lace) in [("xiph", 1), ("fixed-lace", 2), ("ebml", 3)] {
        matrix.push((format!("zlib-{name}"), ZlibCase { lace, ..d }));
    }
    let mut rows = Vec::new();
    for (name, case) in matrix {
        let data = zlib_case(source, case)?;
        let file = format!("{name}.mkv");
        write(&output.join(&file), &data)?;
        rows.push(authored(&name, &file, &data, vec![]));
    }
    let contract = delivery_contract(
        "matroska-zlib",
        ".research/zlib-fixtures",
        "container-demux-v1",
        &[
            "RFC 1950 checksum and wrapper",
            "RFC 1951 stored/fixed/dynamic blocks",
            "ContentEncoding scopes 1/2/3",
            "all lacing schemes",
            "ordered mixed header/zlib encodings",
            "exact source and FFmpeg packet times",
            "bounded decoded output, expansion ratio, work and cancellation",
        ],
        profiles_of(&rows),
    );
    let count = rows.len();
    paths.manifest(
        "features/matroska-zlib/corpus.json",
        &Value::object([("schema", Value::int(1)), ("cases", Value::Array(rows))]),
    )?;
    paths.manifest("features/matroska-zlib/contract.json", &contract)?;
    Ok(format!("Generated {count} zlib cases"))
}

// ---------------------------------------------------------------------------
// Cues, SeekHead and preroll.

#[derive(Clone, Copy, Default)]
struct SeekCase {
    preroll: u64,
    delay: u64,
    relative: bool,
    missing: bool,
    sparse: bool,
    unknown: bool,
    front: bool,
}

fn seek_case(source: &Source, c: SeekCase) -> Result<Vec<u8>, String> {
    let packet = source.video_packet(true)?;
    let private = source.track_field(|_| true, "private")?;
    let video = cat([
        &u(0xD7, 1),
        &u(0x73C5, 1),
        &u(0x83, 1),
        &e(0x86, b"V_MPEG4/ISO/AVC"),
        &e(0x63A2, &private),
        &u(0x23E383, 500_000_000),
        &e(0xE0, &cat([&u(0xB0, 160), &u(0xBA, 90)])),
    ]);
    let audio = cat([
        &u(0xD7, 2),
        &u(0x73C5, 2),
        &u(0x83, 2),
        &e(0x86, b"A_PCM/INT/LIT"),
        &u(0x23E383, 250_000_000),
        &u(0x56BB, c.preroll),
        &u(0x56AA, c.delay),
        &e(
            0xE1,
            &cat([&u(0x9F, 1), &u(0x6264, 16), &float64(0xB5, 8000.0)]),
        ),
    ]);
    let tracks = e(TRACKS, &cat([&e(0xAE, &video), &e(0xAE, &audio)]));
    let info = e(INFO, &u(0x2AD7B1, 1_000_000));
    let block = |track: u8, offset: i16, payload: &[u8], key: bool| {
        e(
            0xA3,
            &cat([
                &[0x80 + track],
                &offset.to_be_bytes(),
                &[if key { 0x80 } else { 0 }],
                payload,
            ]),
        )
    };
    let pcm: Vec<u8> = (0..32).collect();
    let mut clusters = Vec::new();
    let mut relative_positions = Vec::new();
    for time in (0..16_000).step_by(1000) {
        let timestamp = u(0xE7, time);
        let audio_first = block(2, 0, &pcm, true);
        let body = cat([
            &timestamp,
            &audio_first,
            &block(1, 0, &packet, true),
            &block(2, 250, &pcm, true),
            &block(1, 500, &packet, false),
            &block(2, 500, &pcm, true),
            &block(2, 750, &pcm, true),
        ]);
        relative_positions.push((timestamp.len() + audio_first.len()) as u64);
        clusters.push(if c.unknown {
            cat([b"\x1f\x43\xb6\x75\xff", &body])
        } else {
            e(CLUSTER, &body)
        });
    }
    let head = |position: u64| {
        e(
            0x114D9B74,
            &e(
                0x4DBB,
                &cat([
                    &e(0x53AB, b"\x1c\x53\xbb\x6b"),
                    &e(0x53AC, &position.to_be_bytes()),
                ]),
            ),
        )
    };
    let mut metadata = cat([&info, &tracks]);
    if !(c.missing || c.front) {
        metadata.extend(head(0));
    }
    let cues = |offset: u64| {
        let mut entries = Vec::new();
        let mut position = offset;
        for (i, cluster) in clusters.iter().enumerate() {
            if !c.sparse || i % 4 == 0 {
                let mut fields = cat([&u(0xF7, 1), &e(0xF1, &position.to_be_bytes())]);
                if c.relative {
                    fields.extend(cat([&u(0xF0, relative_positions[i]), &u(0x5378, 2)]));
                }
                entries.extend(e(
                    0xBB,
                    &cat([&u(0xB3, i as u64 * 1000), &e(0xB7, &fields)]),
                ));
            }
            position += cluster.len() as u64;
        }
        e(0x1C53BB6B, &entries)
    };
    let all_clusters = clusters.concat();
    let body = if c.missing {
        cat([&metadata, &all_clusters])
    } else if c.front {
        let first = cues(metadata.len() as u64);
        let index = cues((metadata.len() + first.len()) as u64);
        if first.len() != index.len() {
            return Err("front Cues size depends on its own offset".into());
        }
        cat([&metadata, &index, &all_clusters])
    } else {
        let end = (metadata.len() + all_clusters.len()) as u64;
        cat([
            &info,
            &tracks,
            &head(end),
            &all_clusters,
            &cues(metadata.len() as u64),
        ])
    };
    Ok(cat([&header(), &e(SEGMENT, &body)]))
}

fn subtitle_recovery_lace(
    source: &Source,
    block_ticks: i16,
    duration: Option<u64>,
    second_audio: Option<(u64, u32)>,
    tick_ms: i16,
    first_video_ms: i16,
) -> Result<Vec<u8>, String> {
    let picture = source.video_packet(true)?;
    let avcc = source.track_field(|_| true, "private")?;
    let track = |number, kind, codec: &[u8], fields: &[u8]| {
        e(
            0xae,
            &cat([
                &u(0xd7, number),
                &u(0x73c5, number),
                &u(0x83, kind),
                &e(0x86, codec),
                fields,
            ]),
        )
    };
    let video = track(
        1,
        1,
        b"V_MPEG4/ISO/AVC",
        &cat([
            &e(0x63a2, &avcc),
            &u(0x23e383, 125_000_000),
            &e(0xe0, &cat([&u(0xb0, 160), &u(0xba, 96)])),
        ]),
    );
    let audio_track = |number, delay_ns, pre_skip: u16, input_rate: u32| {
        // Two channels, zero gain and mapping family zero.
        let mut opus_head = *b"OpusHead\x01\x02\0\0\0\0\0\0\0\0\0";
        opus_head[10..12].copy_from_slice(&pre_skip.to_le_bytes());
        opus_head[12..16].copy_from_slice(&input_rate.to_le_bytes());
        track(
            number,
            2,
            b"A_OPUS",
            &cat([
                &e(0x63a2, &opus_head),
                &u(0x56aa, delay_ns),
                &u(0x56bb, 80_000_000),
                &e(
                    0xe1,
                    &cat([&u(0x9f, 2), &float64(0xb5, f64::from(input_rate))]),
                ),
            ]),
        )
    };
    let audio = if second_audio.is_some() {
        audio_track(2, 6_875_000, 330, 48_000)
    } else {
        audio_track(2, 6_500_000, 312, 48_000)
    };
    let subtitles = track(3, 17, b"S_TEXT/UTF8", &[]);
    let additional_track =
        second_audio.map_or_else(Vec::new, |(delay, rate)| audio_track(4, delay, 360, rate));
    let tracks = e(
        TRACKS,
        &cat([&video, &audio, &subtitles, &additional_track]),
    );
    let block = |number: u8, offset_ms: i16, payload: &[u8]| {
        e(
            0xa3,
            &cat([
                &[0x80 | number],
                &(offset_ms / tick_ms).to_be_bytes(),
                &[0x80],
                payload,
            ]),
        )
    };
    let silence = b"\xf8\xff\xfe"; // 20 ms Opus packet
    let mut group = e(
        0xa1,
        &cat([
            &[0x82],
            &((1000 - first_video_ms + block_ticks) / tick_ms).to_be_bytes(),
            &[4, 1],
            silence,
            silence,
        ]),
    );
    let tick_ms = tick_ms as u64;
    if let Some(duration) = duration {
        group.extend(u(0x9b, duration / tick_ms));
    }
    let first = e(
        CLUSTER,
        &cat([
            &u(0xe7, first_video_ms as u64 / tick_ms),
            &block(1, 0, &picture),
            &block(3, 1900 - first_video_ms, b"Subtitle across a seek"),
            &e(0xa0, &group),
        ]),
    );
    let second_audio_packet = second_audio.map_or_else(Vec::new, |_| block(4, 110, silence));
    let audio_start = if tick_ms == 1 { 30 } else { 40 };
    let second = e(
        CLUSTER,
        &cat([
            &u(0xe7, 2000 / tick_ms),
            &block(1, 0, &picture),
            &block(2, audio_start, silence),
            &block(2, audio_start + 20, silence),
            &block(2, audio_start + 40, silence),
            &block(2, audio_start + 60, silence),
            &second_audio_packet,
        ]),
    );
    let cue = |time, position| {
        e(
            0xbb,
            &cat([
                &u(0xb3, time),
                &e(0xb7, &cat([&u(0xf7, 1), &u(0xf1, position)])),
            ]),
        )
    };
    let info = e(
        INFO,
        &cat([
            &u(0x2ad7b1, tick_ms * 1_000_000),
            &e(0x4d80, b"Triergon"),
            &e(0x5741, b"Triergon"),
        ]),
    );
    let first_offset = (info.len() + tracks.len()) as u64;
    let cues = e(
        0x1c53bb6b,
        &cat([
            &cue(first_video_ms as u64 / tick_ms, first_offset),
            &cue(2000 / tick_ms, first_offset + first.len() as u64),
        ]),
    );
    Ok(cat([
        &header(),
        &e(SEGMENT, &cat([&info, &tracks, &first, &second, &cues])),
    ]))
}

fn seek(paths: &Paths, source: &Source) -> Result<String, String> {
    let output = paths.fixtures("seek-fixtures")?;
    let d = SeekCase::default();
    let long = 3_000_000_000;
    let cases = [
        ("cues-end", d),
        (
            "cues-relative",
            SeekCase {
                relative: true,
                ..d
            },
        ),
        ("cues-front", SeekCase { front: true, ..d }),
        ("cues-preroll", SeekCase { preroll: long, ..d }),
        (
            "cues-delay-preroll",
            SeekCase {
                preroll: 80_000_000,
                delay: 50_000_000,
                ..d
            },
        ),
        (
            "cues-sparse",
            SeekCase {
                sparse: true,
                preroll: long,
                ..d
            },
        ),
        (
            "cues-unknown-cluster",
            SeekCase {
                unknown: true,
                preroll: long,
                ..d
            },
        ),
        (
            "cues-missing",
            SeekCase {
                missing: true,
                preroll: long,
                ..d
            },
        ),
    ];
    let mut rows = Vec::new();
    for (name, case) in cases {
        let data = seek_case(source, case)?;
        let file = format!("{name}.mkv");
        write(&output.join(&file), &data)?;
        rows.push(authored(
            name,
            &file,
            &data,
            vec![("seek_target_ns", Value::int(7_500_000_000i64))],
        ));
    }
    let mut recovery_cases = Vec::new();
    for (duration_name, duration) in [("zero", Some(0)), ("omitted", None), ("timed", Some(40))] {
        for (position, block_ticks) in [("before-cutoff", 999), ("at-cutoff", 1000)] {
            recovery_cases.push((
                format!("{duration_name}-{position}"),
                block_ticks,
                duration,
                None,
                1,
            ));
        }
    }
    recovery_cases.extend([
        (
            "two-tracks-before-cutoff".into(),
            998,
            None,
            Some((7_500_000, 48_000)),
            1,
        ),
        (
            "two-tracks-at-cutoff".into(),
            999,
            None,
            Some((7_500_000, 48_000)),
            1,
        ),
        (
            "two-tracks-fractional-padding".into(),
            999,
            None,
            Some((7_499_900, 48_000)),
            1,
        ),
        (
            "two-tracks-input-rate".into(),
            998,
            None,
            Some((7_500_000, 16_000)),
            1,
        ),
        ("padding-rounds-to-zero".into(), 1000, None, None, 20),
        ("padding-rounds-to-one-tick".into(), 1000, None, None, 10),
    ]);
    for (detail, block_ticks, duration, second_audio, tick_ms) in recovery_cases {
        let name = format!("cues-opus-{detail}");
        let data = subtitle_recovery_lace(source, block_ticks, duration, second_audio, tick_ms, 0)?;
        let file = format!("{name}.mkv");
        write(&output.join(&file), &data)?;
        rows.push(authored(
            &name,
            &file,
            &data,
            vec![("seek_target_ns", Value::int(2_080_000_000i64))],
        ));
    }
    let name = "cues-opus-before-first-keyframe";
    let file = format!("{name}.mkv");
    let data = subtitle_recovery_lace(source, 1000, None, None, 20, 1000)?;
    write(&output.join(&file), &data)?;
    rows.push(authored(
        name,
        &file,
        &data,
        vec![("seek_target_ns", Value::int(250_000_000))],
    ));
    let contract = delivery_contract(
        "matroska-cues-preroll",
        ".research/seek-fixtures",
        "container-seek-preroll-v1",
        &[
            "bounded Cues/SeekHead lookup",
            "validated CueRelativePosition and CueBlockNumber",
            "sparse and absent index fallback",
            "all-track SeekPreRoll and codec delay",
            "all packets after seek including decode-only preroll",
            "whole audio block selection at the subtitle-recovery cutoff, with zero, omitted and positive lace durations",
            "subtitle-recovery cutoff across audio tracks with distinct initial padding and sample rates",
            "subtitle replay when initial padding rounds to zero or one Segment tick",
            "fresh and after-EOF seeks at zero and 250 ms before a nonzero first indexed keyframe",
            "all six seek probe times on every input",
            "playback retains the reference packet sequence and may prepend checked source audio or subtitle preroll",
            "fresh, repeated and after-EOF seeks",
            "unknown Cluster lengths",
            "seek cancellation, I/O failures and malformed indexes",
        ],
        profiles_of(&rows),
    );
    let count = rows.len();
    paths.manifest(
        "features/matroska-cues-preroll/corpus.json",
        &Value::object([("schema", Value::int(1)), ("cases", Value::Array(rows))]),
    )?;
    paths.manifest("features/matroska-cues-preroll/contract.json", &contract)?;
    Ok(format!("Generated {count} seek cases"))
}

// ---------------------------------------------------------------------------
// Colour and mastering metadata.

/// Ordered Colour fields; a later entry with the same identifier replaces the earlier value in place.
type Fields = Vec<(u32, u64)>;

fn with(base: &Fields, extra: &[(u32, u64)]) -> Fields {
    let mut out = base.clone();
    for &(id, value) in extra {
        match out.iter_mut().find(|(k, _)| *k == id) {
            Some(slot) => slot.1 = value,
            None => out.push((id, value)),
        }
    }
    out
}

const MASTERING: [f64; 10] = [
    0.68, 0.32, 0.265, 0.69, 0.15, 0.06, 0.3127, 0.329, 1000.0, 0.005,
];

/// MasteringMetadata with 4- or 8-byte floats; `partial` keeps only the first
/// primary and the maximum luminance.
pub fn mastering(width: usize, partial: bool, values: &[f64]) -> Vec<u8> {
    let mut body = Vec::new();
    for (i, &value) in values.iter().enumerate() {
        if partial && i != 0 && i != 8 {
            continue;
        }
        let bytes = if width == 4 {
            (value as f32).to_be_bytes().to_vec()
        } else {
            value.to_be_bytes().to_vec()
        };
        body.extend(e(0x55D1 + i as u32, &bytes));
    }
    e(0x55D0, &body)
}

type ColourProfile = (String, Option<Fields>, Vec<u8>, u64);

fn colour_profiles() -> Vec<ColourProfile> {
    let pq: Fields = vec![
        (0x55B1, 9),
        (0x55B2, 10),
        (0x55B9, 1),
        (0x55BA, 16),
        (0x55BB, 9),
    ];
    let master = mastering(8, false, &MASTERING);
    let row = |name: &str, fields: Option<Fields>, extra: Vec<u8>, tracks: u64| {
        (name.to_owned(), fields, extra, tracks)
    };
    let mut rows = vec![
        row("colour-absent", None, vec![], 1),
        row("colour-empty", Some(vec![]), vec![], 1),
        row(
            "colour-sdr",
            Some(vec![(0x55B1, 1), (0x55B9, 1), (0x55BA, 1), (0x55BB, 1)]),
            vec![],
            1,
        ),
        row(
            "colour-rgb-full",
            Some(vec![
                (0x55B1, 0),
                (0x55B2, 8),
                (0x55B9, 2),
                (0x55BA, 13),
                (0x55BB, 1),
            ]),
            vec![],
            1,
        ),
        row(
            "colour-hdr10",
            Some(with(&pq, &[(0x55BC, 1000), (0x55BD, 400)])),
            master.clone(),
            1,
        ),
        row(
            "colour-hdr32",
            Some(pq.clone()),
            mastering(4, false, &MASTERING),
            1,
        ),
        row("colour-hlg", Some(with(&pq, &[(0x55BA, 18)])), vec![], 1),
        row(
            "colour-p3",
            Some(with(&pq, &[(0x55BB, 12)])),
            master.clone(),
            1,
        ),
        row("colour-cll-only", Some(vec![(0x55BC, 1000)]), vec![], 1),
        row("colour-fall-only", Some(vec![(0x55BD, 400)]), vec![], 1),
        row(
            "colour-light-zero",
            Some(vec![(0x55BC, 0), (0x55BD, 0)]),
            vec![],
            1,
        ),
        row("colour-master-empty", Some(vec![]), e(0x55D0, b""), 1),
        row(
            "colour-master-partial",
            Some(pq.clone()),
            mastering(8, true, &MASTERING),
            1,
        ),
        row(
            "colour-master-zero",
            Some(vec![]),
            mastering(8, false, &[0.0; 10]),
            1,
        ),
        row(
            "colour-master-boundary",
            Some(pq.clone()),
            mastering(
                8,
                false,
                &[1.0, 0.0, 0.5, 0.25, 0.125, 0.0625, 0.5, 0.5, 10000.0, 0.0],
            ),
            1,
        ),
        row(
            "colour-subsampling",
            Some(vec![
                (0x55B2, 12),
                (0x55B3, 1),
                (0x55B4, 1),
                (0x55B5, 0),
                (0x55B6, 0),
            ]),
            vec![],
            1,
        ),
        row(
            "colour-many-tracks",
            Some(with(&pq, &[(0x55BC, 4000), (0x55BD, 600)])),
            master,
            64,
        ),
    ];
    for h in 0..3 {
        for v in 0..3 {
            rows.push(row(
                &format!("colour-siting-{h}-{v}"),
                Some(vec![(0x55B7, h), (0x55B8, v)]),
                vec![],
                1,
            ));
        }
    }
    let half_minimum = 0.5 / f64::from(i32::MAX);
    let repeat = |value: f64, luminance: [f64; 2]| {
        let mut values = vec![value; 8];
        values.extend(luminance);
        values
    };
    rows.extend([
        row(
            "colour-empty-elements",
            Some(vec![]),
            cat([
                &e(0x55B1, b""),
                &e(0x55BA, b""),
                &e(0x55BB, b""),
                &e(0x55D0, &e(0x55D9, b"")),
            ]),
            1,
        ),
        row(
            "colour-registry-codes",
            Some(vec![
                (0x55B1, 255),
                (0x55BA, 255),
                (0x55BB, 255),
                (0x55B9, 3),
            ]),
            vec![],
            1,
        ),
        row(
            "colour-luminance-only",
            Some(vec![]),
            e(0x55D0, &cat([&float64(0x55D9, 1000.0), &e(0x55DA, b"")])),
            1,
        ),
        row(
            "colour-primaries-only",
            Some(vec![]),
            e(
                0x55D0,
                &(0..8)
                    .flat_map(|i| float64(0x55D1 + i, 0.5))
                    .collect::<Vec<_>>(),
            ),
            1,
        ),
        row(
            "colour-master-ones",
            Some(vec![]),
            mastering(8, false, &repeat(1.0, [1000.0, 0.0])),
            1,
        ),
        row(
            "colour-master-tiny",
            Some(vec![]),
            mastering(8, false, &repeat(1e-20, [1000.0, 1e-20])),
            1,
        ),
        row(
            "colour-master-half-minimum",
            Some(vec![]),
            mastering(8, false, &repeat(half_minimum, [1000.0, half_minimum])),
            1,
        ),
    ]);
    rows
}

pub fn colour_case(
    source: &Source,
    fields: Option<&Fields>,
    extra: &[u8],
    tracks: u64,
) -> Result<Vec<u8>, String> {
    let private = source.track_field(
        |t| t.get("kind").and_then(Value::as_f64) == Some(1.0),
        "private",
    )?;
    let packet = source.video_packet(false)?;
    let colour = match fields {
        None => Vec::new(),
        Some(fields) => {
            let mut body: Vec<u8> = fields.iter().flat_map(|&(k, v)| u(k, v)).collect();
            body.extend_from_slice(extra);
            e(0x55B0, &body)
        }
    };
    let mut entries = Vec::new();
    let mut blocks = Vec::new();
    for n in 1..=tracks {
        let track = cat([
            &u(0xD7, n),
            &u(0x73C5, n),
            &u(0x83, 1),
            &e(0x86, b"V_MPEG4/ISO/AVC"),
            &e(0x63A2, &private),
            &e(0x22B59C, b"eng"),
            &u(0x23E383, 40_000_000),
            &e(0xE0, &cat([&u(0xB0, 128), &u(0xBA, 72), &colour])),
        ]);
        entries.extend(e(0xAE, &track));
        for at in 0..4i16 {
            blocks.extend(e(
                0xA3,
                &cat([&vint(n, None), &(at * 40).to_be_bytes(), b"\x80", &packet]),
            ));
        }
    }
    let segment = cat([
        &e(INFO, &u(0x2AD7B1, 1_000_000)),
        &e(TRACKS, &entries),
        &e(CLUSTER, &cat([&u(0xE7, 0), &blocks])),
    ]);
    Ok(cat([&header(), &e(SEGMENT, &segment)]))
}

fn colour(paths: &Paths, source: &Source) -> Result<String, String> {
    let output = paths.fixtures("colour-fixtures")?;
    let mut rows = Vec::new();
    for (name, fields, extra, tracks) in colour_profiles() {
        let data = colour_case(source, fields.as_ref(), &extra, tracks)?;
        let file = format!("{name}.mkv");
        write(&output.join(&file), &data)?;
        rows.push(authored(&name, &file, &data, vec![]));
    }
    let count = rows.len();
    paths.manifest(
        "features/matroska-colour/corpus.json",
        &Value::object([("schema", Value::int(1)), ("cases", Value::Array(rows))]),
    )?;
    Ok(format!("Generated {count} colour/HDR profiles"))
}

// ---------------------------------------------------------------------------
// Chapters, tags, attachments and segment information.

fn display(name: &[u8], language: &[u8], ietf: Option<&[u8]>) -> Vec<u8> {
    let mut body = cat([&e(0x85, name), &e(0x437C, language)]);
    if let Some(ietf) = ietf {
        body.extend(e(0x437D, ietf));
    }
    e(0x80, &body)
}

fn eng(name: &[u8]) -> Vec<u8> {
    display(name, b"eng", None)
}

fn chapter(uid: u64, start: u64, end: Option<u64>, extra: &[u8]) -> Vec<u8> {
    let mut body = cat([&u(0x73C4, uid), &u(0x91, start)]);
    if let Some(end) = end {
        body.extend(u(0x92, end));
    }
    body.extend_from_slice(extra);
    e(0xB6, &body)
}

const SECOND: u64 = 1_000_000_000;

fn chapters(payload: Option<&[u8]>, ordered: bool) -> Vec<u8> {
    let default = chapter(1, 0, Some(SECOND), &eng(b"Opening"));
    let edition = cat([
        &u(0x45BC, 1),
        &u(0x45DB, 1),
        &u(0x45DD, u64::from(ordered)),
        payload.unwrap_or(&default),
    ]);
    e(0x1043A770, &e(0x45B9, &edition))
}

fn attachment(uid: u64, data: &[u8], name: &[u8], mime: &[u8]) -> Vec<u8> {
    e(
        0x61A7,
        &cat([
            &u(0x46AE, uid),
            &e(0x466E, name),
            &e(0x4660, mime),
            &e(0x467E, b"Authored fixture"),
            &e(0x465C, data),
        ]),
    )
}

fn font(data: &[u8]) -> Vec<u8> {
    e(
        0x1941A469,
        &attachment(1, data, b"demo.ttf", b"application/x-truetype-font"),
    )
}

fn simple(name: &[u8], value: Option<&[u8]>, extra: &[u8], binary: bool) -> Vec<u8> {
    let mut body = e(0x45A3, name);
    if let Some(value) = value {
        body.extend(e(if binary { 0x4485 } else { 0x4487 }, value));
    }
    body.extend_from_slice(extra);
    e(0x67C8, &body)
}

fn text(name: &[u8], value: &[u8]) -> Vec<u8> {
    simple(name, Some(value), b"", false)
}

fn tags(payload: Option<&[u8]>, targets: &[u8]) -> Vec<u8> {
    let default = text(b"TITLE", b"Test");
    e(
        0x1254C367,
        &e(
            0x7373,
            &cat([&e(0x63C0, targets), payload.unwrap_or(&default)]),
        ),
    )
}

struct CatalogueProfile {
    name: String,
    metadata: Vec<Vec<u8>>,
    extra: Vec<u8>,
    late: bool,
    info: Vec<u8>,
}

fn png() -> Result<Vec<u8>, String> {
    let chunk = |kind: &[u8], data: &[u8]| {
        let body = cat([kind, data]);
        cat([
            &(data.len() as u32).to_be_bytes(),
            &body,
            &zlib::crc32(&body).to_be_bytes(),
        ])
    };
    let ihdr = cat([&1u32.to_be_bytes(), &1u32.to_be_bytes(), &[8, 6, 0, 0, 0]]);
    let idat = zlib::compress(b"\0\xff\0\0\xff", 6, Strategy::Default)?;
    Ok(cat([
        b"\x89PNG\r\n\x1a\n",
        &chunk(b"IHDR", &ihdr),
        &chunk(b"IDAT", &idat),
        &chunk(b"IEND", b""),
    ]))
}

fn catalogue_profiles() -> Result<Vec<CatalogueProfile>, String> {
    let two = cat([
        &chapter(1, 0, Some(SECOND), &eng(b"Opening")),
        &chapter(2, SECOND, Some(2 * SECOND), &eng(b"Finish")),
    ]);
    let nested = chapter(
        1,
        0,
        None,
        &cat([&eng(b"Part"), &chapter(2, 0, Some(SECOND), &eng(b"Scene"))]),
    );
    let mut chain = chapter(16, 0, Some(SECOND), &eng(b"Leaf"));
    for uid in (1..=15).rev() {
        chain = chapter(uid, 0, None, &chain);
    }
    let attach = || font(b"font-data");
    let large: Vec<u8> = (0..=255u8).collect::<Vec<_>>().repeat(4096);
    let p = |name: &str, metadata: Vec<Vec<u8>>, extra: Vec<u8>, late: bool| CatalogueProfile {
        name: name.to_owned(),
        metadata,
        extra,
        late,
        info: Vec::new(),
    };
    let none = Vec::new;
    let french = "Français".as_bytes();
    let mut rows = vec![
        p("catalogue-empty", vec![], none(), false),
        p(
            "chapters-simple",
            vec![chapters(Some(&two), false)],
            none(),
            false,
        ),
        p(
            "chapters-nested",
            vec![chapters(Some(&nested), false)],
            none(),
            false,
        ),
        p(
            "chapters-multilingual",
            vec![chapters(
                Some(&chapter(
                    1,
                    0,
                    Some(SECOND),
                    &cat([&eng(b"English"), &display(french, b"fre", Some(b"fr-CA"))]),
                )),
                false,
            )],
            none(),
            false,
        ),
        p(
            "chapters-ordered",
            vec![chapters(Some(&two), true)],
            none(),
            false,
        ),
        p(
            "chapters-ordered-parent",
            vec![chapters(Some(&nested), true)],
            none(),
            false,
        ),
        p(
            "chapters-editions",
            vec![e(
                0x1043A770,
                &cat([
                    &e(
                        0x45B9,
                        &cat([&u(0x45BC, 1), &chapter(1, 0, Some(SECOND), &eng(b"A"))]),
                    ),
                    &e(
                        0x45B9,
                        &cat([
                            &u(0x45BC, 2),
                            &u(0x45DB, 1),
                            &chapter(2, 0, Some(SECOND), &eng(b"B")),
                        ]),
                    ),
                ]),
            )],
            none(),
            false,
        ),
        p(
            "chapters-missing-end",
            vec![chapters(
                Some(&cat([
                    &chapter(1, 0, None, &eng(b"First")),
                    &chapter(2, SECOND, None, &eng(b"Last")),
                ])),
                false,
            )],
            none(),
            false,
        ),
        p(
            "chapters-empty-display",
            vec![chapters(
                Some(&chapter(1, 0, Some(SECOND), &eng(b""))),
                false,
            )],
            none(),
            false,
        ),
        p(
            "chapters-many",
            vec![chapters(
                Some(
                    &(0..512u64)
                        .flat_map(|n| {
                            chapter(
                                n + 1,
                                n * 1000,
                                Some((n + 1) * 1000),
                                &eng(n.to_string().as_bytes()),
                            )
                        })
                        .collect::<Vec<_>>(),
                ),
                false,
            )],
            none(),
            false,
        ),
        p(
            "chapters-depth",
            vec![chapters(Some(&chain), false)],
            none(),
            false,
        ),
        p(
            "tags-global",
            vec![tags(
                Some(&cat([
                    &text(b"TITLE", b"Example"),
                    &text(b"ARTIST", b"Creator"),
                ])),
                b"",
            )],
            none(),
            false,
        ),
        p("tags-track", vec![tags(None, &u(0x63C5, 1))], none(), false),
        p(
            "tags-chapter",
            vec![chapters(None, false), tags(None, &u(0x63C4, 1))],
            none(),
            false,
        ),
        p(
            "tags-attachment",
            vec![attach(), tags(None, &u(0x63C6, 1))],
            none(),
            false,
        ),
        p(
            "tags-edition",
            vec![chapters(None, false), tags(None, &u(0x63C9, 1))],
            none(),
            false,
        ),
        p(
            "tags-nested",
            vec![tags(
                Some(&simple(b"GROUP", None, &text(b"NAME", b"Nested"), false)),
                b"",
            )],
            none(),
            false,
        ),
        p(
            "tags-multilingual",
            vec![tags(
                Some(&cat([
                    &simple(b"TITLE", Some(b"English"), &e(0x447A, b"eng"), false),
                    &simple(
                        b"TITLE",
                        Some(french),
                        &cat([&e(0x447A, b"fre"), &e(0x447B, b"fr-CA"), &u(0x4484, 0)]),
                        false,
                    ),
                ])),
                b"",
            )],
            none(),
            false,
        ),
        p(
            "tags-binary",
            vec![tags(
                Some(&simple(
                    b"BINARY",
                    Some(&(0..=255u8).collect::<Vec<_>>()),
                    b"",
                    true,
                )),
                b"",
            )],
            none(),
            false,
        ),
        p(
            "tags-repeated",
            vec![tags(
                Some(&cat([&text(b"TITLE", b"First"), &text(b"TITLE", b"Last")])),
                b"",
            )],
            none(),
            false,
        ),
        p(
            "tags-future",
            vec![tags(
                Some(&cat([
                    &text(b"X_NEW_FIELD", b"opaque"),
                    &text(b"EMPTY", b""),
                ])),
                b"",
            )],
            none(),
            false,
        ),
        p("attachments-empty", vec![font(b"")], none(), false),
        p("attachments-font", vec![attach()], none(), false),
        p(
            "attachments-unknown",
            vec![e(
                0x1941A469,
                &attachment(1, b"font-data", b"note.bin", b"application/octet-stream"),
            )],
            none(),
            false,
        ),
        p("attachments-large", vec![font(&large)], none(), false),
        p(
            "attachments-many",
            vec![e(
                0x1941A469,
                &(0..32u64)
                    .flat_map(|n| {
                        attachment(
                            n + 1,
                            b"font-data",
                            format!("font{n}.ttf").as_bytes(),
                            b"application/x-truetype-font",
                        )
                    })
                    .collect::<Vec<_>>(),
            )],
            none(),
            false,
        ),
        p(
            "metadata-combined",
            vec![
                chapters(Some(&two), false),
                attach(),
                tags(Some(&text(b"TITLE", b"Movie")), b""),
                tags(Some(&text(b"TITLE", b"Track")), &u(0x63C5, 1)),
            ],
            cat([&e(0x22B59D, b"en-GB"), &u(0x55AB, 1)]),
            false,
        ),
        p(
            "metadata-late",
            vec![chapters(Some(&two), false), attach(), tags(None, b"")],
            none(),
            true,
        ),
        p(
            "track-flags",
            vec![],
            cat([
                &u(0xB9, 1),
                &u(0x88, 0),
                &u(0x55AA, 1),
                &u(0x55AB, 1),
                &u(0x55AC, 1),
                &u(0x55AD, 1),
                &u(0x55AE, 1),
                &u(0x55AF, 1),
            ]),
            false,
        ),
        p("track-disabled", vec![], u(0xB9, 0), false),
        p(
            "track-ietf-before",
            vec![],
            cat([&e(0x22B59D, b"fr-CA"), &e(0x22B59C, b"fre")]),
            false,
        ),
        p(
            "track-ietf-after",
            vec![],
            cat([&e(0x22B59C, b"fre"), &e(0x22B59D, b"fr-CA")]),
            false,
        ),
    ];
    let image = e(
        0x1941A469,
        &attachment(1, &png()?, b"cover.png", b"image/png"),
    );
    rows.push(p("attachments-image", vec![image], none(), false));
    rows.push(p(
        "attachments-large-late",
        vec![font(&large)],
        none(),
        true,
    ));
    let mut info = |name: &str, info: Vec<u8>| {
        rows.push(CatalogueProfile {
            name: name.to_owned(),
            metadata: vec![],
            extra: vec![],
            late: false,
            info,
        });
    };
    info(
        "info-title",
        cat([
            &e(0x7BA9, b"Authored title"),
            &e(0x4D80, b"Muxer"),
            &e(0x5741, b"Writer"),
        ]),
    );
    for (name, date) in [
        ("epoch", 0),
        ("negative", -1001),
        ("positive", 1001),
        ("leap", 730_944_000_123_456_789),
        ("earliest", i64::MIN),
        ("latest", i64::MAX),
    ] {
        info(&format!("info-date-{name}"), int8(0x4461, date));
    }
    rows.extend([
        p(
            "tags-multi-target",
            vec![
                chapters(Some(&two), false),
                tags(
                    Some(&text(b"DESCRIPTION", b"Selected chapters")),
                    &cat([&u(0x63C4, 1), &u(0x63C4, 2)]),
                ),
            ],
            none(),
            false,
        ),
        p(
            "tags-wildcard",
            vec![tags(None, &u(0x63C5, 0))],
            none(),
            false,
        ),
        p(
            "tags-cross-target",
            vec![
                chapters(Some(&two), false),
                attach(),
                tags(
                    Some(&text(b"DESCRIPTION", b"Multi-kind")),
                    &cat([&u(0x63C5, 1), &u(0x63C4, 2), &u(0x63C6, 1)]),
                ),
            ],
            none(),
            false,
        ),
        p("track-original-false", vec![], u(0x55AE, 0), false),
        p(
            "tags-many",
            vec![tags(
                Some(
                    &(0..512)
                        .flat_map(|i| {
                            text(
                                format!("X_FIELD_{i:04}").as_bytes(),
                                format!("Value {i}").as_bytes(),
                            )
                        })
                        .collect::<Vec<_>>(),
                ),
                b"",
            )],
            none(),
            false,
        ),
        p(
            "chapters-unsorted",
            vec![chapters(
                Some(&cat([
                    &chapter(1, SECOND, Some(2 * SECOND), &eng(b"Later")),
                    &chapter(2, 0, Some(SECOND), &eng(b"Earlier")),
                ])),
                false,
            )],
            none(),
            false,
        ),
    ]);
    rows.push(CatalogueProfile {
        name: "info-duration".into(),
        metadata: vec![],
        extra: vec![],
        late: false,
        info: float64(0x4489, 160.0),
    });
    Ok(rows)
}

fn catalogue_case(source: &Source, profile: &CatalogueProfile) -> Result<Vec<u8>, String> {
    let fields: Fields = vec![(0x55B1, 9), (0x55BA, 16), (0x55BB, 9)];
    let data = colour_case(source, Some(&fields), &mastering(8, false, &MASTERING), 1)?;
    let top = crate::ebml::children(&data, 0, data.len())?;
    let header_end = top
        .iter()
        .find(|c| c.id == 0x1A45DFA3)
        .ok_or("no EBML header")?
        .end;
    let segment = top.iter().find(|c| c.id == SEGMENT).ok_or("no Segment")?;
    let mut pieces = Vec::new();
    for child in crate::ebml::children(&data, segment.start, segment.end)? {
        let mut payload = data[child.start..child.end].to_vec();
        if child.id == INFO {
            payload.extend_from_slice(&profile.info);
        }
        if child.id == TRACKS {
            let entry = crate::ebml::children(&data, child.start, child.end)?[0];
            let mut track = data[entry.start..entry.end].to_vec();
            if !profile.extra.is_empty() {
                track = crate::ebml::children(&data, entry.start, entry.end)?
                    .into_iter()
                    .filter(|f| f.id != 0x22B59C && f.id != 0x22B59D)
                    .flat_map(|f| e(f.id, &data[f.start..f.end]))
                    .collect();
                track.extend_from_slice(&profile.extra);
            }
            payload = e(0xAE, &track);
        }
        pieces.push((child.id, e(child.id, &payload)));
    }
    let index = if profile.late { 3 } else { 2 };
    let mut parts: Vec<(u32, Vec<u8>)> = pieces[..index].to_vec();
    for item in &profile.metadata {
        parts.push((
            u32::from_be_bytes([item[0], item[1], item[2], item[3]]),
            item.clone(),
        ));
    }
    parts.extend_from_slice(&pieces[index..]);
    // Fixed-width offsets keep construction deterministic and allow late metadata.
    let head = |positions: &[(u32, u64)]| {
        let seeks: Vec<u8> = positions
            .iter()
            .flat_map(|&(id, at)| {
                e(
                    0x4DBB,
                    &cat([&e(0x53AB, &id.to_be_bytes()), &e(0x53AC, &at.to_be_bytes())]),
                )
            })
            .collect();
        e(0x114D9B74, &seeks)
    };
    let initial = head(
        &parts
            .iter()
            .filter(|(id, _)| *id != CLUSTER)
            .map(|(id, _)| (*id, 0))
            .collect::<Vec<_>>(),
    );
    let mut positions = Vec::new();
    let mut offset = initial.len() as u64;
    for (id, raw) in &parts {
        if *id != CLUSTER {
            positions.push((*id, offset));
        }
        offset += raw.len() as u64;
    }
    let seek = head(&positions);
    if seek.len() != initial.len() {
        return Err("SeekHead size depends on its offsets".into());
    }
    let body: Vec<u8> = seek
        .into_iter()
        .chain(parts.into_iter().flat_map(|(_, raw)| raw))
        .collect();
    Ok(cat([&data[..header_end], &e(SEGMENT, &body)]))
}

fn catalogue(paths: &Paths, source: &Source) -> Result<String, String> {
    let output = paths.fixtures("catalogue-fixtures")?;
    let mut rows = Vec::new();
    for profile in catalogue_profiles()? {
        let data = catalogue_case(source, &profile)?;
        let file = format!("{}.mkv", profile.name);
        write(&output.join(&file), &data)?;
        rows.push(authored(&profile.name, &file, &data, vec![]));
    }
    let count = rows.len();
    paths.manifest(
        "features/matroska-segment-metadata/corpus.json",
        &Value::object([("schema", Value::int(1)), ("cases", Value::Array(rows))]),
    )?;
    Ok(format!("Generated {count} catalogue profiles"))
}

// ---------------------------------------------------------------------------
// Playback startup and seek capsules.

const PLAYBACK_CORPUS: &str = "harness/features/matroska-startup-seek/corpus.json";

/// `SMVCL001`, the operation (0 startup, 1 seek after discovery, 2 seek after the
/// end of file), the seek target in milliseconds as a big-endian `i64`, then the file.
pub fn playback_capsule(operation: &str, target_ms: i64, source: &[u8]) -> Result<Vec<u8>, String> {
    let kind = match operation {
        "startup" => 0,
        "seek-after-discovery" => 1,
        "seek-after-end" => 2,
        _ => return Err(format!("unknown playback operation {operation}")),
    };
    let mut capsule = b"SMVCL001".to_vec();
    capsule.push(kind);
    capsule.extend_from_slice(&target_ms.to_be_bytes());
    capsule.extend_from_slice(source);
    Ok(capsule)
}

/// Build every capsule of the committed playback manifest from its pinned source
/// and refuse any whose source or capsule hash differs from the manifest.
fn playback_capsules(paths: &Paths) -> Result<String, String> {
    let output = paths.fixtures("startup-seek-fixtures")?;
    let text = fs::read_to_string(paths.root.join(PLAYBACK_CORPUS))
        .map_err(|e| format!("{PLAYBACK_CORPUS}: {e}"))?;
    let manifest = json::parse(&text).map_err(|e| format!("{PLAYBACK_CORPUS}: {e}"))?;
    let rows = manifest
        .get("cases")
        .and_then(Value::as_array)
        .ok_or("playback manifest has no cases")?;
    for row in rows {
        let field = |key: &str| {
            row.get(key)
                .and_then(Value::as_str)
                .ok_or_else(|| format!("playback case without {key}"))
        };
        let id = field("id")?;
        let source_path = field("source")?;
        let source =
            fs::read(paths.root.join(source_path)).map_err(|e| format!("{source_path}: {e}"))?;
        if sha256::hex(&source) != field("source_sha256")? {
            return Err(format!(
                "{id}: source {source_path} differs from the manifest"
            ));
        }
        let target = crate::harness::linux::py_int(row.get("target_ms"))
            .and_then(|t| i64::try_from(t).ok())
            .ok_or_else(|| format!("{id}: invalid target_ms"))?;
        let capsule = playback_capsule(field("operation")?, target, &source)?;
        if sha256::hex(&capsule) != field("sha256")? {
            return Err(format!("{id}: capsule differs from the manifest"));
        }
        let file = field("file")?;
        if Path::new(file)
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(format!("{id}: file escapes the corpus"));
        }
        write(&output.join(file), &capsule)?;
    }
    Ok(format!("Built {} playback capsules", rows.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_capsules_match_the_manifest_and_refuse_changed_sources() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf();
        let out = crate::files::scratch("capsules");
        let paths = Paths {
            root: root.clone(),
            out: out.clone(),
        };
        assert_eq!(
            playback_capsules(&paths).unwrap(),
            "Built 46 playback capsules"
        );
        let capsule =
            fs::read(out.join(".research/startup-seek-fixtures/seek-hevc-seek-700-eof.case"))
                .unwrap();
        assert_eq!(&capsule[..17], b"SMVCL001\x02\0\0\0\0\0\0\x02\xbc");
        assert!(playback_capsule("rewind", 0, b"").is_err());
        fs::remove_dir_all(out).unwrap();
    }

    /// Regenerating into a scratch tree reproduces every committed manifest byte
    /// for byte, so every fixture hash and contract is unchanged.
    #[test]
    fn regeneration_reproduces_the_committed_manifests() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf();
        let out = crate::files::scratch("corpus");
        generate_all(&Paths {
            root: root.clone(),
            out: out.clone(),
        })
        .unwrap();
        let args = [
            ("subtitle-dvd", "subtitle-corpus"),
            ("pgs-palette-sweep", "pgs-palette-sweep"),
            ("dvb-palette-sweep", "dvb-palette-sweep"),
        ]
        .into_iter()
        .flat_map(|(id, directory)| {
            [
                "--feature".to_owned(),
                id.to_owned(),
                "--corpus".to_owned(),
                format!("{id}=.research/{directory}"),
            ]
        })
        .collect::<Vec<_>>();
        let mut count = 0;
        for input in crate::harness::preflight::inputs(&root, &args, &json::read).unwrap() {
            let path = out.join(input.path.strip_prefix(&root).unwrap());
            if path.is_file() {
                assert_eq!(sha256::file_hex(&path).unwrap(), input.sha256.unwrap());
                count += 1;
            }
        }
        assert_eq!(count, 3 + 236 + 120);
        for name in [
            "features/matroska-demux/corpus.json",
            "features/matroska-header-removal/corpus.json",
            "features/matroska-zlib/corpus.json",
            "features/matroska-zlib/contract.json",
            "features/matroska-cues-preroll/corpus.json",
            "features/matroska-cues-preroll/contract.json",
            "features/matroska-colour/corpus.json",
            "features/matroska-segment-metadata/corpus.json",
            "features/mp4-range/corpus.json",
            "features/mpegts-access-units/corpus.json",
        ] {
            let ours = fs::read_to_string(out.join("harness").join(name)).unwrap();
            let committed = fs::read_to_string(root.join("harness").join(name)).unwrap();
            assert!(
                ours == committed,
                "{name} differs from the committed manifest"
            );
        }
        fs::remove_dir_all(out).unwrap();
    }
}
