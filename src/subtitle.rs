//! Subtitle parsing, conversion, extraction, and image helpers.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regex::Regex;

use crate::config::SubtitleFormat;
use crate::error::{Error, Result};

#[cfg(windows)]
pub(crate) const NEWLINE: &str = "\r\n";
#[cfg(not(windows))]
pub(crate) const NEWLINE: &str = "\n";
pub(crate) const EMPTY_SRT: &str = "1\r\n00:00:00,000 --> 00:00:01,000";

mod repair;
pub(crate) use repair::repair_mapped_timing;
pub use repair::repair_mux_timing;

/// One subtitle cue with millisecond timestamps.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubtitleCue {
    /// Cue start time in milliseconds.
    pub start_ms: i64,
    /// Cue end time in milliseconds.
    pub end_ms: i64,
    /// Cue payload text.
    pub payload: String,
    /// Cue settings text.
    pub settings: String,
}

/// Parsed WebVTT-compatible subtitle document.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WebVttSubtitle {
    /// Parsed cues.
    pub cues: Vec<SubtitleCue>,
    /// MPEG-TS timestamp value from `X-TIMESTAMP-MAP`.
    pub mpegts_timestamp: i64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct WvttExtraction {
    pub(crate) subtitle: WebVttSubtitle,
    pub(crate) console_lines: Vec<String>,
}

/// Extracted image subtitle file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubtitleImage {
    /// Written image path.
    pub path: PathBuf,
    /// Cue index that referenced the image.
    pub cue_index: usize,
}

/// Parses a WebVTT document.
pub fn parse_webvtt(text: &str, base_timestamp_ms: i64) -> Result<WebVttSubtitle> {
    if !text
        .trim_start_matches('\u{feff}')
        .trim()
        .starts_with("WEBVTT")
    {
        return Err(Error::subtitle("invalid WebVTT header"));
    }

    let mut subtitle = WebVttSubtitle::default();
    let timestamp_map =
        Regex::new(r"X-TIMESTAMP-MAP.*").map_err(|error| Error::subtitle(error.to_string()))?;
    let timestamp_value =
        Regex::new(r"MPEGTS:(\d+)").map_err(|error| Error::subtitle(error.to_string()))?;
    if let Some(line) = timestamp_map.find(text)
        && let Some(captures) = timestamp_value.captures(line.as_str())
        && let Some(value) = captures.get(1)
    {
        subtitle.mpegts_timestamp = value.as_str().parse::<i64>().unwrap_or_default();
    }

    let mut need_payload = false;
    let mut time_line = String::new();
    let mut payloads = Vec::new();
    for line in text.lines().chain(std::iter::once("")) {
        if line.contains(" --> ") {
            need_payload = true;
            time_line = line.trim().to_string();
            continue;
        }
        if !need_payload {
            continue;
        }
        if line.trim().is_empty() {
            let payload = payloads.join(NEWLINE);
            if !payload.trim().is_empty() {
                let cue = parse_vtt_cue(&time_line, &payload)?;
                subtitle.cues.push(cue);
            }
            payloads.clear();
            need_payload = false;
        } else {
            payloads.push(line.trim().to_string());
        }
    }

    if base_timestamp_ms != 0 {
        subtitle.apply_base_timestamp(base_timestamp_ms);
    }

    Ok(subtitle)
}

/// Parses WebVTT bytes as UTF-8 with replacement for invalid sequences.
pub fn parse_webvtt_bytes(bytes: &[u8], base_timestamp_ms: i64) -> Result<WebVttSubtitle> {
    parse_webvtt(&String::from_utf8_lossy(bytes), base_timestamp_ms)
}

/// Formats a subtitle document using the requested output format.
pub fn format_subtitle(subtitle: &WebVttSubtitle, format: SubtitleFormat) -> String {
    match format {
        SubtitleFormat::Srt => subtitle.to_srt(),
        SubtitleFormat::Vtt => subtitle.to_vtt(),
    }
}

pub(crate) fn timestamp_map(line: &str) -> Result<(f64, u64)> {
    let invalid = || Error::subtitle("invalid WebVTT timestamp map");
    let fields = line.split_once('=').ok_or_else(invalid)?.1;
    let value = |key: &str| {
        fields
            .split(',')
            .find_map(|s| s.trim().strip_prefix(key))
            .ok_or_else(invalid)
    };
    let local = parse_timestamp_ms(value("LOCAL:")?)? as f64;
    let ticks = value("MPEGTS:")?.parse::<u64>().map_err(|_| invalid())?;
    Ok((local, ticks))
}

impl WebVttSubtitle {
    /// Adds cues from another subtitle, applying MPEG-TS offset repair and split-cue merging.
    pub fn add_cues_from_one(&mut self, mut other: WebVttSubtitle) {
        self.fix_timestamp(&mut other);
        for cue in other.cues {
            if self.cues.contains(&cue) {
                continue;
            }
            if let Some(last) = self.cues.last_mut()
                && cue.start_ms >= last.start_ms
                && cue.start_ms.saturating_sub(last.end_ms) <= 1
                && cue.settings == last.settings
                && cue.payload == last.payload
            {
                last.end_ms = last.end_ms.max(cue.end_ms);
                continue;
            }
            self.cues.push(cue);
        }
    }

    /// Map a WebVTT segment to the selected media clock, in milliseconds.
    /// Without a media clock, prefer the mapping with the greatest cue overlap
    /// with the segment. This preserves silence before the first cue.
    pub fn align_hls(
        &mut self,
        text: &str,
        media_start_ms: Option<i64>,
        source_start_ms: i64,
        segment_start_ms: i64,
        segment_duration_ms: i64,
    ) -> Result<()> {
        self.align_hls_with_decode_time(
            text,
            media_start_ms,
            None,
            source_start_ms,
            segment_start_ms,
            segment_duration_ms,
        )
    }

