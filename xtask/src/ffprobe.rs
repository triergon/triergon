//! Stream, packet and hex-dump fields in probe documents.

use crate::{json::Value, python};

/// A time base as numerator and denominator.
pub(crate) type Ratio = (i128, i128);

pub(crate) struct Stream<'a> {
    pub index: i128,
    pub track_id: Option<i128>,
    pub time_base: Option<Ratio>,
    pub codec_type: Option<&'a str>,
}

pub(crate) fn streams(document: &Value) -> impl Iterator<Item = Stream<'_>> {
    items(document, "streams").iter().filter_map(|stream| {
        let text = |key| stream.get(key).and_then(Value::as_str);
        Some(Stream {
            index: stream.get("index").and_then(python::int)?,
            track_id: text("id")
                .and_then(|id| i128::from_str_radix(id.strip_prefix("0x")?, 16).ok()),
            time_base: text("time_base").and_then(|base| {
                let (n, d) = base.split_once('/')?;
                Some((n.parse().ok()?, d.parse().ok()?)).filter(|&(n, d)| n > 0 && d > 0)
            }),
            codec_type: text("codec_type"),
        })
    })
}

pub(crate) fn packets(document: &Value) -> &[Value] {
    items(document, "packets")
}

fn items<'a>(document: &'a Value, key: &str) -> &'a [Value] {
    document
        .get(key)
        .and_then(Value::as_array)
        .unwrap_or_default()
}

/// The bytes of a `-show_data` hex dump.
pub fn data_bytes(dump: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    for line in dump.lines().filter(|line| !line.is_empty()) {
        let (_, text) = line.split_once(':').ok_or("invalid data dump")?;
        let (hex, _) = text
            .trim_start()
            .split_once("  ")
            .ok_or("invalid data dump hex")?;
        for word in hex.split_ascii_whitespace() {
            if !word.len().is_multiple_of(2) || !word.is_ascii() {
                return Err("invalid data dump hex word".into());
            }
            for at in (0..word.len()).step_by(2) {
                bytes.push(
                    u8::from_str_radix(&word[at..at + 2], 16).map_err(|error| error.to_string())?,
                );
            }
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::data_bytes;

    #[test]
    fn a_data_dump_gives_its_bytes() {
        let dump = "\n00000000: 1190 56e5 00                             ..V..\n";
        assert_eq!(data_bytes(dump).unwrap(), [0x11, 0x90, 0x56, 0xe5, 0x00]);
        assert!(data_bytes("00000000 1190").is_err());
    }
}
