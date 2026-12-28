use std::fs;
use std::path::Path;
use triergon_harness_test_support::{json, sha256::Sha256};

#[test]
fn charset_tables_match_the_source_lock() {
    let subtitles = Path::new(env!("CARGO_MANIFEST_DIR")).join("../subtitles");
    let source_lock = include_str!("../../subtitles/tests/multibyte-mapping-data/SOURCE-LOCK.json");
    let lock = json::parse(source_lock).unwrap();
    let data = subtitles.join("src/text/charset/mapping-data");
    let profiles = lock.get("profiles").unwrap();
    for (profile, key, file) in [
        ("big5", "binary_sha256", "big5.bin"),
        ("big5", "plane2_binary_sha256", "big5_plane2.bin"),
        ("gbk", "binary_sha256", "gbk.bin"),
        ("gbk", "ranges_binary_sha256", "gb18030_ranges.bin"),
        ("windows932", "binary_sha256", "windows932.bin"),
        ("windows949", "binary_sha256", "windows949.bin"),
        ("windows950", "binary_sha256", "windows950.bin"),
        ("receiver_gbk", "binary_sha256", "receiver_gbk.bin"),
        (
            "receiver_shift_jis",
            "binary_sha256",
            "receiver_shift_jis.bin",
        ),
        ("receiver_euc_kr", "binary_sha256", "receiver_euc_kr.bin"),
    ] {
        let pin = profiles.get(profile).unwrap().get(key).unwrap();
        check(&data.join(file), pin);
    }
}

fn check(path: &Path, pin: &json::Value) {
    let bytes = fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let mut sha256 = Sha256::default();
    sha256.update(&bytes);
    assert_eq!(
        sha256.finish_hex(),
        pin.as_str().unwrap(),
        "{}",
        path.display()
    );
}