    pub(crate) fn align_hls_with_decode_time(
        &mut self,
        text: &str,
        media_start_ms: Option<i64>,
        decode_ms: Option<i64>,
        source_start_ms: i64,
        segment_start_ms: i64,
        segment_duration_ms: i64,
    ) -> Result<()> {
        let origin = media_start_ms.unwrap_or(source_start_ms) as f64;
        let mut timestamp = 0.0;
        let mut delta = -origin;
        if let Some(line) = text
            .lines()
            .find(|line| line.trim_start().starts_with("X-TIMESTAMP-MAP"))
        {
            let (local, ticks) = timestamp_map(line)?;
            let first = self.cues.first().map_or(local, |cue| cue.start_ms as f64);
            const WRAP_MS: f64 = (1_u64 << 33) as f64 / 90.0;
            timestamp = ticks as f64 / 90.0;
            timestamp += ((origin + segment_start_ms as f64 - timestamp - first + local) / WRAP_MS)
                .round()
                * WRAP_MS;
            // A reordered video track can present its first frame after the
            // fragment's decode boundary. Use that boundary only when WebVTT
            // explicitly maps local zero to it, including clock rollover.
            let mapped = timestamp - local;
            if let Some(base) = decode_ms
                && (mapped - base as f64).abs() <= 0.5
            {
                delta = 0.0;
            } else {
                delta += mapped;
            }
        }
        let mut offset = delta.round() as i64;
        if media_start_ms.is_none() {
            // A cue can run past a cut. Prefer the clock that places its
            // start in this segment before comparing the duration of overlap.
            let window = segment_start_ms..segment_start_ms.saturating_add(segment_duration_ms);
            let overlap = |shift: i64| {
                self.cues
                    .iter()
                    .fold((0usize, 0i128), |(starts, duration), cue| {
                        let start = cue.start_ms.saturating_add(shift);
                        let end = cue.end_ms.saturating_add(shift).min(window.end);
                        let shared = end.saturating_sub(start.max(window.start)).max(0);
                        (
                            starts + usize::from(window.contains(&start)),
                            duration + i128::from(shared),
                        )
                    })
            };
            let mut best = overlap(offset);
            for extra in [origin, -timestamp, origin - timestamp] {
                let candidate = (delta + extra).round() as i64;
                let score = overlap(candidate);
                if score > best {
                    best = score;
                    offset = candidate;
                }
            }
        }
        self.cues.retain_mut(|cue| {
            cue.start_ms = cue.start_ms.saturating_add(offset).max(0);
            cue.end_ms = cue.end_ms.saturating_add(offset);
            cue.end_ms > cue.start_ms
        });
        self.mpegts_timestamp = 0;
        Ok(())
    }

    /// Shifts all cues left by the requested amount, saturating at zero.
    pub fn left_shift_ms(&mut self, amount_ms: i64) {
        for cue in &mut self.cues {
            cue.start_ms = cue.start_ms.saturating_sub(amount_ms).max(0);
            cue.end_ms = cue.end_ms.saturating_sub(amount_ms).max(0);
        }
    }

    /// Converts cues to WebVTT text.
    pub fn to_vtt(&self) -> String {
        format!("WEBVTT{NEWLINE}{NEWLINE}{}", self.to_vtt_body())
    }

    /// Converts cues to SRT text.
    pub fn to_srt(&self) -> String {
        self.srt_from(0)
    }

    pub(crate) fn srt_from(&self, offset: usize) -> String {
        let mut output = String::new();
        for (index, cue) in (offset + 1..).zip(self.non_empty_cues()) {
            output.push_str(&format!("{index}{NEWLINE}"));
            output.push_str(&format!(
                "{} --> {}{NEWLINE}",
                format_srt_time(cue.start_ms),
                format_srt_time(cue.end_ms)
            ));
            output.push_str(&cue.payload);
            output.push_str(NEWLINE);
            output.push_str(NEWLINE);
        }
        output.push_str(NEWLINE);
        if output.trim().is_empty() {
            EMPTY_SRT.to_string()
        } else {
            output
        }
    }

    pub(crate) fn to_vtt_body(&self) -> String {
        let mut output = String::new();
        for cue in self.non_empty_cues() {
            output.push_str(&format!(
                "{} --> {} ",
                format_vtt_time(cue.start_ms),
                format_vtt_time(cue.end_ms)
            ));
            if !cue.settings.is_empty() {
                output.push_str(&cue.settings);
            }
            output.push_str(NEWLINE);
            output.push_str(&cue.payload);
            output.push_str(NEWLINE);
            output.push_str(NEWLINE);
        }
        output.push_str(NEWLINE);
        output
    }

    pub(crate) fn non_empty_cues(&self) -> impl Iterator<Item = &SubtitleCue> {
        self.cues.iter().filter(|cue| !cue.payload.is_empty())
    }

    fn apply_base_timestamp(&mut self, base_timestamp_ms: i64) {
        for cue in &mut self.cues {
            if cue.start_ms - base_timestamp_ms >= 0 {
                cue.start_ms -= base_timestamp_ms;
                cue.end_ms -= base_timestamp_ms;
            } else {
                break;
            }
        }
    }

    fn fix_timestamp(&mut self, other: &mut WebVttSubtitle) {
        if other.mpegts_timestamp == 0 {
            return;
        }
        let should_fix =
            if let (Some(first_new), Some(last_current)) = (other.cues.first(), self.cues.last()) {
                first_new.start_ms < last_current.end_ms && first_new.end_ms != last_current.end_ms
            } else {
                self.cues.is_empty()
            };
        if !should_fix {
            return;
        }
        let offset_ms = ((other.mpegts_timestamp - self.mpegts_timestamp) / 90_000) * 1000;
        if other
            .cues
            .first()
            .is_some_and(|cue| cue.start_ms < offset_ms)
        {
            for cue in &mut other.cues {
                cue.start_ms += offset_ms;
                cue.end_ms += offset_ms;
            }
        }
    }
}

