//! Stream selection, filtering, range clipping, ad cleanup, and naming helpers.

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use regex::Regex;
use time::OffsetDateTime;

use crate::config::{CustomRange, StreamFilter};
use crate::error::{Error, Result};
use crate::manifest::{
    ExtractorType, MediaType, Stream, audio_channel_order, compare_streams_compatible,
};

/// Applies compatibility ordering to a stream list.
pub fn order_streams(streams: &mut [Stream]) {
    streams.sort_by(compare_streams_compatible);
}

/// Selects the default automatic stream set: best basic stream, best audio per language, and all subtitles.
pub fn auto_select_streams(streams: &[Stream]) -> Vec<Stream> {
    auto_select_for_extractor(streams, None)
}

/// Selects streams with protocol-specific audio grouping when the extractor is known.
/// For HLS, the selected variant's audio group breaks ties between equal bitrates.
pub fn auto_select_for_extractor(
    streams: &[Stream],
    extractor: Option<ExtractorType>,
) -> Vec<Stream> {
    if streams.len() <= 1 {
        return streams.to_vec();
    }
    let mut selected = Vec::new();
    let mut basic_streams = streams
        .iter()
        .filter(|stream| media_is_video(stream))
        .collect::<Vec<_>>();
    basic_streams.sort_by(|a, b| compare_streams_compatible(a, b));
    if let Some(&stream) = basic_streams.first() {
        selected.push(stream.clone());
    }

    let mut audio_languages = BTreeSet::new();
    let mut audios = streams
        .iter()
        .filter(|stream| stream.media_type == Some(MediaType::Audio))
        .collect::<Vec<_>>();
    let linked_group = basic_streams
        .first()
        .filter(|_| extractor == Some(ExtractorType::Hls))
        .and_then(|video| video.audio_id.as_deref());
    audios.sort_by_key(|audio| {
        std::cmp::Reverse((
            audio.bandwidth,
            linked_group.is_some() && audio.group_id.as_deref() == linked_group,
            audio_channel_order(audio),
        ))
    });
    for stream in audios {
        let language = if extractor == Some(ExtractorType::MpegDash) {
            stream
                .language
                .as_deref()
                .unwrap_or("und")
                .to_ascii_lowercase()
        } else {
            stream.language.clone().unwrap_or_default()
        };
        if audio_languages.insert(language) {
            selected.push(stream.clone());
        }
    }

    let mut subtitles = streams
        .iter()
        .filter(|stream| stream.media_type == Some(MediaType::Subtitles))
        .cloned()
        .collect::<Vec<_>>();
    order_streams(&mut subtitles);
    selected.extend(subtitles);
    unique_streams(selected)
}

/// Selects subtitle streams only.
pub fn subtitle_only_streams(streams: &[Stream]) -> Vec<Stream> {
    streams
        .iter()
        .filter(|stream| stream.media_type == Some(MediaType::Subtitles))
        .cloned()
        .collect()
}

/// Returns the same default choices that the interactive prompt preselects.
pub fn interactive_default_streams(streams: &[Stream]) -> Vec<Stream> {
    if streams.len() <= 1 {
        return streams.to_vec();
    }
    let Some(first) = streams.first() else {
        return Vec::new();
    };
    let mut selected = vec![first.clone()];
    for (kind, linked) in [
        (MediaType::Audio, &first.audio_id),
        (MediaType::Subtitles, &first.subtitle_id),
    ] {
        if let Some(group) = linked {
            let mut candidates = streams.iter().filter(|s| s.media_type == Some(kind));
            if let Some(track) = candidates
                .clone()
                .find(|s| s.group_id.as_ref() == Some(group))
                .or_else(|| candidates.next())
            {
                selected.push(track.clone());
            }
        }
    }
    // A linked group already selected the audio default, even if the
    // matching rendition wasn't first in the surviving list.
    if first.audio_id.is_some() && media_is_video(first) {
        return unique_streams(selected);
    }
    if let Some(fallback) = streams
        .iter()
        .find(|stream| stream.media_type.is_none())
        .or_else(|| {
            streams
                .iter()
                .find(|stream| stream.media_type == Some(MediaType::Audio))
        })
        .or_else(|| {
            streams
                .iter()
                .find(|stream| stream.media_type == Some(MediaType::Subtitles))
        })
    {
        selected.push(fallback.clone());
    }
    unique_streams(selected)
}

