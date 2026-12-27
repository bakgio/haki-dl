//! DASH MPD parsing.

mod index;
mod tracks;
pub(crate) use tracks::{TrackContext, index_periods, period_predecessors};

use crate::datetime::{parse_manifest_timestamp, parse_manifest_timestamp_millis};
use crate::error::{Error, Result};
use crate::manifest::{
    EncryptionInfo, EncryptionMethod, ExtractorType, KeySource, MediaPart, MediaSegment, MediaType,
    Playlist, RoleType, Stream,
};
use crate::numeric::parse_manifest_f64;
use crate::processor::{
    ContentProcessor, DefaultDashContentProcessor, DefaultUrlProcessor, ParserConfig,
    SignedDashUrlProcessor, UrlProcessor, combine_url,
};
use std::time::{SystemTime, UNIX_EPOCH};

/// Parsed DASH manifest result.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DashManifest {
    /// Streams exposed by the MPD.
    pub streams: Vec<Stream>,
    /// Whether the MPD type is dynamic.
    pub is_dynamic: bool,
    /// MPD publish time as source text.
    pub publish_time: Option<String>,
    /// Minimum update period in seconds.
    pub minimum_update_period: Option<f64>,
}

#[derive(Clone, Copy)]
struct PeriodClock {
    dynamic: bool,
    start: Option<f64>,
    now: f64,
    depth: f64,
}

impl PeriodClock {
    // Return the skipped prefix and the number of fully published segments.
    // Numbered templates start at the period boundary. Explicit timelines can
    // have an independent origin in media ticks.
    fn window(self, origin: f64, duration: f64, scale: f64) -> Result<(i64, i64)> {
        let start = self
            .start
            .ok_or_else(|| Error::protocol("invalid DASH availability start time"))?;
        let end = (self.now - start) * scale - origin;
        let skipped = ((end - self.depth * scale) / duration).floor().max(0.0) as i64;
        let published = (end / duration).floor().max(0.0) as i64;
        Ok((skipped, published.saturating_sub(skipped).max(0)))
    }
}

/// DASH parser.
pub struct DashParser {
    url_processors: Vec<Box<dyn UrlProcessor>>,
}

impl Default for DashParser {
    fn default() -> Self {
        Self {
            url_processors: vec![
                Box::<SignedDashUrlProcessor>::default(),
                Box::<DefaultUrlProcessor>::default(),
            ],
        }
    }
}

impl DashParser {
    /// Creates a parser with default processors.
    pub fn new() -> Self {
        Self::default()
    }

    /// Parses an MPD document after default manifest text processing.
    pub fn parse(&self, raw_text: &str, url: &str, config: &ParserConfig) -> Result<DashManifest> {
        self.parse_at(raw_text, url, config, SystemTime::now())
    }

    /// Parse an MPD at a specific wall-clock time, shared by every rendition.
    /// This also supports replaying a previously captured live manifest.
    pub fn parse_at(
        &self,
        raw_text: &str,
        url: &str,
        config: &ParserConfig,
        now: SystemTime,
    ) -> Result<DashManifest> {
        let mut parsed = self.parse_periods(raw_text, url, config, now)?;
        parsed.streams = plan_tracks(parsed.streams, parsed.is_dynamic);
        Ok(parsed)
    }

