//! Clock normalization for complete local subtitle documents.
use super::{
    Regex, SubtitleCue, WebVttSubtitle, format_srt_time, format_vtt_time, parse_timestamp_ms,
};

/// Rebase broadcast SRT or WebVTT cues onto a measured media interval in
/// milliseconds. Keeps cue IDs, settings, markup, notes and style blocks.
///
/// Returns None when the clock is ambiguous, no cue intersects the media,
/// or no repair is needed. In those cases callers should keep the source.
pub fn repair_mux_timing(text: &str, origin: i64, duration: i64) -> Option<String> {
    repair_mapped_timing(text, origin, duration, None)
}

pub(crate) fn repair_mapped_timing(
    text: &str,
    origin: i64,
    duration: i64,
    map: Option<&str>,
) -> Option<String> {
    if duration <= 0 {
        return None;
    }
    let text = text
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let split = Regex::new(r"\n[ \t]*\n+").ok()?;
    let timing = Regex::new(
        r"(?m)^[ \t]*((?:\d+:)?\d\d:\d\d[.,]\d+)[ \t]+-->[ \t]+((?:\d+:)?\d\d:\d\d[.,]\d+)",
    )
    .ok()?;
    let blocks = split.split(&text).collect::<Vec<_>>();
    let mut output = Vec::with_capacity(blocks.len());
    let mut sub = WebVttSubtitle::default();
    let mut relative = false;
    let header = map.or_else(|| {
        text.starts_with("WEBVTT").then_some(())?;
        text.lines()
            .take_while(|line| !line.trim().is_empty())
            .find(|s| s.trim_start().starts_with("X-TIMESTAMP-MAP"))
    });
    for (index, raw) in blocks.iter().enumerate() {
        let heading = raw.split_whitespace().next().unwrap_or_default();
        let Some(c) = timing
            .captures(raw)
            .filter(|_| !matches!(heading, "NOTE" | "STYLE" | "REGION"))
        else {
            output.push(Some(
                raw.lines()
                    .filter(|s| index != 0 || Some(*s) != header)
                    .collect::<Vec<_>>()
                    .join("\n"),
            ));
            continue;
        };
        let start_ms = parse_timestamp_ms(&c[1]).ok()?;
        let end_ms = parse_timestamp_ms(&c[2]).ok()?;
        if end_ms <= start_ms {
            return None;
        }
        relative |= start_ms < duration && end_ms > 0;
        sub.cues.push(SubtitleCue {
            start_ms,
            end_ms,
            payload: index.to_string(),
            settings: String::new(),
        });
        output.push(None);
    }
    if sub.cues.is_empty() || (header.is_none() && (relative || origin == 0)) {
        return None;
    }
    sub.align_hls(header.unwrap_or_default(), Some(origin), 0, 0, duration)
        .ok()?;
    let mut any = false;
    for cue in sub.cues {
        if cue.start_ms >= duration {
            continue;
        }
        let index = cue.payload.parse::<usize>().ok()?;
        let block = blocks[index];
        let c = timing.captures(block)?;
        let format = if c[1].contains(',') {
            format_srt_time
        } else {
            format_vtt_time
        };
        let line = format!(
            "{} --> {}",
            format(cue.start_ms),
            format(cue.end_ms.min(duration))
        );
        output[index] = Some(timing.replace(block, line.as_str()).into_owned());
        any = true;
    }
    any.then(|| {
        output
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n\n")
    })
}