/// Keeps streams matching a filter.
pub fn filter_keep(streams: &[Stream], filter: Option<&StreamFilter>) -> Result<Vec<Stream>> {
    let Some(filter) = filter else {
        return Ok(Vec::new());
    };
    Ok(apply_for_choice(
        matching_streams(streams, filter)?,
        &filter.for_choice,
    ))
}

pub(crate) fn matching_streams(streams: &[Stream], filter: &StreamFilter) -> Result<Vec<Stream>> {
    let mut inputs = streams.to_vec();
    if let Some(pattern) = &filter.period {
        let regex = Regex::new(pattern).map_err(|error| Error::config(error.to_string()))?;
        inputs.retain_mut(|s| retain_periods(s, &regex, true));
    }
    inputs = filter_regex(inputs, |stream| stream.group_id.as_deref(), &filter.id)?;
    inputs = filter_regex(
        inputs,
        |stream| stream.language.as_deref(),
        &filter.language,
    )?;
    inputs = filter_regex(inputs, |stream| stream.name.as_deref(), &filter.name)?;
    inputs = filter_regex(inputs, |stream| stream.codecs.as_deref(), &filter.codecs)?;
    inputs = filter_regex(
        inputs,
        |stream| stream.resolution.as_deref(),
        &filter.resolution,
    )?;
    inputs = filter_regex_owned(
        inputs,
        |stream| stream.frame_rate.map(|value| value.to_string()),
        &filter.frame_rate,
    )?;
    inputs = filter_regex(
        inputs,
        |stream| stream.channels.as_deref(),
        &filter.channels,
    )?;
    inputs = filter_regex(
        inputs,
        |stream| stream.video_range.as_deref(),
        &filter.range,
    )?;
    inputs = filter_regex(inputs, |stream| Some(stream.url.as_str()), &filter.url)?;

    if let Some(max) = filter.segment_count_max
        && inputs.iter().all(|stream| stream.segments_count() > 0)
    {
        inputs.retain(|stream| i64_from_usize(stream.segments_count()) <= max);
    }
    if let Some(min) = filter.segment_count_min
        && inputs.iter().all(|stream| stream.segments_count() > 0)
    {
        inputs.retain(|stream| i64_from_usize(stream.segments_count()) >= min);
    }
    if let Some(min) = filter.playlist_duration_min {
        inputs.retain(|stream| stream.total_duration().is_some_and(|value| value >= min));
    }
    if let Some(max) = filter.playlist_duration_max {
        inputs.retain(|stream| stream.total_duration().is_some_and(|value| value <= max));
    }
    if let Some(min) = filter.bandwidth_min {
        inputs.retain(|stream| stream.bandwidth.is_some_and(|value| value >= min));
    }
    if let Some(max) = filter.bandwidth_max {
        inputs.retain(|stream| stream.bandwidth.is_some_and(|value| value <= max));
    }
    if let Some(role) = filter.role {
        inputs.retain(|stream| stream.role == Some(role) || stream.roles.contains(&role));
    }
    Ok(inputs)
}

/// Drops streams matching a filter.
pub fn filter_drop(streams: &[Stream], filter: Option<&StreamFilter>) -> Result<Vec<Stream>> {
    let Some(filter) = filter else {
        return Ok(streams.to_vec());
    };
    let selected = filter_keep(streams, Some(filter))?;
    let Some(pattern) = &filter.period else {
        return Ok(streams
            .iter()
            .filter(|s| !selected.contains(s))
            .cloned()
            .collect());
    };
    let regex = Regex::new(pattern).map_err(|e| Error::config(e.to_string()))?;
    let mut output = streams.to_vec();
    output.retain_mut(|s| {
        let mut matched = s.clone();
        !retain_periods(&mut matched, &regex, true)
            || !selected.contains(&matched)
            || retain_periods(s, &regex, false)
    });
    Ok(output)
}

