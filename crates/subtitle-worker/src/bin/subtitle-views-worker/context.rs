//! The renderer context of a Matroska file's first ASS track: its header, its
//! fonts and its metadata.
use super::text::Records;
use std::io::Cursor;
use std::sync::atomic::AtomicBool;
use triergon::matroska::metadata::TagTarget;
use triergon::{AnyReader, Budget, Bytes, Error, WorkBudget};
use triergon_harness_runner::Operation;
use triergon_subtitles::context;

/// Records the track's CodecPrivate and each font's name and data.
pub(super) fn operation(input: &[u8]) -> Operation<'_> {
    Operation {
        name: "renderer-context",
        run: Box::new(move |work, trace| {
            let mut records = Records { work, trace };
            let Ok(context) = renderer_context(input) else {
                return records.refused();
            };
            let header = context
                .header()
                .codec_private
                .as_deref()
                .unwrap_or_default();
            records.row(2, &[0, header.len() as u64], header)?;
            for font in context
                .attachments()
                .iter()
                .filter(|file| is_font(&file.media_type))
            {
                records.row(2, &[1, font.name.len() as u64], &font.name)?;
                records.row(2, &[2, font.data.len() as u64], &font.data)?;
            }
            records.row(7, &[], &[])
        }),
    }
}

fn is_font(mime: &[u8]) -> bool {
    matches!(
        mime,
        b"application/x-truetype-font"
            | b"application/x-font-ttf"
            | b"application/x-font-otf"
            | b"application/x-font-opentype"
            | b"application/vnd.ms-opentype"
            | b"font/ttf"
            | b"font/otf"
            | b"font/collection"
    )
}

fn renderer_context(input: &[u8]) -> triergon::Result<context::Context> {
    let pool = Budget::new(128 * 1024 * 1024)?;
    let mut reader = triergon::open_seekable(Cursor::new(input), &pool)?;
    let _ = reader.next_packet()?;
    let AnyReader::Matroska(reader) = reader.reader() else {
        return Err(Error::Invalid("renderer context requires Matroska"));
    };
    let track = reader
        .tracks()
        .iter()
        .find(|track| {
            track.kind == 17
                && matches!(
                    &*track.codec,
                    "S_TEXT/ASS" | "S_TEXT/SSA" | "S_ASS" | "S_SSA"
                )
        })
        .ok_or(Error::Invalid("no ASS track"))?;
    let copy = |data: &[u8]| Bytes::copy_from_slice(&pool, data);
    let mut builder = context::Builder::new(&pool, context::Limits::default());
    builder.provide_header(context::Header {
        identity: context::Identity {
            source: reader.source(),
            generation: reader.generation(),
            configuration_epoch: 0,
            track_number: track.number,
            track_uid: track.uid,
        },
        codec_id: copy(track.codec.as_bytes())?,
        codec_private: track
            .has_codec_private()
            .then(|| copy(&track.codec_private))
            .transpose()?,
        name: (!track.name.is_empty())
            .then(|| copy(track.name.as_bytes()))
            .transpose()?,
        language: Some(copy(track.language.as_bytes())?),
        language_bcp47: track
            .language_bcp47
            .as_ref()
            .map(|s| copy(s.as_bytes()))
            .transpose()?,
        charset_hint: None,
        position: None,
    })?;
    let cancel = AtomicBool::new(false);
    for item in reader.attachments() {
        builder.provide_attachment(context::Attachment {
            uid: item.uid()?,
            name: copy(item.filename()?.as_bytes())?,
            media_type: copy(item.media_type()?.as_bytes())?,
            description: item
                .description()?
                .map(|s| copy(s.as_bytes()))
                .transpose()?,
            data: copy(item.data()?)?,
            position: None,
        })?;
        builder.poll(&mut WorkBudget::new(4), &cancel)?;
    }
    for tag in reader
        .catalogue()
        .iter()
        .flat_map(|document| document.tags())
    {
        if let Some(targets) = tag.targets() {
            let tracks = targets
                .uids(TagTarget::Track)
                .collect::<triergon::Result<Vec<_>>>()?;
            if !tracks.is_empty() && !tracks.contains(&track.uid) {
                continue;
            }
        }
        for item in tag.values() {
            if let Some(value) = item.text()? {
                builder.provide_metadata(context::Metadata {
                    key: copy(item.name()?.as_bytes())?,
                    value: copy(value.as_bytes())?,
                    position: None,
                })?;
                builder.poll(&mut WorkBudget::new(4), &cancel)?;
            }
        }
    }
    builder.finish()?;
    builder.poll(&mut WorkBudget::new(4), &cancel)?;
    builder
        .take_output()
        .ok_or(Error::Invalid("no renderer context"))
}
