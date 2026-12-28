//! Text subtitles: the strict extractor and conversions of
//! `triergon_subtitles::text`, and the FFmpeg-compatible receivers of
//! `triergon_subtitles::compat`.
#![forbid(unsafe_code)]

mod charset_config;
mod documents;
mod extractor;
mod mov_text;
mod multibyte;
mod receiver_charset;