fn retain_periods(stream: &mut Stream, regex: &Regex, keep: bool) -> bool {
    let Some(p) = stream
        .playlist
        .as_mut()
        .filter(|p| p.sections.values().any(|sec| sec.period.is_some()))
    else {
        return stream
            .period_id
            .as_ref()
            .is_some_and(|id| regex.is_match(id))
            == keep;
    };
    let sections = &p.sections;
    p.media_parts.retain(|part| {
        let id = part
            .media_segments
            .first()
            .and_then(|first| sections.range(..=first.index).next_back())
            .and_then(|(_, sec)| sec.period.as_ref()?.id.as_deref());
        id.is_some_and(|id| regex.is_match(id)) == keep
    });
    p.select_initialization();
    let Some(first) = p
        .media_parts
        .iter()
        .flat_map(|part| &part.media_segments)
        .next()
    else {
        return false;
    };
    stream.period_id = p
        .section(first.index)
        .and_then(|s| s.period.as_ref()?.id.clone());
    true
}

/// Applies media-type-specific keep and drop filters.
pub fn apply_stream_filters(
    streams: &[Stream],
    select_video: &[StreamFilter],
    select_audio: &[StreamFilter],
    select_subtitle: &[StreamFilter],
    drop_video: &[StreamFilter],
    drop_audio: &[StreamFilter],
    drop_subtitle: &[StreamFilter],
) -> Result<Vec<Stream>> {
    let has_keep_filters =
        !select_video.is_empty() || !select_audio.is_empty() || !select_subtitle.is_empty();
    let basic = streams
        .iter()
        .filter(|stream| media_is_video(stream))
        .cloned()
        .collect::<Vec<_>>();
    let audios = streams
        .iter()
        .filter(|stream| stream.media_type == Some(MediaType::Audio))
        .cloned()
        .collect::<Vec<_>>();
    let subtitles = streams
        .iter()
        .filter(|stream| stream.media_type == Some(MediaType::Subtitles))
        .cloned()
        .collect::<Vec<_>>();

    let basic = apply_drop_filters_to_group(basic, drop_video)?;
    let audios = apply_drop_filters_to_group(audios, drop_audio)?;
    let subtitles = apply_drop_filters_to_group(subtitles, drop_subtitle)?;

    let mut selected = Vec::new();
    if has_keep_filters {
        selected.extend(apply_keep_filters_to_group(&basic, select_video)?);
        selected.extend(apply_keep_filters_to_group(&audios, select_audio)?);
        selected.extend(apply_keep_filters_to_group(&subtitles, select_subtitle)?);
        return Ok(selected);
    }
    selected.extend(basic);
    selected.extend(audios);
    selected.extend(subtitles);
    Ok(unique_streams(selected))
}