/// Returns the timescale if an MP4 initialization segment contains WVTT.
pub fn check_wvtt_init(data: &[u8]) -> Result<Option<u32>> {
    if !data.windows(4).any(|window| window == b"wvtt") {
        return Ok(None);
    }
    Ok(find_first_full_box(data, b"mdhd")
        .as_deref()
        .and_then(parse_mdhd_timescale))
}

/// Returns true when an MP4 initialization segment contains STPP.
pub fn check_stpp_init(data: &[u8]) -> bool {
    data.windows(4).any(|window| window == b"stpp")
}

/// Extracts WVTT cues from MP4 media segment bytes.
pub fn extract_wvtt_from_segments(segments: &[Vec<u8>], timescale: u32) -> Result<WebVttSubtitle> {
    Ok(extract_wvtt_from_segments_with_console_lines(segments, timescale)?.subtitle)
}

pub(crate) fn extract_wvtt_from_segments_with_console_lines(
    segments: &[Vec<u8>],
    timescale: u32,
) -> Result<WvttExtraction> {
    if timescale == 0 {
        return Err(Error::subtitle("missing WVTT timescale"));
    }
    let mut output = WvttExtraction::default();
    for segment in segments {
        append_wvtt(&mut output, segment, timescale)?;
    }
    Ok(output)
}

fn append_wvtt(output: &mut WvttExtraction, segment: &[u8], timescale: u32) -> Result<()> {
    let cues = &mut output.subtitle.cues;
    let mut fragment = WvttFragment::default();
    collect_wvtt_fragment(segment, &mut fragment)?;
    if !fragment.saw_mdat && !fragment.saw_tfdt && !fragment.saw_trun {
        return Err(Error::subtitle("a required WVTT box is missing"));
    }
    let Some(raw_payload) = fragment.mdat else {
        return Err(Error::subtitle("WVTT media data box is missing"));
    };
    if fragment.presentations.is_empty() {
        return Ok(());
    }
    let extracted = parse_wvtt_mdat(
        &raw_payload,
        fragment.base_time,
        fragment.default_duration,
        &fragment.presentations,
        timescale,
        &mut output.console_lines,
    )?;
    for cue in extracted {
        if let Some(last) = cues.last_mut()
            && last.end_ms == cue.start_ms
            && last.settings == cue.settings
            && last.payload == cue.payload
        {
            last.end_ms = cue.end_ms;
            continue;
        }
        cues.push(cue);
    }
    Ok(())
}

/// Extracts WVTT cues from MP4 media segment files.
pub async fn extract_wvtt_from_files(paths: &[PathBuf], timescale: u32) -> Result<WebVttSubtitle> {
    Ok(extract_wvtt_from_files_with_console_lines(paths, timescale)
        .await?
        .subtitle)
}

pub(crate) async fn extract_wvtt_from_files_with_console_lines(
    paths: &[PathBuf],
    timescale: u32,
) -> Result<WvttExtraction> {
    if timescale == 0 {
        return Err(Error::subtitle("missing WVTT timescale"));
    }
    let mut output = WvttExtraction::default();
    for path in paths {
        let bytes = tokio::fs::read(path).await?;
        append_wvtt(&mut output, &bytes, timescale)?;
    }
    Ok(output)
}

/// Extracts TTML documents from plain TTML file paths.
pub async fn extract_ttml_from_files(
    paths: &[PathBuf],
    segment_time_ms: i64,
    base_timestamp_ms: i64,
) -> Result<WebVttSubtitle> {
    read_timed_files(paths, segment_time_ms, base_timestamp_ms, false).await
}

/// Extracts STPP/TTML documents from MP4 media segment bytes.
pub fn extract_stpp_from_segments(
    segments: &[Vec<u8>],
    segment_time_ms: i64,
    base_timestamp_ms: i64,
) -> Result<WebVttSubtitle> {
    let mut cues = Vec::new();
    for (index, segment) in segments.iter().enumerate() {
        append_stpp(
            &mut cues,
            segment,
            segment_time_ms.saturating_mul(index as i64),
        )?;
    }
    Ok(finish_ttml(cues, base_timestamp_ms))
}

/// Extracts STPP/TTML documents from MP4 media segment files.
pub async fn extract_stpp_from_files(
    paths: &[PathBuf],
    segment_time_ms: i64,
    base_timestamp_ms: i64,
) -> Result<WebVttSubtitle> {
    read_timed_files(paths, segment_time_ms, base_timestamp_ms, true).await
}

async fn read_timed_files(
    paths: &[PathBuf],
    segment_time_ms: i64,
    base: i64,
    mp4: bool,
) -> Result<WebVttSubtitle> {
    let mut cues = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        let offset = segment_time_ms.saturating_mul(index as i64);
        if mp4 {
            append_stpp(&mut cues, &tokio::fs::read(path).await?, offset)?;
        } else {
            append_ttml(&mut cues, &tokio::fs::read_to_string(path).await?, offset)?;
        }
    }
    Ok(finish_ttml(cues, base))
}

fn append_stpp(cues: &mut Vec<TtmlSub>, segment: &[u8], offset: i64) -> Result<()> {
    let mdats = match collect_named_box_payloads(segment, b"mdat") {
        Ok(mdats) => mdats,
        Err(error) if error.to_string().contains("invalid MP4 box size") => return Ok(()),
        Err(error) => return Err(error),
    };
    for payload in mdats {
        for doc in split_ttml_documents(&String::from_utf8_lossy(&payload))? {
            append_ttml(cues, &doc, offset)?;
        }
    }
    Ok(())
}

