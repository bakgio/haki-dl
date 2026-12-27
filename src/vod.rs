//! Section listing and selection across matching VOD tracks.
mod groups;
mod preview;
mod timeline;
use crate::{Error, MediaType, Result, Stream};
use std::collections::{BTreeMap, BTreeSet};
pub(crate) use timeline::VodTimeline;

/// Stable section ID. Audio and video determine duration when present.
#[derive(Clone, Debug, PartialEq)]
pub struct VodPart {
    /// Discontinuity sequence or DASH period ordinal.
    pub id: usize,
    /// Duration in seconds.
    pub seconds: f64,
    /// Media configurations, including track languages and roles when known.
    pub formats: Vec<String>,
}

impl std::fmt::Display for VodPart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Part {} | {:.3} s | {}",
            self.id,
            self.seconds,
            self.formats.join(", ")
        )
    }
}

/// Parse comma-separated section IDs and closed ranges.
pub fn parse_part_ids(s: &str) -> Result<Vec<usize>> {
    let mut ids = BTreeSet::new();
    let number = |v: &str| {
        v.trim()
            .parse::<usize>()
            .map_err(|_| Error::config("expected VOD part IDs such as 0,2-4"))
    };
    let mut count = 0usize;
    for item in s.split(',') {
        let (a, b) = item.split_once('-').unwrap_or((item, item));
        let (a, b) = (number(a)?, number(b)?);
        if b < a || b - a > 100_000 {
            return Err(Error::config("invalid VOD part range"));
        }
        count += b - a + 1;
        if count > 100_001 {
            return Err(Error::config("too many VOD part IDs"));
        }
        ids.extend(a..=b);
    }
    Ok(ids.into_iter().collect())
}

/// Summarize sections without counting alternate tracks as additional time.
pub fn list_parts(streams: &[Stream]) -> Result<Vec<VodPart>> {
    describe_parts(streams, None)
}