/// Applies a custom segment or time range to selected streams.
pub fn apply_custom_range(streams: &mut [Stream], custom_range: Option<&CustomRange>) {
    let Some(custom_range) = custom_range else {
        return;
    };
    for stream in streams {
        let mut skipped_duration = 0.0;
        let Some(playlist) = &mut stream.playlist else {
            continue;
        };
        let mut elapsed = 0.0;
        let mut started = false;
        let sections = &playlist.sections;
        for part in &mut playlist.media_parts {
            part.media_segments.retain(|segment| {
                // Cuts must not shift later segments into the removed interval.
                if let Some((&base, section)) = sections.range(..=segment.index).next_back()
                    && let Some(offset) = segment
                        .index
                        .checked_sub(base)
                        .and_then(|v| usize::try_from(v).ok())
                    && let Some(&(_, source)) = section.segment_times.get(offset)
                {
                    elapsed = source;
                }
                let keep = match custom_range {
                    CustomRange::Segment {
                        start_index,
                        end_index,
                        ..
                    } => segment.index >= *start_index && segment.index <= *end_index,
                    CustomRange::Time {
                        start_seconds,
                        end_seconds,
                        ..
                    } => elapsed >= *start_seconds && elapsed <= *end_seconds,
                };
                if keep && !started {
                    skipped_duration = elapsed;
                    started = true;
                }
                elapsed += segment.duration;
                if !started {
                    skipped_duration = elapsed;
                }
                keep
            });
        }
        playlist.select_initialization();
        playlist
            .media_parts
            .retain(|part| !part.media_segments.is_empty());
        stream.skipped_duration = Some(skipped_duration);
    }
}

/// Removes ad segments whose URL matches any supplied regex pattern.
pub fn clean_ad_segments(streams: &mut [Stream], keywords: &[String]) -> Result<()> {
    if keywords.is_empty() {
        return Ok(());
    }
    let regexes = keywords
        .iter()
        .map(|keyword| Regex::new(keyword).map_err(|error| Error::config(error.to_string())))
        .collect::<Result<Vec<_>>>()?;
    for stream in streams {
        let Some(playlist) = &mut stream.playlist else {
            continue;
        };
        let matches = |url: &str| regexes.iter().any(|regex| regex.is_match(url));
        for part in &mut playlist.media_parts {
            let init = part
                .media_segments
                .first()
                .and_then(|first| playlist.sections.range(..=first.index).next_back())
                .map_or(playlist.media_init.as_ref(), |(_, section)| {
                    section.init.as_ref()
                });
            if init.is_some_and(|s| matches(&s.url)) {
                part.media_segments.clear();
            } else {
                part.media_segments.retain(|segment| !matches(&segment.url));
            }
        }
        playlist.select_initialization();
        playlist
            .media_parts
            .retain(|part| !part.media_segments.is_empty());
    }
    Ok(())
}

/// Returns a file-system-safe file name.
pub fn valid_file_name(input: &str, replacement: &str, filter_slash: bool) -> String {
    let mut output = input.to_string();
    for invalid in invalid_file_name_chars() {
        output = output.replace(invalid, replacement);
    }
    if filter_slash {
        output = output.replace('/', replacement);
        output = output.replace('\\', replacement);
    }
    output.trim_matches('.').to_string()
}

// Leave room for temporary suffixes on filesystems with 255-byte components.
// Hash the entire original name so equal prefixes still produce distinct paths.
pub(crate) fn bounded_name(stem: &str, suffix: &str, budget: usize) -> String {
    use md5::{Digest, Md5};
    let full = format!("{stem}{suffix}");
    if full.len() <= budget {
        return full;
    }
    let digest = format!("{:x}", Md5::digest(full.as_bytes()));
    let tag = &digest[..8];
    let (base, tail) = if suffix.len() + 9 <= budget {
        (stem, suffix)
    } else {
        (full.as_str(), "")
    };
    let mut end = budget.saturating_sub(tail.len() + 9);
    while !base.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}_{tag}{tail}", &base[..end])
}

fn bounded_stem(name: &str, stream: &Stream, budget: usize) -> String {
    let (stem, suffix) = stream
        .language
        .as_deref()
        .filter(|s| !s.is_empty())
        .and_then(|lang| name.strip_suffix(lang))
        .and_then(|base| base.strip_suffix(['.', '_', '-']))
        .map_or((name, ""), |stem| (stem, &name[stem.len()..]));
    bounded_name(stem, suffix, budget)
}

/// Derives a save name from a local path or URL.
pub fn save_name_from_input(input: &str, add_suffix: bool) -> String {
    save_name_from_input_with_suffix(input, suffix_now(), add_suffix)
}