/// Extracts WebVTT-compatible cues from TTML documents.
pub fn extract_ttml_documents(
    documents: &[String],
    base_timestamp_ms: i64,
) -> Result<WebVttSubtitle> {
    let mut cues = Vec::new();
    for doc in documents {
        append_ttml(&mut cues, doc, 0)?;
    }
    Ok(finish_ttml(cues, base_timestamp_ms))
}

fn append_ttml(final_subs: &mut Vec<TtmlSub>, document: &str, offset: i64) -> Result<()> {
    if !document.contains("<tt") {
        return Ok(());
    }
    let document_text = repaired_ttml_document(document);
    let parsed = roxmltree::Document::parse(document_text.as_ref())
        .map_err(|error| Error::subtitle(format!("invalid TTML XML: {error}")))?;
    let clock = TtmlClock::read(parsed.root_element())?;
    let image_map = collect_ttml_images(&parsed);
    let paragraph_nodes = collect_ttml_paragraphs(&parsed);
    for node in paragraph_nodes {
        let begin = attr_local(node, "begin").unwrap_or_default();
        let end = attr_local(node, "end").unwrap_or_default();
        let region = attr_local(node, "region").unwrap_or_default();
        let contents = ttml_contents(node, &image_map);
        if contents.is_empty() {
            continue;
        }
        if begin.trim().is_empty() || end.trim().is_empty() {
            continue;
        }
        let sub = TtmlSub {
            begin: clock
                .parse(&begin)?
                .checked_add(offset)
                .ok_or_else(invalid_time)?,
            end: clock
                .parse(&end)?
                .checked_add(offset)
                .ok_or_else(invalid_time)?,
            region,
            contents,
        };
        if let Some(last) = final_subs.last_mut()
            && last.end == sub.begin
            && last.region == sub.region
            && last.contents == sub.contents
        {
            last.end = sub.end;
            continue;
        }
        if !final_subs.contains(&sub) {
            final_subs.push(sub);
        }
    }
    Ok(())
}

fn finish_ttml(final_subs: Vec<TtmlSub>, base_timestamp_ms: i64) -> WebVttSubtitle {
    let mut grouped: Vec<((i64, i64), Vec<String>)> = Vec::new();
    let mut positions = BTreeMap::<_, usize>::new();
    for sub in final_subs {
        let key = (sub.begin, sub.end);
        if let Some(&index) = positions.get(&key) {
            let contents = &mut grouped[index].1;
            contents.extend(sub.contents);
        } else {
            positions.insert(key, grouped.len());
            grouped.push((key, sub.contents));
        }
    }

    let mut cues = Vec::new();
    for ((begin, end), payloads) in grouped {
        cues.push(SubtitleCue {
            start_ms: begin,
            end_ms: end,
            payload: payloads.join(NEWLINE),
            settings: String::new(),
        });
    }
    let mut subtitle = WebVttSubtitle {
        cues,
        mpegts_timestamp: 0,
    };
    if base_timestamp_ms != 0 {
        subtitle.apply_base_timestamp(base_timestamp_ms);
    }
    subtitle
}

/// Writes image subtitle payloads to numbered PNG files and rewrites cue payloads to file names.
pub async fn write_image_pngs(
    subtitle: &mut WebVttSubtitle,
    directory: &Path,
) -> Result<Vec<SubtitleImage>> {
    write_image_pngs_from(subtitle, directory, &mut 0).await
}

pub(crate) async fn write_image_pngs_from(
    subtitle: &mut WebVttSubtitle,
    directory: &Path,
    next: &mut usize,
) -> Result<Vec<SubtitleImage>> {
    let mut images = Vec::new();
    for (cue_index, cue) in subtitle.cues.iter_mut().enumerate() {
        let Some(encoded) = cue.payload.strip_prefix("Base64::") else {
            continue;
        };
        if images.is_empty() {
            tokio::fs::create_dir_all(directory).await?;
        }
        let bytes = base64_decode(encoded.trim())?;
        let temp = crate::file_path::staging(directory).await?;
        tokio::fs::write(&temp, &bytes).await?;
        let path = loop {
            let candidate = directory.join(format!("{next}.png"));
            *next += 1;
            if !tokio::fs::try_exists(&candidate).await? {
                break candidate;
            }
        };
        crate::file_path::publish(temp, &path).await?;
        cue.payload = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_string();
        images.push(SubtitleImage { path, cue_index });
    }
    Ok(images)
}

fn parse_vtt_cue(time_line: &str, payload: &str) -> Result<SubtitleCue> {
    let normalized = time_line.replace("-->", " ");
    let parts = normalized.split_whitespace().collect::<Vec<_>>();
    if parts.len() < 2 {
        return Err(Error::subtitle("invalid WebVTT cue timeline"));
    }
    Ok(SubtitleCue {
        start_ms: parse_timestamp_ms(parts[0])?,
        end_ms: parse_timestamp_ms(parts[1])?,
        payload: remove_vtt_class_tags(&remove_zero_width_spaces(payload))?,
        settings: if parts.len() > 2 {
            parts[2..].join(" ")
        } else {
            String::new()
        },
    })
}

fn remove_zero_width_spaces(text: &str) -> String {
    text.chars().filter(|ch| (*ch as u32) != 8203).collect()
}

fn remove_vtt_class_tags(text: &str) -> Result<String> {
    static CLASS: std::sync::LazyLock<std::result::Result<Regex, regex::Error>> =
        std::sync::LazyLock::new(|| Regex::new(r"(?s)<c\..*?>(.*?)</c>"));
    let regex = CLASS
        .as_ref()
        .map_err(|error| Error::subtitle(error.to_string()))?;
    if !regex.is_match(text) {
        return Ok(text.to_string());
    }
    let mut lines = Vec::new();
    for line in text.split('\n') {
        let mut output = String::new();
        for capture in regex.captures_iter(line.trim_end()) {
            if let Some(value) = capture.get(1) {
                output.push_str(value.as_str());
                output.push(' ');
            }
        }
        lines.push(output.trim_end().to_string());
    }
    Ok(lines.join(NEWLINE).trim_end().to_string())
}