    pub(crate) fn parse_periods(
        &self,
        raw_text: &str,
        url: &str,
        config: &ParserConfig,
        now: SystemTime,
    ) -> Result<DashManifest> {
        let now = now
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or_else(|e| -e.duration().as_secs_f64());
        let mut effective_config = config.clone();
        if effective_config.url.is_empty() {
            effective_config.url = url.to_string();
        }
        let text = preprocess_dash_text(raw_text, &effective_config)?;
        let raw_text = text.as_str();
        if !raw_text.contains("<MPD") {
            return Err(Error::protocol("DASH input must contain an MPD document"));
        }
        let document = roxmltree::Document::parse(raw_text)
            .map_err(|error| Error::protocol(error.to_string()))?;
        let mpd = document
            .descendants()
            .find(|node| node.has_tag_name("MPD"))
            .ok_or_else(|| Error::protocol("MPD element not found"))?;
        let is_dynamic = attr(mpd, "type").is_some_and(|value| value == "dynamic");
        let publish_time = attr(mpd, "publishTime")
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        if let Some(value) = publish_time.as_deref()
            && parse_manifest_timestamp(value).is_none()
        {
            return Err(Error::protocol("invalid DASH publish time"));
        }
        let minimum_update_period = attr(mpd, "minimumUpdatePeriod")
            .map(|value| parse_duration(value, "minimumUpdatePeriod"))
            .transpose()?;
        let media_duration = attr(mpd, "mediaPresentationDuration")
            .map(|value| parse_duration(value, "mediaPresentationDuration"))
            .transpose()?;
        let time_shift = match attr(mpd, "timeShiftBufferDepth") {
            Some(value) if !value.is_empty() => parse_duration(value, "timeShiftBufferDepth")?,
            _ => 60.0,
        };
        let availability = attr(mpd, "availabilityStartTime")
            .and_then(parse_manifest_timestamp_millis)
            .map(|ms| ms as f64 / 1000.0);
        let mut base_url = if config.base_url.is_empty() {
            url.to_string()
        } else {
            config.base_url.clone()
        };
        base_url = extend_base_url(mpd, &base_url);

        let mut streams = Vec::new();
        let periods = children(mpd, "Period").collect::<Vec<_>>();
        let mut next_start = 0.0;
        for (ordinal, period) in periods.iter().copied().enumerate() {
            let period_start = attr(period, "start")
                .map(|v| parse_duration(v, "Period start"))
                .transpose()?
                .unwrap_or(next_start);
            let next = periods
                .get(ordinal + 1)
                .and_then(|p| attr(*p, "start"))
                .map(|v| parse_duration(v, "Period start"))
                .transpose()?;
            let period_id = attr(period, "id").map(str::to_string);
            let period_duration = attr(period, "duration")
                .map(|value| parse_duration(value, "Period duration"))
                .transpose()?
                .or_else(|| {
                    next.or(media_duration)
                        .map(|end| (end - period_start).max(0.0))
                });
            next_start = period_start + period_duration.unwrap_or_default();
            let period_base = extend_base_url(period, &base_url);
            let before_period = streams.len();
            let mut missing_media = false;
            let clock = PeriodClock {
                dynamic: is_dynamic,
                start: availability
                    .filter(|_| is_dynamic)
                    .map(|s| s + period_start),
                now,
                depth: time_shift,
            };
            for adaptation in children(period, "AdaptationSet") {
                let adaptation_base = extend_base_url(adaptation, &period_base);
                let mut carried_media_type = attr(adaptation, "contentType")
                    .or_else(|| attr(adaptation, "mimeType"))
                    .map(str::to_string);
                for representation in children(adaptation, "Representation") {
                    if carried_media_type.is_none() {
                        carried_media_type = Some(
                            attr(representation, "contentType")
                                .or_else(|| attr(representation, "mimeType"))
                                .unwrap_or_default()
                                .to_string(),
                        );
                    }
                    let representation_base = extend_base_url(representation, &adaptation_base);
                    let mut stream = self.parse_representation(
                        mpd,
                        adaptation,
                        representation,
                        carried_media_type.as_deref(),
                        &representation_base,
                        period_id.clone(),
                        period_duration,
                        clock,
                        publish_time.clone(),
                        url,
                        config,
                    )?;
                    if has_content_protection(adaptation) || has_content_protection(representation)
                    {
                        apply_content_protection(&mut stream, adaptation, representation);
                    }
                    if let Some(playlist) = stream.playlist.as_mut() {
                        // Relative addressing starts at the MPD. That default
                        // and directory bases are never single-file media.
                        if playlist
                            .media_init
                            .iter()
                            .chain(playlist.media_parts.iter().flat_map(|p| &p.media_segments))
                            .any(|s| !media_address(&s.url, url))
                        {
                            missing_media = true;
                            continue;
                        }
                        let bases = segment_bases(adaptation, representation);
                        let base_field =
                            |key| bases.iter().flatten().find_map(|&node| attr(node, key));
                        let offset = if bases.iter().any(Option::is_some) {
                            let scale = base_field("timescale")
                                .unwrap_or("1")
                                .trim()
                                .parse::<u32>()
                                .ok()
                                .filter(|v| *v > 0)
                                .ok_or_else(|| Error::protocol("invalid SegmentBase timescale"))?;
                            let ticks = base_field("presentationTimeOffset")
                                .unwrap_or("0")
                                .trim()
                                .parse::<u64>()
                                .map_err(|_| {
                                    Error::protocol("invalid SegmentBase presentationTimeOffset")
                                })?;
                            ticks as f64 / f64::from(scale)
                        } else {
                            presentation_offset(representation, adaptation)
                        };
                        let period = crate::manifest::DashPeriod {
                            minimum_update_period,
                            time_shift_buffer_depth: attr(mpd, "timeShiftBufferDepth")
                                .map(|_| time_shift),
                            volume_adjust: volume_adjust(representation, adaptation)
                                .map(str::to_owned),
                            index_range: base_field("indexRange").and_then(index::range),
                            initialization_range: bases
                                .iter()
                                .flatten()
                                .find_map(|&b| first_child(b, "Initialization"))
                                .and_then(|i| attr(i, "range"))
                                .and_then(index::range),
                            id: period_id.clone(),
                            start: period_start,
                            duration: period_duration,
                            presentation_time_offset: offset,
                            representation_id: attr(representation, "id").map(str::to_owned),
                            codecs: stream.codecs.clone(),
                            frame_rate: stream.frame_rate,
                        };
                        let mut section = playlist.sections.remove(&0).unwrap_or_default();
                        section.id = ordinal;
                        section.init = playlist.media_init.clone();
                        section.period = Some(period);
                        for (local, source) in &mut section.segment_times {
                            *source = period_start + *local;
                        }
                        // The first section starts at the playlist boundary even
                        // when a live template publishes large segment numbers.
                        playlist.sections.insert(0, section);
                    }
                    streams.push(stream);
                }
            }
            if missing_media && streams.len() == before_period {
                return Err(Error::protocol("DASH period has no usable media address"));
            }
        }
        Ok(DashManifest {
            streams,
            is_dynamic,
            publish_time,
            minimum_update_period,
        })
    }

    /// Refreshes selected streams from a newer MPD by matching stable stream identity.
    pub fn refresh_streams(
        &self,
        streams: &mut [Stream],
        raw_text: &str,
        url: &str,
        config: &ParserConfig,
    ) -> Result<()> {
        let refreshed = self.parse(raw_text, url, config)?;
        let labels = TrackContext::new(&refreshed.streams);
        for stream in streams.iter_mut() {
            if let Some(new_stream) = tracks::refreshed(stream, &refreshed.streams, &labels) {
                if stream.playlist.as_ref().is_some_and(|p| p.is_live) {
                    let known_label = stream.name.take();
                    *stream = new_stream.clone();
                    if stream.media_type == Some(MediaType::Audio) && stream.name.is_none() {
                        stream.name = known_label;
                    }
                } else if let (Some(existing), Some(updated)) =
                    (stream.playlist.as_mut(), new_stream.playlist.as_ref())
                {
                    existing.sections = updated.sections.clone();
                    existing.media_parts = updated.media_parts.clone();
                }
            } else if let Some(p) = stream.playlist.as_mut().filter(|p| p.is_live) {
                p.media_parts.clear();
                p.is_live = refreshed.is_dynamic;
            }
        }
        self.process_stream_urls(streams, config)?;
        Ok(())
    }

    /// Resolve flat single-file segment indexes for selected VOD representations.
    ///
    /// Call after URL processing and before clipping. Unsupported or unavailable
    /// indexes leave the original whole-file addressing intact.
    pub async fn resolve_segment_indexes(
        &self,
        streams: &mut [Stream],
        client: &crate::http::DefaultHttpClient,
        config: &ParserConfig,
    ) -> Result<()> {
        index::resolve_selected(streams, &client.async_client().await?, config, None).await
    }

    // Before period planning, apply URL processors to the index request only.
    // The retained media URLs go through normal processing once after selection.
    pub(crate) async fn resolve_period_index(
        &self,
        stream: &mut Stream,
        client: &reqwest::Client,
        config: &ParserConfig,
    ) -> Result<()> {
        index::resolve_selected(std::slice::from_mut(stream), client, config, Some(self)).await
    }