/// Derives a save name using an explicit suffix for deterministic planning and tests.
pub fn save_name_from_input_with_suffix(input: &str, suffix: String, add_suffix: bool) -> String {
    // Local file names can contain literal percent escapes and fragment markers.
    let decoded;
    let path = if input.contains("://") {
        decoded = uri_local_path(input);
        &decoded
    } else {
        input
    };
    let base = Path::new(path)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    if add_suffix {
        let name = valid_file_name(&format!("{base}_{suffix}"), "_", false);
        let suffix = format!("_{suffix}");
        if let Some(stem) = name.strip_suffix(&suffix) {
            bounded_name(stem, &suffix, 200)
        } else {
            bounded_name(&name, "", 200)
        }
    } else {
        valid_file_name(&format!("{base}_"), "_", false)
    }
}

fn uri_local_path(input: &str) -> String {
    let without_query = input.split('?').next().unwrap_or(input);
    let without_fragment = without_query.split('#').next().unwrap_or(without_query);
    let raw_path = if let Some(rest) = without_fragment.strip_prefix("file://") {
        file_uri_path(rest)
    } else if let Some(scheme_index) = without_fragment.find("://") {
        let after_scheme = &without_fragment[scheme_index + 3..];
        after_scheme
            .find('/')
            .map(|index| after_scheme[index..].to_string())
            .unwrap_or_default()
    } else {
        without_fragment.to_string()
    };
    percent_decode_lossy(&raw_path)
}

fn file_uri_path(rest: &str) -> String {
    let path = if rest.starts_with('/') {
        rest.to_string()
    } else {
        rest.find('/')
            .map(|index| rest[index..].to_string())
            .unwrap_or_default()
    };
    #[cfg(windows)]
    {
        let bytes = path.as_bytes();
        if bytes.len() > 2 && bytes[0] == b'/' && bytes[2] == b':' {
            return path[1..].to_string();
        }
    }
    path
}

pub(crate) fn percent_decode_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            output.push((high << 4) | low);
            index += 3;
            continue;
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Formats a save pattern without the extension.
pub fn format_save_pattern(
    save_pattern: &str,
    stream: &Stream,
    save_name: Option<&str>,
    task_id: usize,
) -> String {
    let mut result = save_pattern.to_string();
    let replacements = [
        ("<SaveName>", save_name.unwrap_or_default().to_string()),
        ("<Id>", task_id.to_string()),
        ("<Codecs>", stream.codecs.clone().unwrap_or_default()),
        ("<Language>", stream.language.clone().unwrap_or_default()),
        (
            "<Bandwidth>",
            stream
                .bandwidth
                .map(|value| value.to_string())
                .unwrap_or_default(),
        ),
        (
            "<Resolution>",
            stream.resolution.clone().unwrap_or_default(),
        ),
        (
            "<FrameRate>",
            stream
                .frame_rate
                .map(|value| value.to_string())
                .unwrap_or_default(),
        ),
        ("<Channels>", stream.channels.clone().unwrap_or_default()),
        (
            "<VideoRange>",
            stream.video_range.clone().unwrap_or_default(),
        ),
        (
            "<MediaType>",
            stream
                .media_type
                .map(|value| media_type_name(value).to_string())
                .unwrap_or_default(),
        ),
        ("<GroupId>", stream.group_id.clone().unwrap_or_default()),
    ];
    for (from, to) in replacements {
        result = result.replace(from, &to);
    }
    result = result.replace("__", "_").replace("..", ".");
    let name = valid_file_name(result.trim_matches('_').trim_matches('.'), "_", false);
    bounded_stem(&name, stream, 232)
}

/// Returns a collision-free output path using stream metadata attempts before copy suffixes.
pub fn handle_file_collision(original_path: &Path, stream: &Stream) -> PathBuf {
    handle_file_collision_with_reserved(original_path, stream, &HashSet::new())
}