pub(crate) fn parse_timestamp_ms(value: &str) -> Result<i64> {
    let value = value.trim().replace(',', ".");
    if let Some(seconds) = value.strip_suffix('s') {
        return seconds_ms(seconds.parse().map_err(|_| invalid_time())?);
    }
    let (time_part, millis) = match value.split_once('.') {
        Some((left, right)) => {
            if right.is_empty() || !right.bytes().all(|v| v.is_ascii_digit()) {
                return Err(invalid_time());
            }
            let millis = right
                .bytes()
                .chain(std::iter::repeat(b'0'))
                .take(3)
                .fold(0_i64, |n, b| n * 10 + i64::from(b - b'0'));
            (left, millis)
        }
        None => (value.as_str(), 0),
    };
    let invalid = || Error::subtitle("invalid subtitle timestamp");
    let mut seconds = 0_i64;
    for part in time_part.split(':') {
        let component = part.parse::<i64>().map_err(|_| invalid())?;
        seconds = seconds
            .checked_mul(60)
            .and_then(|v| v.checked_add(component))
            .ok_or_else(invalid)?;
    }
    seconds
        .checked_mul(1000)
        .and_then(|v| v.checked_add(millis))
        .ok_or_else(invalid)
}

fn format_vtt_time(milliseconds: i64) -> String {
    let (hours, minutes, seconds, millis) = time_parts(milliseconds);
    format!("{hours:02}:{minutes:02}:{seconds:02}.{millis:03}")
}

fn format_srt_time(milliseconds: i64) -> String {
    let (hours, minutes, seconds, millis) = time_parts(milliseconds);
    format!("{hours:02}:{minutes:02}:{seconds:02},{millis:03}")
}

fn time_parts(milliseconds: i64) -> (i64, i64, i64, i64) {
    let clamped = milliseconds.max(0);
    let hours = clamped / 3_600_000;
    let minutes = (clamped / 60_000) % 60;
    let seconds = (clamped / 1000) % 60;
    let millis = clamped % 1000;
    (hours, minutes, seconds, millis)
}

#[derive(Clone, Debug, Default)]
struct WvttFragment {
    base_time: u64,
    default_duration: Option<u32>,
    presentations: Vec<WvttSample>,
    mdat: Option<Vec<u8>>,
    saw_tfdt: bool,
    saw_trun: bool,
    saw_mdat: bool,
}

#[derive(Clone, Debug, Default)]
struct WvttSample {
    duration: Option<u32>,
    size: Option<u32>,
    composition_offset: Option<i64>,
}

fn collect_wvtt_fragment(data: &[u8], fragment: &mut WvttFragment) -> Result<()> {
    for_each_box(data, &mut |name, payload| {
        match &name {
            b"tfdt" => {
                fragment.saw_tfdt = true;
                fragment.base_time = parse_tfdt(payload)?;
            }
            b"tfhd" => fragment.default_duration = parse_tfhd_default_duration(payload)?,
            b"trun" => {
                fragment.saw_trun = true;
                fragment.presentations = parse_trun(payload)?;
            }
            b"mdat" => {
                if fragment.saw_mdat {
                    return Err(Error::subtitle(
                        "multiple WVTT media data boxes are unsupported",
                    ));
                }
                fragment.saw_mdat = true;
                fragment.mdat = Some(payload.to_vec());
            }
            b"moof" | b"traf" => collect_wvtt_fragment(payload, fragment)?,
            _ => {}
        }
        Ok(())
    })
}

fn parse_wvtt_mdat(
    raw_payload: &[u8],
    base_time: u64,
    default_duration: Option<u32>,
    presentations: &[WvttSample],
    timescale: u32,
    console_lines: &mut Vec<String>,
) -> Result<Vec<SubtitleCue>> {
    let mut cues = Vec::new();
    let mut current_time = base_time;
    let mut offset = 0_usize;
    for presentation in presentations {
        let duration = presentation
            .duration
            .or(default_duration)
            .ok_or_else(|| Error::subtitle("WVTT sample duration is missing"))?;
        if duration == 0 {
            return Err(Error::subtitle("WVTT sample duration is zero"));
        }
        let start_time = if let Some(composition_offset) = presentation.composition_offset {
            add_signed_u64(base_time, composition_offset)?
        } else {
            current_time
        };
        current_time = start_time.saturating_add(u64::from(duration));
        let mut total_size = 0_u32;
        loop {
            let payload_size = read_u32(raw_payload, offset)?;
            let payload_size_usize = payload_size as usize;
            if payload_size_usize < 8 || offset + payload_size_usize > raw_payload.len() {
                return Err(Error::subtitle("invalid WVTT payload size"));
            }
            let name = read_name(raw_payload, offset + 4)?;
            let payload = &raw_payload[offset + 8..offset + payload_size_usize];
            total_size = total_size.saturating_add(payload_size);
            match &name {
                b"vttc" => {
                    if let Some(cue) = parse_vttc_payload(
                        payload,
                        units_to_ms(start_time, timescale),
                        units_to_ms(current_time, timescale),
                    )? {
                        cues.push(cue);
                    }
                }
                b"vtte" => {}
                _ => console_lines.push(format!("Unknown box {}! Skipping!", mp4_box_name(&name))),
            }
            offset += payload_size_usize;
            if let Some(sample_size) = presentation.size {
                if total_size > sample_size {
                    return Err(Error::subtitle("WVTT samples exceed declared sample size"));
                }
                if sample_size != 0 && total_size < sample_size {
                    continue;
                }
            }
            break;
        }
    }
    Ok(cues)
}

