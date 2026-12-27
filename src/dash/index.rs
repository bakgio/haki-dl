//! Resolve small, flat ISO BMFF segment indexes for selected VOD clips.
use crate::manifest::{MediaSection, MediaSegment, Playlist, Stream};
use crate::processor::ParserConfig;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

pub(super) fn range(text: &str) -> Option<(u64, u64)> {
    let (a, b) = text.split_once('-')?;
    let (a, b) = (a.parse().ok()?, b.parse().ok()?);
    (a <= b && b < i64::MAX as u64).then_some((a, b))
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Option<[u8; N]> {
    let (head, rest) = bytes.split_first_chunk::<N>()?;
    *bytes = rest;
    Some(*head)
}

pub(super) fn parse(
    mut data: &[u8],
    start: u64,
    total: u64,
    source: &MediaSegment,
) -> Option<(f64, Vec<MediaSegment>)> {
    let mut size = u64::from(u32::from_be_bytes(take(&mut data)?));
    if take::<4>(&mut data)? != *b"sidx" {
        return None;
    }
    let mut header = 8;
    if size == 1 {
        size = u64::from_be_bytes(take(&mut data)?);
        header = 16;
    }
    let payload = usize::try_from(size.checked_sub(header)?).ok()?;
    data = data.get(..payload)?;
    let version = take::<4>(&mut data)?[0];
    take::<4>(&mut data)?;
    let timescale = u32::from_be_bytes(take(&mut data)?);
    if timescale == 0 {
        return None;
    }
    let (earliest, offset) = match version {
        0 => (
            u64::from(u32::from_be_bytes(take(&mut data)?)),
            u64::from(u32::from_be_bytes(take(&mut data)?)),
        ),
        1 => (
            u64::from_be_bytes(take(&mut data)?),
            u64::from_be_bytes(take(&mut data)?),
        ),
        _ => return None,
    };
    let mut cursor = start.checked_add(size)?.checked_add(offset)?;
    take::<2>(&mut data)?;
    let count = u16::from_be_bytes(take(&mut data)?);
    if count == 0 || data.len() != usize::from(count) * 12 {
        return None;
    }
    let mut segments = Vec::with_capacity(usize::from(count));
    for index in 0..count {
        let length = u32::from_be_bytes(take(&mut data)?);
        let ticks = u32::from_be_bytes(take(&mut data)?);
        take::<4>(&mut data)?;
        if length == 0 || length & 0x8000_0000 != 0 || ticks == 0 {
            return None;
        }
        let end = cursor.checked_add(u64::from(length))?;
        if end > total || end > i64::MAX as u64 {
            return None;
        }
        segments.push(MediaSegment {
            index: i64::from(index),
            duration: f64::from(ticks) / f64::from(timescale),
            start_range: Some(i64::try_from(cursor).ok()?),
            expected_length: Some(i64::from(length)),
            ..source.clone()
        });
        cursor = end;
    }
    Some((earliest as f64 / f64::from(timescale), segments))
}

async fn read(
    url: &str,
    start: u64,
    end: u64,
    client: &reqwest::Client,
    config: &ParserConfig,
) -> Option<(Vec<u8>, u64)> {
    let length = usize::try_from(end.checked_sub(start)?.checked_add(1)?).ok()?;
    if !(32..=1_048_576).contains(&length) {
        return None;
    }
    if !url.starts_with("https://") && !url.starts_with("http://") {
        let path = if url.starts_with("file:") {
            reqwest::Url::parse(url).ok()?.to_file_path().ok()?
        } else {
            std::path::PathBuf::from(url)
        };
        let mut file = tokio::fs::File::open(path).await.ok()?;
        let size = file.metadata().await.ok()?.len();
        file.seek(std::io::SeekFrom::Start(start)).await.ok()?;
        let mut bytes = vec![0; length];
        file.read_exact(&mut bytes).await.ok()?;
        return Some((bytes, size));
    }
    let mut response = crate::http::apply_request_headers(client.get(url), &config.headers)
        .header("Range", format!("bytes={start}-{end}"))
        .header("Accept-Encoding", "identity")
        .send()
        .await
        .ok()?;
    if response.status() != 206 {
        return None;
    }
    let size = response
        .headers()
        .get("Content-Range")?
        .to_str()
        .ok()?
        .strip_prefix(&format!("bytes {start}-{end}/"))?
        .parse()
        .ok()?;
    if size <= end {
        return None;
    }
    let mut data = Vec::with_capacity(length);
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > length - data.len() {
            return None;
        }
        data.extend_from_slice(&chunk);
    }
    (data.len() == length).then_some((data, size))
}