/// Returns a collision-free output path while also avoiding paths planned in this session.
pub fn handle_file_collision_with_reserved(
    original_path: &Path,
    stream: &Stream,
    reserved: &HashSet<PathBuf>,
) -> PathBuf {
    output_candidates(original_path, stream)
        .find(|path| !reserved.contains(path) && !path.exists())
        .unwrap_or_else(|| original_path.to_owned())
}

pub(crate) async fn available_output(
    original: &Path,
    stream: &Stream,
    reserved: &HashSet<PathBuf>,
) -> Result<PathBuf> {
    for path in output_candidates(original, stream) {
        if !reserved.contains(&path) && !tokio::fs::try_exists(&path).await? {
            return Ok(path);
        }
    }
    Err(Error::config("no available output name"))
}

fn output_candidates<'a>(
    original_path: &'a Path,
    stream: &'a Stream,
) -> impl Iterator<Item = PathBuf> + 'a {
    let dir = original_path.parent().unwrap_or_else(|| Path::new(""));
    let name = original_path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let ext = original_path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| format!(".{value}"))
        .unwrap_or_default();
    let extension = ext.clone();
    let candidate = move |stem: &str| {
        let file = if ext.len() > 200 {
            bounded_name(stem, &ext, 240)
        } else {
            format!("{}{ext}", bounded_stem(stem, stream, 240 - ext.len()))
        };
        dir.join(file)
    };
    let first = if original_path.file_name().is_none_or(|n| n.len() <= 240) {
        original_path.to_path_buf()
    } else {
        candidate(name)
    };
    let variants = std::iter::once_with(move || collision_attempts(name, stream))
        .flatten()
        .map(move |stem| candidate(&valid_file_name(&stem, "_", true)));
    let copies = (1usize..).map(move |count| {
        // Preserve repeated copy suffixes while they fit. Bound the suffix
        // itself even if a large batch reserves the same output name.
        let suffix = if count <= 240 / ".copy".len() {
            ".copy".repeat(count)
        } else {
            format!(".copy{count}")
        };
        dir.join(bounded_name(name, &format!("{suffix}{extension}"), 240))
    });
    std::iter::once(first).chain(variants).chain(copies)
}

pub(crate) fn apply_keep_filters_to_group(
    streams: &[Stream],
    filters: &[StreamFilter],
) -> Result<Vec<Stream>> {
    let mut selected = Vec::new();
    for filter in filters {
        selected.extend(filter_keep(streams, Some(filter))?);
    }
    Ok(unique_streams(selected))
}

fn apply_drop_filters_to_group(
    selected: Vec<Stream>,
    filters: &[StreamFilter],
) -> Result<Vec<Stream>> {
    let mut output = selected;
    for filter in filters {
        output = filter_drop(&output, Some(filter))?;
    }
    Ok(output)
}

fn filter_regex(
    streams: Vec<Stream>,
    accessor: impl Fn(&Stream) -> Option<&str>,
    pattern: &Option<String>,
) -> Result<Vec<Stream>> {
    let Some(pattern) = pattern else {
        return Ok(streams);
    };
    let regex = Regex::new(pattern).map_err(|error| Error::config(error.to_string()))?;
    Ok(streams
        .into_iter()
        .filter(|stream| accessor(stream).is_some_and(|value| regex.is_match(value)))
        .collect())
}

fn filter_regex_owned(
    streams: Vec<Stream>,
    accessor: impl Fn(&Stream) -> Option<String>,
    pattern: &Option<String>,
) -> Result<Vec<Stream>> {
    let Some(pattern) = pattern else {
        return Ok(streams);
    };
    let regex = Regex::new(pattern).map_err(|error| Error::config(error.to_string()))?;
    Ok(streams
        .into_iter()
        .filter(|stream| accessor(stream).is_some_and(|value| regex.is_match(&value)))
        .collect())
}

