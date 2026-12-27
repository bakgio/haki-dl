//! Extended M3U channel lists. Parsing a list never contacts a channel.
use crate::error::{Error, Result};
use crate::manifest::{ExtractorType, Stream};
use crate::processor::{DefaultUrlProcessor, ParserConfig, resolve_media_url};

/// Distinguishes channel lists from HLS, which takes precedence.
pub fn is_channel_list(text: &str) -> bool {
    let mut channel = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with("#EXT-X-") {
            return false;
        }
        if line.starts_with("#EXTGRP:") {
            channel = true;
        }
        if let Some(fields) = line.strip_prefix("#EXTINF:") {
            let fields = fields.trim_start();
            channel |= fields.split([' ', '\t', ',']).next() == Some("-1")
                || fields.split_whitespace().any(|key| {
                    let key = key.to_ascii_lowercase();
                    key.starts_with("tvg-") || key.starts_with("group-title=")
                });
        }
    }
    channel
}

/// Reads channel identifiers, titles, groups, languages and resolved URLs.
pub fn parse(text: &str, url: &str, config: &ParserConfig) -> Result<Vec<Stream>> {
    let attribute = regex::Regex::new(r#"(?:^|\s)([\w-]+)=(?:"([^"]*)"|'([^']*)'|([^\s,]+))"#)
        .map_err(|_| Error::protocol("invalid channel attribute expression"))?;
    let invalid = || Error::protocol("incomplete IPTV channel entry");
    let mut channels = Vec::new();
    let mut pending: Option<Stream> = None;
    for line in text.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(data) = line.strip_prefix("#EXTINF:") {
            if pending.is_some() {
                return Err(invalid());
            }
            let mut quote = None;
            let (fields, title) = data
                .split_once(|ch| {
                    if quote == Some(ch) {
                        quote = None;
                    } else if quote.is_none() && matches!(ch, '\'' | '"') {
                        quote = Some(ch);
                    }
                    ch == ',' && quote.is_none()
                })
                .ok_or_else(invalid)?;
            let mut stream = Stream::default();
            for entry in attribute.captures_iter(fields) {
                let Some(key) = entry.get(1) else {
                    continue;
                };
                let value = entry
                    .iter()
                    .skip(2)
                    .flatten()
                    .next()
                    .map(|m| m.as_str().trim().to_owned())
                    .filter(|s| !s.is_empty());
                match key.as_str().to_ascii_lowercase().as_str() {
                    "tvg-id" => stream.group_id = value,
                    "group-title" => stream.group_title = value,
                    "tvg-language" => stream.language = value,
                    "tvg-name" => stream.name = value,
                    _ => {}
                }
            }
            if !title.trim().is_empty() {
                stream.name = Some(title.trim().to_owned());
            }
            pending = Some(stream);
        } else if let Some(group) = line.strip_prefix("#EXTGRP:")
            && let Some(s) = &mut pending
        {
            s.group_title.get_or_insert_with(|| group.trim().to_owned());
        } else if !line.starts_with('#')
            && let Some(mut stream) = pending.take()
        {
            stream.id = format!("channel-{}", channels.len() + 1);
            stream.url = resolve_media_url(
                ExtractorType::HttpLive,
                line,
                url,
                config,
                &[&DefaultUrlProcessor],
            )?;
            stream.original_url = url.to_owned();
            if stream.name.is_none() {
                stream.name = Some(stream.group_id.clone().unwrap_or_else(|| stream.id.clone()));
            }
            channels.push(stream);
        }
    }
    if pending.is_some() || channels.is_empty() {
        return Err(invalid());
    }
    Ok(channels)
}