fn parse_vttc_payload(data: &[u8], start_ms: i64, end_ms: i64) -> Result<Option<SubtitleCue>> {
    let mut payload = String::new();
    let mut settings = String::new();
    for_each_box(data, &mut |name, box_payload| {
        match &name {
            b"payl" => {
                payload = String::from_utf8(box_payload.to_vec())
                    .map_err(|error| Error::subtitle(format!("invalid WVTT payload: {error}")))?;
            }
            b"sttg" => {
                settings = String::from_utf8(box_payload.to_vec())
                    .map_err(|error| Error::subtitle(format!("invalid WVTT settings: {error}")))?;
            }
            _ => {}
        }
        Ok(())
    })?;
    if payload.is_empty() {
        return Ok(None);
    }
    Ok(Some(SubtitleCue {
        start_ms,
        end_ms,
        payload,
        settings,
    }))
}

fn units_to_ms(value: u64, timescale: u32) -> i64 {
    ((value as f64 / f64::from(timescale)) * 1000.0).round() as i64
}

fn parse_mdhd_timescale(payload: &[u8]) -> Option<u32> {
    let version = *payload.first()?;
    let offset = if version == 1 { 20 } else { 12 };
    read_u32_opt(payload, offset)
}

fn parse_tfdt(payload: &[u8]) -> Result<u64> {
    let version = *payload
        .first()
        .ok_or_else(|| Error::subtitle("invalid TFDT box"))?;
    if version == 1 {
        read_u64(payload, 4)
    } else {
        read_u32(payload, 4).map(u64::from)
    }
}

fn parse_tfhd_default_duration(payload: &[u8]) -> Result<Option<u32>> {
    if payload.len() < 8 {
        return Err(Error::subtitle("invalid TFHD box"));
    }
    let flags = read_full_box_flags(payload)?;
    let mut offset = 8_usize;
    if flags & 0x000001 != 0 {
        offset += 8;
    }
    if flags & 0x000002 != 0 {
        offset += 4;
    }
    if flags & 0x000008 != 0 {
        return read_u32(payload, offset).map(Some);
    }
    Ok(None)
}

fn parse_trun(payload: &[u8]) -> Result<Vec<WvttSample>> {
    if payload.len() < 8 {
        return Err(Error::subtitle("invalid TRUN box"));
    }
    let version = payload[0];
    let flags = read_full_box_flags(payload)?;
    let sample_count = read_u32(payload, 4)? as usize;
    let mut offset = 8_usize;
    if flags & 0x000001 != 0 {
        offset += 4;
    }
    if flags & 0x000004 != 0 {
        offset += 4;
    }
    let mut samples = Vec::with_capacity(sample_count);
    for _ in 0..sample_count {
        let mut sample = WvttSample::default();
        if flags & 0x000100 != 0 {
            sample.duration = Some(read_u32(payload, offset)?);
            offset += 4;
        }
        if flags & 0x000200 != 0 {
            sample.size = Some(read_u32(payload, offset)?);
            offset += 4;
        }
        if flags & 0x000400 != 0 {
            offset += 4;
        }
        if flags & 0x000800 != 0 {
            sample.composition_offset = if version == 0 {
                Some(i64::from(read_u32(payload, offset)?))
            } else {
                Some(i64::from(read_i32(payload, offset)?))
            };
            offset += 4;
        }
        samples.push(sample);
    }
    Ok(samples)
}

fn read_full_box_flags(payload: &[u8]) -> Result<u32> {
    if payload.len() < 4 {
        return Err(Error::subtitle("invalid full box header"));
    }
    Ok((u32::from(payload[1]) << 16) | (u32::from(payload[2]) << 8) | u32::from(payload[3]))
}

fn collect_named_box_payloads(data: &[u8], target: &[u8; 4]) -> Result<Vec<Vec<u8>>> {
    let mut payloads = Vec::new();
    for_each_box(data, &mut |name, payload| {
        if &name == target {
            payloads.push(payload.to_vec());
        } else if matches!(
            &name,
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"moof" | b"traf"
        ) {
            payloads.extend(collect_named_box_payloads(payload, target)?);
        }
        Ok(())
    })?;
    Ok(payloads)
}

pub(crate) fn track_language(data: &[u8]) -> Option<String> {
    let mdhd = find_first_full_box(data, b"mdhd")?;
    let pos = match mdhd.first()? {
        0 => 20,
        1 => 32,
        _ => return None,
    };
    let bits = u16::from_be_bytes(mdhd.get(pos..pos + 2)?.try_into().ok()?);
    let code = [10, 5, 0].map(|shift| ((bits >> shift) & 31) as u8 + 0x60);
    code.iter()
        .all(u8::is_ascii_lowercase)
        .then(|| String::from_utf8_lossy(&code).into_owned())
}

fn find_first_full_box(data: &[u8], target: &[u8; 4]) -> Option<Vec<u8>> {
    let mut offset = 4_usize;
    while offset + 4 <= data.len() {
        if data.get(offset..offset + 4) == Some(target.as_slice()) {
            let size_offset = offset - 4;
            if let Some(size) = read_u32_opt(data, size_offset).map(|value| value as usize) {
                let end = size_offset.saturating_add(size);
                if size >= 8 && end <= data.len() {
                    return data.get(offset + 4..end).map(<[u8]>::to_vec);
                }
            }
        }
        offset += 1;
    }
    None
}

fn for_each_box<F>(data: &[u8], callback: &mut F) -> Result<()>
where
    F: FnMut([u8; 4], &[u8]) -> Result<()>,
{
    let mut offset = 0_usize;
    while offset + 8 <= data.len() {
        let mut size = read_u32(data, offset)? as usize;
        let name = read_name(data, offset + 4)?;
        let mut header_size = 8_usize;
        if size == 1 {
            let large = read_u64(data, offset + 8)?;
            size = usize::try_from(large)
                .map_err(|_| Error::subtitle("MP4 box is too large for this platform"))?;
            header_size = 16;
        } else if size == 0 {
            size = data.len() - offset;
        }
        if size < header_size || offset + size > data.len() {
            return Err(Error::subtitle("invalid MP4 box size"));
        }
        callback(name, &data[offset + header_size..offset + size])?;
        offset += size;
    }
    Ok(())
}