pub(crate) fn apply_for_choice(streams: Vec<Stream>, choice: &str) -> Vec<Stream> {
    if choice.is_empty() || choice == "all" {
        return streams;
    }
    let worst = choice.starts_with("worst");
    let limit = choice
        .trim_start_matches(if worst { "worst" } else { "best" })
        .parse::<usize>()
        .unwrap_or(1);
    let mut groups = Vec::<Vec<Stream>>::new();
    let mut positions = std::collections::BTreeMap::new();
    for stream in streams {
        let language = stream
            .language
            .as_deref()
            .unwrap_or_default()
            .trim()
            .split(['-', '_'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let index = *positions.entry(language).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[index].push(stream);
    }
    groups
        .into_iter()
        .flat_map(|mut group| {
            group.sort_by(|a, b| {
                if worst {
                    a.bandwidth.cmp(&b.bandwidth)
                } else {
                    b.bandwidth.cmp(&a.bandwidth)
                }
            });
            group.into_iter().take(limit)
        })
        .collect()
}

fn unique_streams(streams: Vec<Stream>) -> Vec<Stream> {
    let mut output = Vec::new();
    for stream in streams {
        // IDs and displayed labels can be shared by different renditions.
        if !output.contains(&stream) {
            output.push(stream);
        }
    }
    output
}

fn media_is_video(stream: &Stream) -> bool {
    stream.media_type.is_none() || stream.media_type == Some(MediaType::Video)
}

fn collision_attempts(name: &str, stream: &Stream) -> Vec<String> {
    let mut attempts = Vec::new();
    if stream.media_type == Some(MediaType::Video) {
        if let Some(resolution) = &stream.resolution {
            attempts.push(format!("{name}.{resolution}"));
        }
        if let Some(bandwidth) = stream.bandwidth {
            attempts.push(format!("{name}.{:.1}Mbps", bandwidth as f64 / 1_000_000.0));
        }
        if let (Some(resolution), Some(bandwidth)) = (&stream.resolution, stream.bandwidth) {
            attempts.push(format!(
                "{name}.{resolution}.{:.1}Mbps",
                bandwidth as f64 / 1_000_000.0
            ));
        }
    } else if stream.media_type == Some(MediaType::Audio) {
        if let Some(language) = &stream.language {
            attempts.push(format!("{name}.{language}"));
        }
        if let Some(channels) = &stream.channels {
            attempts.push(format!("{name}.{channels}ch"));
        }
        if let (Some(language), Some(channels)) = (&stream.language, &stream.channels) {
            attempts.push(format!("{name}.{language}.{channels}ch"));
        }
        if let Some(bandwidth) = stream.bandwidth {
            attempts.push(format!("{name}.{}kbps", bandwidth / 1000));
        }
    } else if stream.media_type == Some(MediaType::Subtitles)
        && let Some(language) = &stream.language
    {
        attempts.push(format!("{name}.{language}"));
    }
    attempts
}

fn invalid_file_name_chars() -> Vec<&'static str> {
    vec![
        "\"", "<", ">", "|", "\0", "\u{1}", "\u{2}", "\u{3}", "\u{4}", "\u{5}", "\u{6}", "\u{7}",
        "\u{8}", "\u{9}", "\n", "\u{b}", "\u{c}", "\r", "\u{e}", "\u{f}", "\u{10}", "\u{11}",
        "\u{12}", "\u{13}", "\u{14}", "\u{15}", "\u{16}", "\u{17}", "\u{18}", "\u{19}", "\u{1a}",
        "\u{1b}", "\u{1c}", "\u{1d}", "\u{1e}", "\u{1f}", ":", "*", "?", "\\", "/",
    ]
}

fn media_type_name(media_type: MediaType) -> &'static str {
    match media_type {
        MediaType::Audio => "AUDIO",
        MediaType::Video => "VIDEO",
        MediaType::Subtitles => "SUBTITLES",
        MediaType::ClosedCaptions => "CLOSED_CAPTIONS",
    }
}

fn suffix_now() -> String {
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    format!(
        "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

fn i64_from_usize(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}