    /// Applies configured URL processors to already-selected DASH streams.
    pub fn process_stream_urls(&self, streams: &mut [Stream], config: &ParserConfig) -> Result<()> {
        for stream in streams {
            let Some(playlist) = &mut stream.playlist else {
                continue;
            };
            // The playlist and its sections can refer to the same initialization
            // resource. A time-dependent processor must give those copies one URL
            // or the downloader will mistake them for a change of initialization.
            let mut init_urls = std::collections::HashMap::<String, String>::new();
            let section_inits = playlist
                .sections
                .values_mut()
                .filter_map(|s| s.init.as_mut());
            for init in playlist.media_init.iter_mut().chain(section_inits) {
                if let Some(url) = init_urls.get(&init.url) {
                    init.url.clone_from(url);
                } else {
                    let url = self.process_resolved_url(&init.url, config)?;
                    init_urls.insert(init.url.clone(), url.clone());
                    init.url = url;
                }
            }
            for part in &mut playlist.media_parts {
                for segment in &mut part.media_segments {
                    segment.url = self.process_resolved_url(&segment.url, config)?;
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_representation(
        &self,
        mpd: roxmltree::Node<'_, '_>,
        adaptation: roxmltree::Node<'_, '_>,
        representation: roxmltree::Node<'_, '_>,
        carried_media_type: Option<&str>,
        base_url: &str,
        period_id: Option<String>,
        period_duration: Option<f64>,
        clock: PeriodClock,
        publish_time: Option<String>,
        url: &str,
        config: &ParserConfig,
    ) -> Result<Stream> {
        let mime_type = attr(representation, "mimeType").or_else(|| attr(adaptation, "mimeType"));
        let codecs = attr(representation, "codecs")
            .or_else(|| attr(adaptation, "codecs"))
            .map(str::to_string);
        let content_type =
            attr(representation, "contentType").or_else(|| attr(adaptation, "contentType"));
        let mut media_type = media_type(
            content_type.or(carried_media_type),
            mime_type,
            codecs.as_deref(),
        );
        let (role, roles) = track_roles(representation, adaptation, media_type);
        let forces_subtitle_role =
            matches!(role, Some(RoleType::Subtitle | RoleType::ForcedSubtitle));
        if forces_subtitle_role {
            media_type = Some(MediaType::Subtitles);
        }
        let extension = extension_from_mime(mime_type, media_type == Some(MediaType::Subtitles));
        let mut playlist = Playlist {
            url: url.to_string(),
            is_live: clock.dynamic,
            refresh_interval_ms: clock.depth * 500.0,
            media_parts: vec![MediaPart::default()],
            ..Playlist::default()
        };
        self.fill_segments(
            mpd,
            adaptation,
            representation,
            base_url,
            period_duration,
            clock,
            &mut playlist,
        )?;
        let waiting_for_live_template = clock.dynamic
            && [representation, adaptation].iter().any(|node| {
                first_child(*node, "SegmentTemplate").is_some()
                    || first_child(*node, "SegmentList").is_some()
            });
        if !waiting_for_live_template && playlist.media_parts[0].media_segments.is_empty() {
            playlist.media_parts[0].media_segments.push(MediaSegment {
                index: 0,
                duration: period_duration.unwrap_or(0.0),
                url: base_url.to_string(),
                ..MediaSegment::default()
            });
        }
        tracks::normalize(&mut playlist, clock);
        let group_id = dash_group_id(representation, adaptation);
        Ok(Stream {
            id: group_id.clone().unwrap_or_else(|| base_url.to_string()),
            media_type,
            group_id,
            bandwidth: Some(parse_optional_i32_to_i64(
                attr(representation, "bandwidth"),
                "DASH bandwidth",
                0,
            )?),
            codecs,
            language: filter_language(
                attr(representation, "lang").or_else(|| attr(adaptation, "lang")),
            ),
            name: child_text(representation, "Label").or_else(|| child_text(adaptation, "Label")),
            frame_rate: source_frame_rate(adaptation, representation)?,
            resolution: resolution(representation),
            channels: audio_channels(representation).or_else(|| audio_channels(adaptation)),
            extension,
            role,
            roles,
            video_range: attr(representation, "videoRange")
                .or_else(|| attr(adaptation, "videoRange"))
                .map(str::to_string),
            publish_time,
            period_id,
            url: url.to_string(),
            original_url: config.original_url.clone(),
            playlist: Some(playlist),
            ..Stream::default()
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_segments(
        &self,
        _mpd: roxmltree::Node<'_, '_>,
        adaptation: roxmltree::Node<'_, '_>,
        representation: roxmltree::Node<'_, '_>,
        base_url: &str,
        period_duration: Option<f64>,
        clock: PeriodClock,
        playlist: &mut Playlist,
    ) -> Result<()> {
        if let Some(segment_base) = segment_bases(adaptation, representation)
            .into_iter()
            .flatten()
            .find(|&node| first_child(node, "Initialization").is_some())
        {
            self.parse_segment_base(segment_base, base_url, period_duration, playlist)?;
        }
        if let Some(segment_list) = first_child(representation, "SegmentList") {
            let outer = first_child(adaptation, "SegmentList").unwrap_or(segment_list);
            self.parse_segment_list(
                segment_list,
                outer,
                base_url,
                period_duration,
                clock,
                playlist,
            )?;
        } else if !has_addressing(representation)
            && let Some(list) = first_child(adaptation, "SegmentList")
        {
            let mut inherited = playlist.clone();
            self.parse_segment_list(list, list, base_url, period_duration, clock, &mut inherited)?;
            let part = &inherited.media_parts[0];
            // A shorter inherited list may be the only actual media. Prefer
            // a complete standalone file when there is one.
            if !part.media_segments.is_empty()
                && (!media_address(base_url, &playlist.url)
                    || period_duration.is_none_or(|d| {
                        part.total_duration() == 0.0 || part.total_duration() + 0.001 >= d
                    }))
            {
                *playlist = inherited;
            }
        }
        if let Some(segment_template) =
            first_child(representation, "SegmentTemplate").or_else(|| {
                first_child(adaptation, "SegmentTemplate")
                    .filter(|_| !has_addressing(representation))
            })
        {
            let outer = first_child(adaptation, "SegmentTemplate").unwrap_or(segment_template);
            self.parse_segment_template(
                segment_template,
                outer,
                representation,
                base_url,
                period_duration,
                clock,
                playlist,
            )?;
        }
        Ok(())
    }

    fn parse_segment_base(
        &self,
        segment_base: roxmltree::Node<'_, '_>,
        base_url: &str,
        duration: Option<f64>,
        playlist: &mut Playlist,
    ) -> Result<()> {
        if let Some(initialization) = first_child(segment_base, "Initialization") {
            if let Some(source_url) = attr(initialization, "sourceURL") {
                playlist.media_init = Some(init_segment(
                    self.resolve_url(source_url, base_url),
                    attr(initialization, "range"),
                )?);
            } else {
                playlist.media_parts[0].media_segments.push(MediaSegment {
                    index: 0,
                    duration: duration.unwrap_or(0.0),
                    url: base_url.to_string(),
                    ..MediaSegment::default()
                });
            }
        }
        Ok(())
    }

    fn parse_segment_list(
        &self,
        list: roxmltree::Node<'_, '_>,
        outer: roxmltree::Node<'_, '_>,
        base_url: &str,
        period_duration: Option<f64>,
        clock: PeriodClock,
        playlist: &mut Playlist,
    ) -> Result<()> {
        if let Some(init) =
            first_child(list, "Initialization").or_else(|| first_child(outer, "Initialization"))
        {
            let init_url = attr(init, "sourceURL")
                .map(|source_url| self.resolve_url(source_url, base_url))
                .unwrap_or_else(|| base_url.to_string());
            playlist.media_init = Some(init_segment(init_url, attr(init, "range"))?);
        }
        let inherited = |name| attr(list, name).or_else(|| attr(outer, name));
        let timescale =
            parse_optional_i32(inherited("timescale"), "SegmentList timescale", 1)? as f64;
        if timescale <= 0.0 {
            return Err(Error::protocol("invalid SegmentList timescale"));
        }
        let urls = if first_child(list, "SegmentURL").is_some() {
            list
        } else {
            outer
        };
        let mut segments = children(urls, "SegmentURL").map(|node| -> Result<_> {
            let mut segment = MediaSegment {
                url: attr(node, "media")
                    .map(|media| self.resolve_url(media, base_url))
                    .unwrap_or_else(|| base_url.to_string()),
                ..MediaSegment::default()
            };
            if let Some(range) = attr(node, "mediaRange") {
                apply_range(&mut segment, range)?;
            }
            Ok(segment)
        });
        if let Some(timeline) = first_child(list, "SegmentTimeline").or_else(|| {
            first_child(outer, "SegmentTimeline").filter(|_| attr(list, "duration").is_none())
        }) {
            let offset = parse_optional_i64(
                inherited("presentationTimeOffset"),
                "SegmentList presentationTimeOffset",
                0,
            )?;
            let count = children(urls, "SegmentURL").count() as i64;
            Self::expand_timeline(
                clock,
                timeline,
                0,
                timescale,
                offset,
                period_duration,
                Some(count),
                playlist,
                |_, _| {
                    segments.next().ok_or_else(|| {
                        Error::protocol("SegmentTimeline has more entries than SegmentURL elements")
                    })?
                },
            )?;
            if segments.next().is_some() {
                return Err(Error::protocol(
                    "SegmentTimeline has fewer entries than SegmentURL elements",
                ));
            }
        } else {
            let duration =
                parse_optional_i64(inherited("duration"), "SegmentList duration", 0)? as f64;
            for (index, segment) in segments.enumerate() {
                playlist.media_parts[0].media_segments.push(MediaSegment {
                    index: index as i64,
                    duration: duration / timescale,
                    ..segment?
                });
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_segment_template(
        &self,
        segment_template: roxmltree::Node<'_, '_>,
        outer: roxmltree::Node<'_, '_>,
        representation: roxmltree::Node<'_, '_>,
        base_url: &str,
        period_duration: Option<f64>,
        clock: PeriodClock,
        playlist: &mut Playlist,
    ) -> Result<()> {
        let representation_id = attr(representation, "id").unwrap_or_default();
        let bandwidth = attr(representation, "bandwidth").unwrap_or_default();
        let timescale = parse_optional_i32(
            attr(segment_template, "timescale").or_else(|| attr(outer, "timescale")),
            "SegmentTemplate timescale",
            1,
        )? as f64;
        let start_number = parse_optional_i64(
            attr(segment_template, "startNumber").or_else(|| attr(outer, "startNumber")),
            "SegmentTemplate startNumber",
            1,
        )?;
        let presentation_time_offset = parse_optional_i64(
            attr(segment_template, "presentationTimeOffset")
                .or_else(|| attr(outer, "presentationTimeOffset")),
            "SegmentTemplate presentationTimeOffset",
            0,
        )?;
        if timescale <= 0.0 {
            return Err(Error::protocol("DASH timescale must be positive"));
        }
        let initialization =
            attr(segment_template, "initialization").or_else(|| attr(outer, "initialization"));
        if let Some(initialization) = initialization {
            let init = replace_template(initialization, representation_id, bandwidth, None, None);
            playlist.media_init = Some(MediaSegment {
                index: -1,
                url: self.resolve_url(&init, base_url),
                ..MediaSegment::default()
            });
        } else if let Some(init) = first_child(segment_template, "Initialization")
            .or_else(|| first_child(outer, "Initialization"))
        {
            let resource = attr(init, "sourceURL")
                .map(|source| {
                    self.resolve_url(
                        &replace_template(source, representation_id, bandwidth, None, None),
                        base_url,
                    )
                })
                .unwrap_or_else(|| base_url.to_owned());
            playlist.media_init = Some(init_segment(resource, attr(init, "range"))?);
        }
        let Some(media_template) = attr(segment_template, "media").or_else(|| attr(outer, "media"))
        else {
            return Err(Error::protocol("SegmentTemplate media is invalid"));
        };
        if let Some(timeline) = first_child(segment_template, "SegmentTimeline").or_else(|| {
            // A new local media template with duration addressing supersedes
            // the parent's timeline. Initialization-only overrides inherit it.
            first_child(outer, "SegmentTimeline").filter(|_| {
                attr(segment_template, "duration").is_none()
                    && (attr(segment_template, "media").is_none()
                        || attr(outer, "duration").is_none())
            })
        }) {
            Self::expand_timeline(
                clock,
                timeline,
                start_number,
                timescale,
                presentation_time_offset,
                period_duration,
                None,
                playlist,
                |number, time| {
                    let media = replace_template(
                        media_template,
                        representation_id,
                        bandwidth,
                        Some(number),
                        Some(time),
                    );
                    Ok(MediaSegment {
                        name_from_var: media_template.contains("$Time").then(|| time.to_string()),
                        url: self.resolve_url(&media, base_url),
                        ..MediaSegment::default()
                    })
                },
            )?;
        } else if let Some(duration_value) =
            attr(segment_template, "duration").or_else(|| attr(outer, "duration"))
        {
            let duration = parse_i64(duration_value, "SegmentTemplate duration")? as f64;
            if duration == 0.0 {
                return Err(Error::protocol("SegmentTemplate duration must be positive"));
            }
            if duration < 0.0 {
                return Ok(());
            }
            let total = period_duration
                .map(|seconds| ((seconds * timescale) / duration).ceil() as i64)
                .unwrap_or(0);
            let (skipped, count) = if clock.dynamic && period_duration.is_none() {
                clock.window(0.0, duration, timescale)?
            } else {
                (0, total)
            };
            let first_number = start_number
                .checked_add(skipped)
                .ok_or_else(|| Error::protocol("DASH segment number overflow"))?;
            check_segment_count(count)?;
            for offset in 0..count {
                let number = first_number
                    .checked_add(offset)
                    .ok_or_else(|| Error::protocol("DASH segment number overflow"))?;
                let media = replace_template(
                    media_template,
                    representation_id,
                    bandwidth,
                    Some(number),
                    None,
                );
                let local = number.saturating_sub(start_number) as f64 * duration / timescale;
                if clock.dynamic {
                    playlist
                        .sections
                        .entry(0)
                        .or_default()
                        .segment_times
                        .push((local, 0.));
                }
                playlist.media_parts[0].media_segments.push(MediaSegment {
                    index: if clock.dynamic { number } else { offset },
                    program_date_time: dash_timestamp(clock.start, local),
                    duration: duration / timescale,
                    name_from_var: if media_template.contains("$Number") {
                        Some(number.to_string())
                    } else {
                        None
                    },
                    url: self.resolve_url(&media, base_url),
                    ..MediaSegment::default()
                });
            }
        } else {
            return Err(Error::protocol("SegmentTemplate duration is invalid"));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn expand_timeline(
        clock: PeriodClock,
        timeline: roxmltree::Node<'_, '_>,
        mut number: i64,
        timescale: f64,
        presentation_time_offset: i64,
        period_duration: Option<f64>,
        url_count: Option<i64>,
        playlist: &mut Playlist,
        mut source: impl FnMut(i64, i64) -> Result<MediaSegment>,
    ) -> Result<()> {
        let mut current_time = 0_i64;
        let mut segment_index = 0_i64;
        let mut items = children(timeline, "S").peekable();
        while let Some(item) = items.next() {
            if let Some(value) = attr(item, "t") {
                let start = parse_i64(value, "SegmentTimeline t")?;
                current_time = start;
            }
            let duration = parse_optional_i64(attr(item, "d"), "SegmentTimeline d", 0)?;
            let repeat = parse_optional_i64(attr(item, "r"), "SegmentTimeline r", 0)?;
            if duration <= 0 {
                return Err(Error::protocol("SegmentTimeline duration must be positive"));
            }
            let count = if repeat < 0 {
                let end = items
                    .peek()
                    .and_then(|next| attr(*next, "t"))
                    .map(|v| parse_i64(v, "SegmentTimeline t"))
                    .transpose()?
                    .or_else(|| {
                        period_duration.map(|seconds| {
                            presentation_time_offset
                                .saturating_add((seconds * timescale).ceil() as i64)
                        })
                    });
                match (end, url_count) {
                    (Some(end), _) if end <= current_time => {
                        return Err(Error::protocol("non-increasing SegmentTimeline boundary"));
                    }
                    (Some(end), _) => {
                        end.saturating_sub(current_time).saturating_sub(1) / duration + 1
                    }
                    (None, Some(total)) => (total - segment_index).max(1),
                    (None, None) if clock.start.is_some() => {
                        let origin = current_time as f64 - presentation_time_offset as f64;
                        let (skipped, count) = clock.window(origin, duration as f64, timescale)?;
                        current_time = skipped
                            .checked_mul(duration)
                            .and_then(|d| current_time.checked_add(d))
                            .ok_or_else(|| Error::protocol("DASH timeline overflow"))?;
                        number = number
                            .checked_add(skipped)
                            .ok_or_else(|| Error::protocol("DASH segment number overflow"))?;
                        count
                    }
                    (None, None) => 1,
                }
            } else {
                repeat.saturating_add(1)
            };
            check_segment_count(segment_index.saturating_add(count))?;
            for _ in 0..count {
                let local = (current_time as f64 - presentation_time_offset as f64) / timescale;
                playlist
                    .sections
                    .entry(0)
                    .or_default()
                    .segment_times
                    .push((local, 0.));
                playlist.media_parts[0].media_segments.push(MediaSegment {
                    index: segment_index,
                    program_date_time: dash_timestamp(clock.start, local),
                    duration: duration as f64 / timescale,
                    ..source(number, current_time)?
                });
                current_time = current_time
                    .checked_add(duration)
                    .ok_or_else(|| Error::protocol("DASH timeline overflow"))?;
                number = number
                    .checked_add(1)
                    .ok_or_else(|| Error::protocol("DASH segment number overflow"))?;
                segment_index += 1;
            }
        }
        Ok(())
    }

    fn resolve_url(&self, value: &str, base_url: &str) -> String {
        combine_url(base_url, value)
    }

    fn process_resolved_url(&self, url: &str, config: &ParserConfig) -> Result<String> {
        let mut resolved = url.to_string();
        let processors = self
            .url_processors
            .iter()
            .map(|processor| processor.as_ref())
            .collect::<Vec<_>>();
        for processor in processors {
            if processor.can_process(ExtractorType::MpegDash, &resolved, config) {
                resolved = processor.process(&resolved, config)?;
            }
        }
        Ok(resolved)
    }
}

// SegmentTemplate may describe a very large window with only a few bytes.
fn check_segment_count(count: i64) -> Result<()> {
    if usize::try_from(count).map_or(true, |n| {
        n > crate::ResourceLimits::default().max_segments_per_stream
    }) {
        return Err(Error::protocol("DASH template exceeds the segment limit"));
    }
    Ok(())
}

fn dash_timestamp(anchor: Option<f64>, offset: f64) -> Option<String> {
    let nanos = ((anchor? + offset) * 1e9).round() as i128;
    time::OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()
        .map(crate::datetime::iso_timestamp)
}

fn has_addressing(node: roxmltree::Node<'_, '_>) -> bool {
    ["SegmentList", "SegmentBase", "SegmentTemplate"]
        .iter()
        .any(|name| first_child(node, name).is_some())
}

// Inherit each field separately, stopping at an overriding addressing mode.
fn segment_bases<'a>(
    adaptation: roxmltree::Node<'a, 'a>,
    representation: roxmltree::Node<'a, 'a>,
) -> [Option<roxmltree::Node<'a, 'a>>; 3] {
    let mut bases = [None; 3];
    for (slot, node) in bases.iter_mut().zip(
        [Some(representation), Some(adaptation), adaptation.parent()]
            .into_iter()
            .flatten(),
    ) {
        *slot = first_child(node, "SegmentBase");
        if slot.is_none() && has_addressing(node) {
            break;
        }
    }
    bases
}

fn presentation_offset<'a>(
    rep: roxmltree::Node<'a, 'a>,
    adaptation: roxmltree::Node<'a, 'a>,
) -> f64 {
    let addressing = [rep, adaptation].into_iter().find_map(|node| {
        first_child(node, "SegmentTemplate").or_else(|| first_child(node, "SegmentList"))
    });
    let Some(node) = addressing else { return 0.0 };
    let inherited = if node.has_tag_name("SegmentTemplate") {
        first_child(adaptation, "SegmentTemplate")
    } else {
        first_child(adaptation, "SegmentList")
    };
    let field = |key| attr(node, key).or_else(|| inherited.and_then(|outer| attr(outer, key)));
    let scale = field("timescale")
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| *v > 0.0 && v.is_finite())
        .unwrap_or(1.0);
    field("presentationTimeOffset")
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or_default()
        / scale
}

fn volume_adjust<'a>(
    rep: roxmltree::Node<'a, 'a>,
    adaptation: roxmltree::Node<'a, 'a>,
) -> Option<&'a str> {
    [rep, adaptation]
        .into_iter()
        .filter_map(|n| attr(n, "volumeAdjust"))
        .map(str::trim)
        .find(|s| !s.is_empty())
}

fn dash_group_id(
    representation: roxmltree::Node<'_, '_>,
    adaptation: roxmltree::Node<'_, '_>,
) -> Option<String> {
    let mut id = attr(representation, "id").map(str::to_string)?;
    if let Some(volume_adjust) = volume_adjust(representation, adaptation) {
        id.push('-');
        id.push_str(volume_adjust);
    }
    Some(id)
}

fn filter_language(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    if !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-'))
    {
        Some(value.to_string())
    } else {
        Some("und".to_string())
    }
}

pub(crate) fn plan_tracks(streams: Vec<Stream>, live: bool) -> Vec<Stream> {
    let labels = TrackContext::new(&streams);
    let mut tracks = tracks::plan(streams, live, "", &labels);
    apply_dash_default_external_tracks(&mut tracks);
    normalize_dash_extensions(&mut tracks);
    tracks
}

pub(crate) fn ranked_tracks(
    streams: Vec<Stream>,
    choice: &str,
    labels: &TrackContext,
) -> Vec<Stream> {
    let mut tracks = tracks::plan(streams, false, choice, labels);
    normalize_dash_extensions(&mut tracks);
    tracks
}

pub(crate) fn apply_dash_default_external_tracks(streams: &mut [Stream]) {
    // Manifest order breaks equal-bandwidth ties, including after exclusions.
    let preferred = |kind| {
        streams
            .iter()
            .filter(|s| s.media_type == Some(kind))
            .min_by_key(|s| std::cmp::Reverse(s.bandwidth))
            .and_then(|s| s.group_id.clone())
    };
    let audio_id = preferred(MediaType::Audio);
    let subtitle_id = preferred(MediaType::Subtitles);
    for stream in streams
        .iter_mut()
        .filter(|stream| stream.resolution.is_some())
    {
        if stream.audio_id.is_none() {
            stream.audio_id = audio_id.clone();
        }
        if stream.subtitle_id.is_none() {
            stream.subtitle_id = subtitle_id.clone();
        }
    }
}

fn normalize_dash_extensions(streams: &mut [Stream]) {
    for stream in streams {
        let segment_count = stream.segments_count();
        if stream.media_type == Some(MediaType::Subtitles) {
            if stream.extension.as_deref() == Some("mp4") {
                stream.extension = Some("m4s".to_string());
            }
        } else if stream.extension.is_none() || segment_count > 1 {
            stream.extension = Some("m4s".to_string());
        }
    }
}

fn preprocess_dash_text(raw_text: &str, config: &ParserConfig) -> Result<String> {
    let trimmed = raw_text.trim().trim_start_matches('\u{feff}').trim_start();
    let processor = DefaultDashContentProcessor;
    if processor.can_process(ExtractorType::MpegDash, trimmed, config) {
        processor.process(trimmed, config)
    } else {
        Ok(trimmed.to_string())
    }
}

fn apply_content_protection(
    stream: &mut Stream,
    adaptation: roxmltree::Node<'_, '_>,
    representation: roxmltree::Node<'_, '_>,
) {
    let protection =
        content_protection_info(adaptation).merge_missing(content_protection_info(representation));
    let encryption = EncryptionInfo {
        method: EncryptionMethod::Cenc,
        kid: protection.kid,
        scheme: protection.scheme,
        protection_data: protection.protection_data,
        source: KeySource::Inline,
        ..EncryptionInfo::default()
    };
    if let Some(playlist) = &mut stream.playlist {
        if let Some(init) = &mut playlist.media_init {
            init.encryption = encryption.clone();
        }
        for segment in &mut playlist.media_parts[0].media_segments {
            segment.encryption = encryption.clone();
        }
    }
}

fn has_content_protection(node: roxmltree::Node<'_, '_>) -> bool {
    children(node, "ContentProtection").next().is_some()
}

#[derive(Clone, Debug, Default)]
struct DashProtectionInfo {
    kid: Option<Vec<u8>>,
    scheme: Option<String>,
    protection_data: Option<Vec<u8>>,
}

impl DashProtectionInfo {
    fn merge_missing(mut self, other: Self) -> Self {
        if self.kid.is_none() {
            self.kid = other.kid;
        }
        if self.scheme.is_none() {
            self.scheme = other.scheme;
        }
        if self.protection_data.is_none() {
            self.protection_data = other.protection_data;
        }
        self
    }
}

fn content_protection_info(node: roxmltree::Node<'_, '_>) -> DashProtectionInfo {
    let mut info = DashProtectionInfo::default();
    let mut first_pssh = None;
    let mut widevine_pssh = None;
    for protection in children(node, "ContentProtection") {
        if info.kid.is_none() {
            info.kid = content_protection_kid(protection);
        }
        if info.scheme.is_none() {
            info.scheme = content_protection_scheme(protection);
        }
        let pssh = children(protection, "pssh")
            .find_map(|pssh| pssh.text().map(|text| text.as_bytes().to_vec()));
        if first_pssh.is_none() {
            first_pssh = pssh.clone();
        }
        if is_widevine_protection(protection) && pssh.is_some() {
            widevine_pssh = pssh;
        }
    }
    info.protection_data = widevine_pssh.or(first_pssh);
    info
}

fn content_protection_kid(node: roxmltree::Node<'_, '_>) -> Option<Vec<u8>> {
    node.attributes()
        .find(|attribute| attribute.name().eq_ignore_ascii_case("default_KID"))
        .and_then(|attribute| parse_kid_hex(attribute.value()))
}

fn content_protection_scheme(node: roxmltree::Node<'_, '_>) -> Option<String> {
    if let Some(value) = attr(node, "value")
        && !value.trim().is_empty()
    {
        return Some(value.trim().to_ascii_lowercase());
    }
    attr(node, "schemeIdUri")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase)
}

fn is_widevine_protection(node: roxmltree::Node<'_, '_>) -> bool {
    attr(node, "schemeIdUri")
        .map(|value| normalize_token(value).contains("edef8ba979d64acea3c827dcd51d21ed"))
        .unwrap_or(false)
}

fn parse_kid_hex(value: &str) -> Option<Vec<u8>> {
    let first = value
        .split_whitespace()
        .next()
        .unwrap_or(value)
        .trim_matches('{')
        .trim_matches('}');
    let hex = first.chars().filter(|ch| *ch != '-').collect::<String>();
    if hex.len() != 32 || !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = Vec::with_capacity(16);
    let mut chars = hex.chars();
    while let Some(high) = chars.next() {
        let low = chars.next()?;
        let high = hex_value(high)?;
        let low = hex_value(low)?;
        bytes.push((high << 4) | low);
    }
    Some(bytes)
}

fn hex_value(ch: char) -> Option<u8> {
    match ch {
        '0'..='9' => Some(ch as u8 - b'0'),
        'a'..='f' => Some(ch as u8 - b'a' + 10),
        'A'..='F' => Some(ch as u8 - b'A' + 10),
        _ => None,
    }
}

fn init_segment(url: String, range: Option<&str>) -> Result<MediaSegment> {
    let mut segment = MediaSegment {
        index: -1,
        url,
        ..MediaSegment::default()
    };
    if let Some(range) = range {
        apply_range(&mut segment, range)?;
    }
    Ok(segment)
}

fn apply_range(segment: &mut MediaSegment, range: &str) -> Result<()> {
    let (start, stop) = range
        .split_once('-')
        .ok_or_else(|| Error::protocol("range must use start-stop syntax"))?;
    let start = start
        .parse::<i64>()
        .map_err(|_| Error::protocol("range start is invalid"))?;
    let stop = stop
        .parse::<i64>()
        .map_err(|_| Error::protocol("range stop is invalid"))?;
    segment.start_range = Some(start);
    if start < 0 || stop < start {
        return Err(Error::protocol("invalid DASH range"));
    }
    segment.expected_length = Some(
        (stop - start)
            .checked_add(1)
            .ok_or_else(|| Error::protocol("DASH range overflow"))?,
    );
    Ok(())
}

pub(crate) fn is_stpp(codec: &str) -> bool {
    codec
        .split('.')
        .next()
        .is_some_and(|id| id.eq_ignore_ascii_case("stpp"))
}

fn media_type(
    source_type: Option<&str>,
    mime: Option<&str>,
    codecs: Option<&str>,
) -> Option<MediaType> {
    match source_type.and_then(|value| value.split('/').next()) {
        Some("audio") => Some(MediaType::Audio),
        Some("video") => None,
        Some("text") => Some(MediaType::Subtitles),
        _ if mime == Some("application/ttml+xml")
            || codecs.is_some_and(|c| is_stpp(c) || c == "wvtt") =>
        {
            Some(MediaType::Subtitles)
        }
        _ => None,
    }
}

fn extension_from_mime(mime_type: Option<&str>, subtitle: bool) -> Option<String> {
    if subtitle && mime_type.is_some_and(|value| value.contains("ttml")) {
        return Some("ttml".to_string());
    }
    mime_type.and_then(|value| value.split('/').nth(1).map(str::to_string))
}

fn track_roles(
    rep: roxmltree::Node<'_, '_>,
    adaptation: roxmltree::Node<'_, '_>,
    media: Option<MediaType>,
) -> (Option<RoleType>, Vec<RoleType>) {
    const SCHEME: &str = "urn:mpeg:dash:role:2011";
    let mut roles = Vec::new();
    for n in [rep, adaptation] {
        for tag in children(n, "Role") {
            if attr(tag, "schemeIdUri").is_some_and(|v| !v.is_empty() && v != SCHEME) {
                continue;
            }
            if let Some(value) = attr(tag, "value").map(str::trim)
                && value.chars().all(|c| c.is_ascii_alphabetic() || c == '-')
                && let Some(role) = RoleType::parse_enum_token(&value.replace('-', ""))
                && !roles.contains(&role)
            {
                roles.push(role);
            }
        }
        if media == Some(MediaType::Audio)
            && !roles.contains(&RoleType::Description)
            && children(n, "Accessibility").any(|a| {
                matches!(
                    (attr(a, "schemeIdUri"), attr(a, "value").map(str::trim)),
                    (Some("urn:tva:metadata:cs:AudioPurposeCS:2007"), Some("1"))
                        | (Some(SCHEME), Some("description"))
                )
            })
        {
            roles.push(RoleType::Description);
        }
    }
    let primary = [
        RoleType::ForcedSubtitle,
        RoleType::Subtitle,
        RoleType::Description,
    ]
    .into_iter()
    .find(|r| roles.contains(r))
    .or_else(|| roles.iter().copied().find(|r| *r != RoleType::Main))
    .or_else(|| roles.first().copied());
    (primary, roles)
}

fn resolution(representation: roxmltree::Node<'_, '_>) -> Option<String> {
    let width = attr(representation, "width")?;
    let height = attr(representation, "height")?;
    Some(format!("{width}x{height}"))
}

fn audio_channels(node: roxmltree::Node<'_, '_>) -> Option<String> {
    children(node, "AudioChannelConfiguration").find_map(|descriptor| {
        let value = attr(descriptor, "value")?.trim();
        let scheme = attr(descriptor, "schemeIdUri").unwrap_or_default().trim();
        let count = match scheme {
            ""
            | "urn:mpeg:dash:23003:3:audio_channel_configuration:2011"
            | "urn:dts:dash:audio_channel_configuration:2012"
            | "tag:dts.com,2014:dash:audio_channel_configuration:2012" => {
                value.parse::<u8>().ok()?
            }
            // ISO 23091-3 channel configuration indices are not counts.
            "urn:mpeg:mpegB:cicp:ChannelConfiguration" => {
                const CHANNELS: [u8; 21] = [
                    0, 1, 2, 3, 4, 5, 6, 8, 2, 3, 4, 7, 8, 24, 8, 12, 10, 12, 14, 12, 14,
                ];
                *CHANNELS.get(value.parse::<usize>().ok()?)?
            }
            // ETSI TS 102 366, table E.5. Some bits represent pairs.
            "urn:dolby:dash:audio_channel_configuration:2011"
            | "tag:dolby.com,2014:dash:audio_channel_configuration:2011" => {
                match u16::from_str_radix(value, 16).ok()? {
                    0x4000 => 1,
                    0xa000 => 2,
                    0xf800 => 5,
                    0xf801 => 6,
                    0xfa01 => 8,
                    _ => return None,
                }
            }
            _ => return None,
        };
        (count > 0).then(|| count.to_string())
    })
}

fn source_frame_rate(
    adaptation: roxmltree::Node<'_, '_>,
    representation: roxmltree::Node<'_, '_>,
) -> Result<Option<f64>> {
    let inherited = attr(adaptation, "frameRate");
    let own = attr(representation, "frameRate");
    // Preserve rational-rate precedence when a rounded fallback is present.
    let Some(value) = [inherited, own]
        .into_iter()
        .flatten()
        .find(|v| v.contains('/'))
        .or(own)
        .or(inherited)
    else {
        return Ok(None);
    };
    let (num, den) = value.split_once('/').unwrap_or((value, "1"));
    let num = parse_manifest_f64(num, "DASH frameRate numerator")?;
    let den = parse_manifest_f64(den, "DASH frameRate denominator")?;
    let rate = (num / den * 1000.0).round() / 1000.0;
    if num > 0. && den > 0. && rate.is_finite() && rate > 0. {
        Ok(Some(rate))
    } else {
        Err(Error::protocol("DASH frameRate is invalid"))
    }
}

fn replace_template(
    template: &str,
    representation_id: &str,
    bandwidth: &str,
    number: Option<i64>,
    time: Option<i64>,
) -> String {
    let mut value = template
        .replace("$RepresentationID$", representation_id)
        .replace("$Bandwidth$", bandwidth);
    if let Some(number) = number {
        value = value.replace("$Number$", &number.to_string());
        value = format_variable(value, "$Number%", number);
    }
    if let Some(time) = time {
        value = value.replace("$Time$", &time.to_string());
        value = format_variable(value, "$Time%", time);
    }
    if value.contains("$Bandwidth%")
        && let Ok(rate) = bandwidth.parse()
    {
        value = format_variable(value, "$Bandwidth%", rate);
    }
    value
}

fn format_variable(value: String, prefix: &str, number: i64) -> String {
    if !value.contains(prefix) {
        return value;
    }
    let mut input = value.as_str();
    let mut out = String::with_capacity(input.len());
    while let Some((before, rest)) = input.split_once(prefix) {
        out.push_str(before);
        let Some((spec, after)) = rest.split_once('$') else {
            out.push_str(prefix);
            out.push_str(rest);
            return out;
        };
        let Some((code, width)) = spec
            .as_bytes()
            .split_last()
            .and_then(|(code, width)| {
                Some((
                    *code,
                    std::str::from_utf8(width).ok()?.parse::<usize>().ok()?,
                ))
            })
            .filter(|(c, w)| *w <= 64 && matches!(c, b'd' | b'x' | b'X'))
        else {
            out.push_str(prefix);
            out.push_str(spec);
            out.push('$');
            input = after;
            continue;
        };
        out.push_str(&match code {
            b'x' => format!("{number:0width$x}"),
            b'X' => format!("{number:0width$X}"),
            _ => format!("{number:0width$}"),
        });
        input = after;
    }
    out.push_str(input);
    out
}

fn media_address(resource: &str, manifest: &str) -> bool {
    let resource = resource
        .split_once('#')
        .map_or(resource, |(url, _)| url)
        .trim();
    let path = resource.split_once('?').map_or(resource, |(path, _)| path);
    !path.is_empty()
        && !path.ends_with(['/', '\\'])
        && resource != manifest.split_once('#').map_or(manifest, |(url, _)| url)
}

fn extend_base_url(node: roxmltree::Node<'_, '_>, base_url: &str) -> String {
    match child_text(node, "BaseURL") {
        Some(value) => combine_url(base_url, &normalize_provider_base_url(&value)),
        None => base_url.to_string(),
    }
}

fn normalize_provider_base_url(value: &str) -> String {
    if value.contains("kkbox.com.tw/") {
        value.replace("//https:%2F%2F", "//")
    } else {
        value.to_string()
    }
}

fn parse_duration(value: &str, field: &str) -> Result<f64> {
    if !value.starts_with('P') {
        return Err(Error::protocol(format!("{field} duration is invalid")));
    }
    let mut number = String::new();
    let mut in_time = false;
    let mut total = 0.0;
    for ch in value.chars().skip(1) {
        if ch == 'T' {
            in_time = true;
            continue;
        }
        if ch.is_ascii_digit() || ch == '.' {
            number.push(ch);
            continue;
        }
        if number.is_empty() {
            return Err(Error::protocol(format!("{field} duration is invalid")));
        }
        let parsed = parse_f64(&number, field)?;
        number.clear();
        total += match (in_time, ch) {
            (false, 'D') => parsed * 86_400.0,
            (true, 'H') => parsed * 3_600.0,
            (true, 'M') => parsed * 60.0,
            (true, 'S') => parsed,
            _ => return Err(Error::protocol(format!("{field} duration is invalid"))),
        };
    }
    if !number.is_empty() {
        return Err(Error::protocol(format!("{field} duration is invalid")));
    }
    Ok(total)
}

fn parse_optional_i32(value: Option<&str>, field: &str, default: i32) -> Result<i32> {
    match value {
        Some(value) => parse_i32(value, field),
        None => Ok(default),
    }
}

fn parse_optional_i64(value: Option<&str>, field: &str, default: i64) -> Result<i64> {
    match value {
        Some(value) => parse_i64(value, field),
        None => Ok(default),
    }
}

fn parse_optional_i32_to_i64(value: Option<&str>, field: &str, default: i32) -> Result<i64> {
    let value = parse_optional_i32(value, field, default)?;
    Ok(i64::from(value))
}

fn parse_i32(value: &str, field: &str) -> Result<i32> {
    value
        .parse::<i32>()
        .map_err(|_| Error::protocol(format!("{field} is invalid")))
}

fn parse_i64(value: &str, field: &str) -> Result<i64> {
    value
        .parse::<i64>()
        .map_err(|_| Error::protocol(format!("{field} is invalid")))
}

fn parse_f64(value: &str, field: &str) -> Result<f64> {
    let parsed = value
        .parse::<f64>()
        .map_err(|_| Error::protocol(format!("{field} is invalid")))?;
    if parsed.is_finite() {
        Ok(parsed)
    } else {
        Err(Error::protocol(format!("{field} is invalid")))
    }
}

fn children<'a>(
    node: roxmltree::Node<'a, 'a>,
    name: &'static str,
) -> impl Iterator<Item = roxmltree::Node<'a, 'a>> {
    node.children()
        .filter(move |child| child.is_element() && child.tag_name().name() == name)
}

fn first_child<'a>(
    node: roxmltree::Node<'a, 'a>,
    name: &'static str,
) -> Option<roxmltree::Node<'a, 'a>> {
    children(node, name).next()
}

fn child_text(node: roxmltree::Node<'_, '_>, name: &'static str) -> Option<String> {
    children(node, name)
        .filter_map(|child| child.text())
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(str::to_string)
}

fn attr<'a>(node: roxmltree::Node<'a, 'a>, name: &str) -> Option<&'a str> {
    node.attributes()
        .find(|attribute| attribute.name() == name)
        .map(|attribute| attribute.value())
}

fn normalize_token(value: &str) -> String {
    value
        .chars()
        .filter(|ch| *ch != '-' && *ch != '_' && *ch != ' ')
        .flat_map(char::to_lowercase)
        .collect()
}