fn read_name(data: &[u8], offset: usize) -> Result<[u8; 4]> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| Error::subtitle("unexpected end of MP4 data"))?;
    Ok([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn mp4_box_name(name: &[u8; 4]) -> String {
    String::from_utf8_lossy(name).into_owned()
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32> {
    read_u32_opt(data, offset).ok_or_else(|| Error::subtitle("unexpected end of MP4 data"))
}

fn read_u32_opt(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset + 4)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_i32(data: &[u8], offset: usize) -> Result<i32> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| Error::subtitle("unexpected end of MP4 data"))?;
    Ok(i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_u64(data: &[u8], offset: usize) -> Result<u64> {
    let bytes = data
        .get(offset..offset + 8)
        .ok_or_else(|| Error::subtitle("unexpected end of MP4 data"))?;
    Ok(u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

fn add_signed_u64(value: u64, offset: i64) -> Result<u64> {
    if offset >= 0 {
        value
            .checked_add(offset as u64)
            .ok_or_else(|| Error::subtitle("WVTT composition timestamp overflow"))
    } else {
        value
            .checked_sub(offset.unsigned_abs())
            .ok_or_else(|| Error::subtitle("WVTT composition timestamp underflow"))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct TtmlSub {
    begin: i64,
    end: i64,
    region: String,
    contents: Vec<String>,
}

fn split_ttml_documents(text: &str) -> Result<Vec<String>> {
    let regex =
        Regex::new(r"(?s)<tt[\s\S]*?</tt>").map_err(|error| Error::subtitle(error.to_string()))?;
    Ok(regex
        .find_iter(text)
        .map(|matched| matched.as_str().to_string())
        .collect())
}

fn invalid_time() -> Error {
    Error::subtitle("invalid subtitle time or rate")
}

fn seconds_ms(value: f64) -> Result<i64> {
    let ms = value * 1000.0;
    if !ms.is_finite() || ms.abs() >= i64::MAX as f64 {
        return Err(invalid_time());
    }
    Ok(ms.round() as i64)
}

struct TtmlClock {
    frames: f64,
    ticks: f64,
    subframes: f64,
}

impl TtmlClock {
    fn read(root: roxmltree::Node<'_, '_>) -> Result<Self> {
        fn rate(s: &str) -> Result<f64> {
            s.trim()
                .parse::<u32>()
                .ok()
                .filter(|n| *n > 0)
                .map(f64::from)
                .ok_or_else(invalid_time)
        }
        let nominal = attr_local(root, "frameRate");
        let mut frames = nominal.as_deref().map(rate).transpose()?.unwrap_or(30.);
        if let Some(mult) = attr_local(root, "frameRateMultiplier") {
            let mut fields = mult.split_whitespace();
            frames *= rate(fields.next().ok_or_else(invalid_time)?)?
                / rate(fields.next().ok_or_else(invalid_time)?)?;
            if fields.next().is_some() {
                return Err(invalid_time());
            }
        }
        let subframes = attr_local(root, "subFrameRate")
            .as_deref()
            .map(rate)
            .transpose()?
            .unwrap_or(1.);
        let ticks = attr_local(root, "tickRate")
            .as_deref()
            .map(rate)
            .transpose()?
            .unwrap_or(if nominal.is_some() {
                frames * subframes
            } else {
                1.
            });
        Ok(Self {
            frames,
            ticks,
            subframes,
        })
    }

    fn parse(&self, value: &str) -> Result<i64> {
        let value = value.trim();
        if value.matches(':').count() == 3 {
            let (time, frame) = value.rsplit_once(':').ok_or_else(invalid_time)?;
            let (f, sub) = frame.split_once('.').unwrap_or((frame, "0"));
            let count = |v: &str| v.parse::<u32>().map(f64::from).map_err(|_| invalid_time());
            let frames = count(f)? + count(sub)? / self.subframes;
            return parse_timestamp_ms(time)?
                .checked_add(seconds_ms(frames / self.frames)?)
                .ok_or_else(invalid_time);
        }
        for (unit, scale) in [
            ("ms", 0.001),
            ("s", 1.),
            ("h", 3600.),
            ("m", 60.),
            ("f", 1. / self.frames),
            ("t", 1. / self.ticks),
        ] {
            if let Some(n) = value.strip_suffix(unit) {
                return seconds_ms(n.parse::<f64>().map_err(|_| invalid_time())? * scale);
            }
        }
        parse_timestamp_ms(value)
    }
}

fn collect_ttml_images(document: &roxmltree::Document<'_>) -> BTreeMap<String, String> {
    let mut images = BTreeMap::new();
    for node in document
        .descendants()
        .filter(|node| node.is_element() && node.tag_name().name() == "image")
    {
        if let Some(id) = attr_local(node, "id") {
            images.insert(id, node.text().unwrap_or_default().trim().to_string());
        }
    }
    images
}

fn collect_ttml_paragraphs<'a>(
    document: &'a roxmltree::Document<'a>,
) -> Vec<roxmltree::Node<'a, 'a>> {
    let mut nodes = document
        .descendants()
        .filter(|node| node.is_element() && node.tag_name().name() == "p")
        .collect::<Vec<_>>();
    if nodes.is_empty() {
        nodes = document
            .descendants()
            .filter(|node| node.is_element() && node.tag_name().name() == "div")
            .collect();
    }
    nodes
}

fn ttml_contents(node: roxmltree::Node<'_, '_>, images: &BTreeMap<String, String>) -> Vec<String> {
    if let Some(background) = attr_local(node, "backgroundImage") {
        let key = background.trim_start_matches('#');
        if let Some(value) = images.get(key) {
            return vec![format!("Base64::{value}")];
        }
    }

    // Text and spans form one inline flow. Only a break creates a new line.
    // Walk iteratively so deeply nested input does not recurse on the stack.
    let mut output = InlineText::default();
    let mut parents = Vec::new();
    let mut inherited = InlineStyle::default();
    for ancestor in node
        .ancestors()
        .skip(1)
        .filter(|n| n.is_element())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        inherited.apply(ancestor);
    }
    for child in node.descendants() {
        while parents
            .last()
            .is_some_and(|(parent, _)| Some(*parent) != child.parent())
        {
            parents.pop();
        }
        let mut style = parents.last().map_or(inherited, |(_, style)| *style);
        if child.is_text() {
            output.push(child.text().unwrap_or_default(), style);
        } else if child.is_element() && child.tag_name().name() == "br" {
            output.line_break(style);
        } else if child.is_element() {
            style.apply(child);
            parents.push((child, style));
        }
    }
    output.set_tags(InlineStyle::default(), false);
    if output.text.trim().is_empty() {
        Vec::new()
    } else {
        vec![output.text]
    }
}

#[derive(Clone, Copy, Default)]
struct InlineStyle {
    bold: bool,
    italic: bool,
    underline: bool,
    preserve: bool,
}

impl InlineStyle {
    fn apply(&mut self, node: roxmltree::Node<'_, '_>) {
        for attr in node.attributes() {
            match attr.name() {
                "fontWeight" => self.bold = attr.value() == "bold",
                "fontStyle" => self.italic = matches!(attr.value(), "italic" | "oblique"),
                "textDecoration" => {
                    for value in attr.value().split_whitespace() {
                        match value {
                            "underline" => self.underline = true,
                            "none" | "noUnderline" => self.underline = false,
                            _ => {}
                        }
                    }
                }
                "space" if attr.namespace() == Some("http://www.w3.org/XML/1998/namespace") => {
                    self.preserve = attr.value() == "preserve"
                }
                _ => {}
            }
        }
    }
}

#[derive(Default)]
struct InlineText {
    text: String,
    open: Vec<usize>,
    pending_space: bool,
    line_has_text: bool,
}

impl InlineText {
    fn set_tags(&mut self, style: InlineStyle, space: bool) {
        const TAGS: [(&str, &str); 3] = [("<b>", "</b>"), ("<i>", "</i>"), ("<u>", "</u>")];
        let active = [style.bold, style.italic, style.underline];
        let next = (0..TAGS.len()).filter(|&i| active[i]);
        let common = self
            .open
            .iter()
            .copied()
            .zip(next.clone())
            .take_while(|(a, b)| a == b)
            .count();
        for i in self.open.drain(common..).rev() {
            self.text.push_str(TAGS[i].1);
        }
        if space {
            self.text.push(' ');
        }
        for i in next.skip(common) {
            self.text.push_str(TAGS[i].0);
            self.open.push(i);
        }
    }

    fn line_break(&mut self, style: InlineStyle) {
        self.set_tags(style, false);
        self.text.push_str(NEWLINE);
        self.line_has_text = false;
        self.pending_space = false;
    }

    fn push(&mut self, text: &str, style: InlineStyle) {
        let mut first = true;
        for c in text.chars() {
            if !style.preserve && matches!(c, ' ' | '\n' | '\r' | '\t') {
                self.pending_space = self.line_has_text;
                continue;
            }
            if c == '\n' {
                self.line_break(style);
                continue;
            }
            if first {
                self.set_tags(style, self.pending_space);
                first = false;
            } else if self.pending_space {
                self.text.push(' ');
            }
            self.pending_space = false;
            self.line_has_text = true;
            self.text.push(c);
        }
    }
}

fn attr_local(node: roxmltree::Node<'_, '_>, name: &str) -> Option<String> {
    node.attributes()
        .find(|attribute| {
            attribute.name() == name
                || attribute
                    .name()
                    .rsplit(':')
                    .next()
                    .is_some_and(|local| local == name)
        })
        .map(|attribute| attribute.value().to_string())
}

fn repaired_ttml_document(document: &str) -> Cow<'_, str> {
    if roxmltree::Document::parse(document).is_ok() {
        return Cow::Borrowed(document);
    }
    let Ok(paragraph) = Regex::new(r"(?s)<p\b[^>]*>(.*?)</p>") else {
        return Cow::Borrowed(document);
    };
    let Ok(attr_like) = Regex::new(r#" \w+:\w+="[^"]*""#) else {
        return Cow::Borrowed(document);
    };
    let mut output = String::with_capacity(document.len());
    let mut last = 0_usize;
    let mut changed = false;
    for captures in paragraph.captures_iter(document) {
        let Some(full) = captures.get(0) else {
            continue;
        };
        let Some(inner) = captures.get(1) else {
            continue;
        };
        output.push_str(&document[last..inner.start()]);
        let inner_text = inner.as_str();
        if attr_like.is_match(inner_text)
            && roxmltree::Document::parse(&format!("<p>{inner_text}</p>")).is_err()
        {
            output.push_str(&escape_xml_text(inner_text));
            changed = true;
        } else {
            output.push_str(inner_text);
        }
        last = inner.end();
        if full.end() < last {
            last = full.end();
        }
    }
    if !changed {
        return Cow::Borrowed(document);
    }
    output.push_str(&document[last..]);
    Cow::Owned(output)
}

fn escape_xml_text(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&apos;"),
            _ => output.push(ch),
        }
    }
    output
}

fn base64_decode(input: &str) -> Result<Vec<u8>> {
    crate::base64::decode_base64(input).map_err(Error::subtitle)
}