fn describe_parts(
    streams: &[Stream],
    probes: Option<&BTreeMap<preview::Resource, String>>,
) -> Result<Vec<VodPart>> {
    let mut sections = BTreeMap::new();
    let mut media = BTreeMap::<usize, f64>::new();
    let mut unverified = BTreeMap::new();
    for s in streams {
        let Some(p) = &s.playlist else { continue };
        if p.is_live {
            return Err(Error::config("VOD parts require an on-demand playlist"));
        }
        let mut totals = BTreeMap::new();
        for (i, part) in p.media_parts.iter().enumerate() {
            let Some(first) = part.media_segments.first() else {
                continue;
            };
            let section = p.section(first.index);
            let id = section.map_or(i, |sec| sec.id);
            let total = totals.entry(id).or_insert(0.0);
            *total += part.total_duration();
            let item = sections.entry(id).or_insert_with(|| VodPart {
                id,
                seconds: 0.,
                formats: Vec::new(),
            });
            let period = section.and_then(|sec| sec.period.as_ref());
            let seconds = match period.and_then(|p| p.duration) {
                Some(duration) if *total <= 0. => duration,
                Some(duration) => total.min(duration),
                None => *total,
            };
            if s.media_type == Some(MediaType::Subtitles) {
                item.seconds = item.seconds.max(seconds);
            } else {
                let duration = media.entry(id).or_default();
                *duration = duration.max(seconds);
            }
            let kind = match s.media_type {
                Some(MediaType::Audio) => "audio",
                Some(MediaType::Subtitles) => "subtitle",
                _ => "video",
            };
            let init = section
                .filter(|_| kind != "subtitle" && period.is_none() && probes.is_some())
                .and_then(|sec| sec.init.as_ref());
            let verified = init
                .filter(|i| !i.is_encrypted())
                .and_then(|i| probes?.get(&preview::Resource::from(i)));
            let mut label = verified.cloned().unwrap_or_else(|| {
                let codec = period
                    .and_then(|p| p.codecs.as_deref())
                    .or(s.codecs.as_deref());
                [
                    Some(kind),
                    codec,
                    s.resolution.as_deref(),
                    s.channels.as_deref(),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ")
            });
            // A probe identifies the media format, not the rendition's purpose.
            if kind == "video"
                && !label.contains(" fps")
                && let Some(rate) = period.map_or(s.frame_rate, |p| p.frame_rate)
                && rate.is_finite()
                && rate > 0.
            {
                label.push_str(&format!(" {rate} fps"));
            }
            let roles = crate::stream_label::role_label(s);
            let name = s
                .name
                .as_deref()
                .filter(|_| s.media_type == Some(MediaType::Audio));
            for detail in [
                s.video_range.as_deref(),
                s.language
                    .as_deref()
                    .filter(|lang| !lang.eq_ignore_ascii_case("und")),
                roles.as_deref(),
                name,
            ]
            .into_iter()
            .flatten()
            {
                label.push(' ');
                label.push_str(detail);
            }
            // Distinct unknown maps are not evidence of equivalent media.
            // Use local ordinals so neither addresses nor headers reach the UI.
            if let Some(init) = init
                && verified.is_none()
            {
                let next = unverified.len() + 1;
                let id = unverified
                    .entry((preview::Resource::from(init), init.is_encrypted()))
                    .or_insert(next);
                label.push_str(&format!(" (unverified configuration {id})"));
            }
            if !item.formats.contains(&label) {
                item.formats.push(label);
            }
        }
    }
    for (id, seconds) in media {
        if let Some(part) = sections.get_mut(&id) {
            part.seconds = seconds;
        }
    }
    Ok(sections.into_values().collect())
}

fn period_ids(s: &Stream) -> BTreeSet<usize> {
    let Some(p) = &s.playlist else {
        return BTreeSet::new();
    };
    p.media_parts
        .iter()
        .filter_map(|part| {
            p.section(part.media_segments.first()?.index)
                .map(|section| section.id)
        })
        .collect()
}

fn periods_for_kind(streams: &[Stream], kind: MediaType) -> BTreeSet<usize> {
    streams
        .iter()
        .filter(|s| s.media_type.unwrap_or(MediaType::Video) == kind)
        .flat_map(period_ids)
        .collect()
}

// Prefer a continuous quality over a short-lived high bitrate rendition.
// Keep the candidates if none is complete so coverage validation can
// explain the missing period rather than silently dropping a media type.
pub(crate) fn prefer_complete_tracks(
    streams: &mut Vec<Stream>,
    labels: &crate::dash::TrackContext,
) {
    let video = periods_for_kind(streams, MediaType::Video);
    if video.len() <= 1 && periods_for_kind(streams, MediaType::Audio).len() <= 1 {
        return;
    }
    let coverage = streams.iter().map(period_ids).collect::<Vec<_>>();
    // Compare audio alternatives only within their own language, role and
    // enhancement group. Another language can have a longer or shorter run.
    let mut keep = streams
        .iter()
        .zip(&coverage)
        .map(|(s, periods)| {
            let kind = s.media_type.unwrap_or(MediaType::Video);
            !streams.iter().zip(&coverage).any(|(other, other_periods)| {
                if other_periods.len() <= periods.len() {
                    return false;
                }
                match kind {
                    MediaType::Video => {
                        other.media_type.unwrap_or(MediaType::Video) == kind
                            && other_periods == &video
                    }
                    MediaType::Audio => {
                        labels.same_track(s, other) && other_periods.is_superset(periods)
                    }
                    _ => false,
                }
            })
        })
        .collect::<Vec<_>>()
        .into_iter();
    streams.retain(|_| keep.next().unwrap_or(true));
}

pub(crate) fn check_dash_coverage(
    available: &[Stream],
    selected: &[Stream],
    labels: &crate::dash::TrackContext,
) -> Result<()> {
    // The caller has already applied the period constraints. Presence of
    // a filter alone says nothing about which periods were excluded.
    let video = periods_for_kind(available, MediaType::Video);
    let audio_periods = periods_for_kind(available, MediaType::Audio);
    for s in selected {
        let kind = s.media_type.unwrap_or(MediaType::Video);
        let audio;
        let required = match kind {
            MediaType::Video => &video,
            MediaType::Audio if audio_periods.len() > 1 => {
                // Codec and channel changes still require a compatible
                // continuation. A different language or role does not.
                audio = available
                    .iter()
                    .filter(|other| labels.same_track(s, other))
                    .flat_map(period_ids)
                    .collect::<BTreeSet<_>>();
                &audio
            }
            _ => continue,
        };
        if let Some(id) = required.difference(&period_ids(s)).next() {
            return Err(Error::compatibility(format!(
                "no compatible {kind:?} continuation for DASH period {id}"
            )));
        }
    }
    Ok(())
}

/// Exclude the same section IDs across audio, video and subtitles.
pub fn drop_parts(streams: &mut Vec<Stream>, drop: &[usize]) -> Result<()> {
    if drop.is_empty() {
        return Ok(());
    }
    let ids = drop.iter().copied().collect::<BTreeSet<_>>();
    let available = list_parts(streams)?
        .into_iter()
        .map(|p| p.id)
        .collect::<BTreeSet<_>>();
    if !ids.is_subset(&available) || ids == available {
        return Err(Error::config("unknown VOD part or no remaining parts"));
    }
    for s in streams.iter_mut() {
        if let Some(p) = s.playlist.as_mut() {
            let sections = &p.sections;
            let mut i = 0;
            p.media_parts.retain(|part| {
                let ordinal = i;
                i += 1;
                part.media_segments.first().is_some_and(|first| {
                    let id = sections
                        .range(..=first.index)
                        .next_back()
                        .map_or(ordinal, |(_, sec)| sec.id);
                    !ids.contains(&id)
                })
            });
            p.select_initialization();
        }
    }
    streams.retain(|s| s.segments_count() > 0);
    Ok(())
}

/// Select subtitle segments overlapping the media intervals retained in each
/// discontinuity. A subtitle playlist may use much longer segments than video.
pub fn align_hls_subtitles(streams: &mut [Stream]) {
    VodTimeline::align_hls(streams);
}

pub(crate) async fn inspect_parts(
    streams: &[Stream],
    request: &crate::DownloadRequest,
    transport: &crate::http::DefaultHttpClient,
    config: &crate::ParserConfig,
) -> Result<Vec<VodPart>> {
    if streams
        .iter()
        .any(|s| s.playlist.as_ref().is_some_and(|p| p.is_live))
    {
        return list_parts(streams);
    }
    let probes = request
        .cancellation_token
        .until_cancelled(preview::inspect(
            streams,
            &request.options,
            transport,
            config,
        ))
        .await??;
    describe_parts(streams, Some(&probes))
}

pub(crate) async fn prompt(
    streams: &[Stream],
    request: &crate::DownloadRequest,
    transport: &crate::http::DefaultHttpClient,
    config: &crate::ParserConfig,
) -> Result<Vec<usize>> {
    use std::io::{IsTerminal, Write};
    let mut clean;
    let preview = if request.options.ad_keywords.is_empty() {
        streams
    } else {
        clean = streams.to_vec();
        crate::selection::clean_ad_segments(&mut clean, &request.options.ad_keywords)?;
        &clean
    };
    if list_parts(preview)?.len() < 2 {
        return Ok(Vec::new());
    }
    if !std::io::stdin().is_terminal() {
        return Err(Error::config(
            "interactive VOD selection requires a terminal, use --vod-drop-parts",
        ));
    }
    let parts = inspect_parts(preview, request, transport, config).await?;
    let groups = groups::group(&parts);
    if groups.len() < 2 && request.options.vod_select_parts != Some(true) {
        return Ok(Vec::new());
    }
    let token = request.cancellation_token.clone();
    tokio::task::spawn_blocking(move || {
        for (i, group) in groups.iter().enumerate() {
            eprintln!(
                "Group {} | {} | {:.3} s | parts {}",
                i + 1,
                group.label,
                group.seconds,
                groups::ranges(&group.ids)
            );
        }
        eprint!("Exclude part IDs, 'drop 1,3' or 'keep 2' for groups (Enter keeps all) > ");
        std::io::stderr().flush()?;
        let line = read_parts(&token)?;
        groups::selection(&groups, line.trim())
    })
    .await
    .map_err(|_| Error::config("VOD selection interrupted"))?
}

#[cfg(feature = "cli")]
use crate::interactive_prompt::read_parts;

#[cfg(not(feature = "cli"))]
fn read_parts(token: &crate::CancellationToken) -> Result<String> {
    token.check()?;
    Err(Error::config("VOD prompting requires the cli feature"))
}