async fn resolve_section(
    section: &MediaSection,
    source: &MediaSegment,
    url: &str,
    client: &reqwest::Client,
    config: &ParserConfig,
) -> Option<(MediaSection, Vec<MediaSegment>)> {
    let period = section.period.as_ref()?;
    let (start, end) = period.index_range?;
    let (data, total) = read(url, start, end, client, config).await?;
    let (earliest, segments) = parse(&data, start, total, source)?;
    let mut expanded = section.clone();
    if expanded.init.is_none() {
        let (a, b) = period
            .initialization_range
            .or_else(|| Some((0, start.checked_sub(1)?)))?;
        if b >= start {
            return None;
        }
        expanded.init = Some(MediaSegment {
            index: -1,
            duration: 0.0,
            start_range: Some(i64::try_from(a).ok()?),
            expected_length: Some(i64::try_from(b - a + 1).ok()?),
            ..source.clone()
        });
    }
    // Both origins are in seconds, even if the MPD and SIDX use different scales.
    let mut local = earliest - period.presentation_time_offset;
    expanded.segment_times = segments
        .iter()
        .map(|segment| {
            let time = (local, period.start + local);
            local += segment.duration;
            time
        })
        .collect();
    Some((expanded, segments))
}

async fn resolve(
    playlist: &mut Playlist,
    client: &reqwest::Client,
    config: &ParserConfig,
    parser: Option<&super::DashParser>,
) -> crate::Result<()> {
    if playlist.is_live {
        return Ok(());
    }
    // Fetch first. Cancellation must not leave the section map out of sync
    // with media indexes. A bad index affects only its own period.
    let mut expanded = std::collections::BTreeMap::new();
    for part in &playlist.media_parts {
        let [source] = part.media_segments.as_slice() else {
            continue;
        };
        let Some(section) = playlist.sections.get(&source.index) else {
            continue;
        };
        if source.start_range.is_some()
            || section
                .period
                .as_ref()
                .and_then(|p| p.index_range)
                .is_none()
        {
            continue;
        }
        let url = match parser {
            Some(parser) => parser.process_resolved_url(&source.url, config)?,
            None => source.url.clone(),
        };
        if let Some(result) = resolve_section(section, source, &url, client, config).await {
            expanded.insert(source.index, result);
        } else {
            config.push_diagnostic(
                crate::LogLevel::Warn,
                "DASH index unavailable or unsupported, keeping whole-file addressing",
            );
        }
    }
    if expanded.is_empty() {
        return Ok(());
    }
    // Each resolved file replaces one original position. Shift all later
    // boundaries by the extra entries, preserving gaps and original times.
    let mut extra = 0i64;
    let mut shifts = std::collections::BTreeMap::new();
    for (base, mut section) in std::mem::take(&mut playlist.sections) {
        let new_base = base.saturating_add(extra);
        shifts.insert(base, extra);
        if let Some((new_section, segments)) = expanded.get_mut(&base) {
            section = std::mem::take(new_section);
            extra = extra.saturating_add(segments.len() as i64 - 1);
        }
        playlist.sections.insert(new_base, section);
    }
    for part in &mut playlist.media_parts {
        let Some(first) = part.media_segments.first() else {
            continue;
        };
        let base = first.index;
        let shift = shifts
            .range(..=base)
            .next_back()
            .map_or(0, |(_, shift)| *shift);
        if let Some((_, mut segments)) = expanded.remove(&base) {
            for seg in &mut segments {
                seg.index = seg.index.saturating_add(base);
            }
            part.media_segments = segments;
        }
        for seg in &mut part.media_segments {
            seg.index = seg.index.saturating_add(shift);
        }
    }
    playlist.select_initialization();
    Ok(())
}

pub(super) async fn resolve_selected(
    streams: &mut [Stream],
    client: &reqwest::Client,
    config: &ParserConfig,
    parser: Option<&super::DashParser>,
) -> crate::Result<()> {
    for playlist in streams.iter_mut().filter_map(|s| s.playlist.as_mut()) {
        resolve(playlist, client, config, parser).await?;
    }
    Ok(())
}
