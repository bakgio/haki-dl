//! HLS manifest parsing.

pub(crate) mod variables;

use crate::attribute::{hls_attribute, non_empty_hls_attribute};
use crate::config::LogLevel;
use crate::datetime::parse_manifest_timestamp;
use crate::error::{Error, Result};
use crate::http::DefaultHttpClient;
use crate::live::refresh_request;
use crate::manifest::{
    EncryptionInfo, EncryptionMethod, ExtractorType, KeySource, MediaPart, MediaSegment, MediaType,
    Playlist, Stream,
};
use crate::numeric::{parse_manifest_f64, refresh_interval_i32_value};
use crate::processor::{
    ContentProcessor, DefaultHlsContentProcessor, DefaultHlsKeyProcessor, DefaultUrlProcessor,
    KeyProcessor, ParserConfig, UrlProcessor, resolve_media_url,
};
use crate::source::SourceLoader;
use std::time::Duration;

const ALLOW_HLS_MULTI_EXT_MAP_WARNING: &str = "Multiple #EXT-X-MAP tags are now allowed for detection. However, this software may not handle them correctly. Please manually verify the content's integrity";

/// Parsed HLS manifest result.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HlsManifest {
    /// Streams exposed by the playlist.
    pub streams: Vec<Stream>,
    /// Whether the source was a master playlist.
    pub is_master: bool,
    /// Whether the workflow must force binary merge due unsupported encryption.
    pub requires_binary_merge: bool,
}

/// HLS parser with default URL and key processors.
pub struct HlsParser {
    source_loader: SourceLoader,
    url_processors: Vec<Box<dyn UrlProcessor>>,
    key_processors: Vec<Box<dyn KeyProcessor>>,
}

impl Default for HlsParser {
    fn default() -> Self {
        Self {
            source_loader: SourceLoader::new(),
            url_processors: vec![Box::<DefaultUrlProcessor>::default()],
            key_processors: vec![Box::<DefaultHlsKeyProcessor>::default()],
        }
    }
}

impl HlsParser {
    /// Creates a parser with default processors.
    pub fn new() -> Self {
        Self::default()
    }

    /// Uses an explicit source loader for selected media playlist requests.
    pub fn with_source_loader(mut self, source_loader: SourceLoader) -> Self {
        self.source_loader = source_loader;
        self
    }

    /// Uses one shared HTTP transport for media playlists and key requests.
    pub fn with_http(mut self, http: DefaultHttpClient) -> Self {
        self.source_loader = SourceLoader::new().with_http(http.clone());
        self.key_processors = vec![Box::new(DefaultHlsKeyProcessor::new(http))];
        self
    }

    /// Parses HLS text from a known URL after default manifest text processing.
    pub async fn parse(
        &self,
        raw_text: &str,
        url: &str,
        config: &ParserConfig,
    ) -> Result<HlsManifest> {
        self.parse_for_selection(raw_text.into(), url, config, false)
            .await
    }

    pub(crate) async fn parse_for_selection(
        &self,
        raw_text: std::borrow::Cow<'_, str>,
        url: &str,
        config: &ParserConfig,
        prefer_first_audio_format: bool,
    ) -> Result<HlsManifest> {
        let mut effective_config = config.clone();
        if effective_config.url.is_empty() {
            effective_config.url = url.to_string();
        }
        push_allow_hls_multi_ext_map_warning(&effective_config);
        let (text, variables, master) =
            prepare_text(raw_text, url, &effective_config, None).await?;
        if master {
            let streams = self
                .parse_master(&text, url, &effective_config, prefer_first_audio_format)
                .await?;
            config.diagnostics.master.set(url, variables)?;
            Ok(HlsManifest {
                streams,
                is_master: true,
                requires_binary_merge: false,
            })
        } else {
            // A standalone playlist is a primary stream, not an audio rendition.
            if effective_config.custom_hls_scope == crate::CustomHlsScope::Audio {
                effective_config.custom_method = None;
                effective_config.custom_key = None;
                effective_config.custom_iv = None;
            }
            config.diagnostics.master.set(url, Default::default())?;
            let playlist = self
                .parse_media_playlist(&text, url, &effective_config)
                .await?;
            let extension = if playlist.media_init.is_some() {
                "mp4"
            } else {
                "ts"
            };
            let requires_binary_merge = playlist_has_unknown_encryption(&playlist);
            Ok(HlsManifest {
                streams: vec![Stream {
                    url: url.to_string(),
                    extension: Some(extension.to_string()),
                    playlist: Some(playlist),
                    ..Stream::default()
                }],
                is_master: false,
                requires_binary_merge,
            })
        }
    }

    /// Fetches missing media playlists for selected streams.
    pub async fn fetch_playlists(
        &self,
        streams: &mut [Stream],
        config: &mut ParserConfig,
    ) -> Result<bool> {
        self.fetch_playlists_inner(streams, config, false, None)
            .await
    }

    async fn fetch_playlists_inner(
        &self,
        streams: &mut [Stream],
        config: &mut ParserConfig,
        force_refresh: bool,
        limit: Option<Duration>,
    ) -> Result<bool> {
        let mut requires_binary_merge = false;
        let mut refreshed = false;
        let mut index = 0;
        while index < streams.len() {
            let stream = &mut streams[index];
            index += 1;
            if !force_refresh && !refreshed && stream.playlist.is_some() {
                continue;
            }
            let master_url = config.url.clone();
            let mut child = config.clone();
            let loaded = match refresh_request(
                limit,
                self.source_loader.load_source(&stream.url, &mut child),
            )
            .await?
            {
                Ok(loaded) => loaded,
                Err(error) if !refreshed && should_refresh_from_master(&master_url, stream) => {
                    config.push_diagnostic(
                        LogLevel::Warn,
                        "Can not load m3u8. Try refreshing url from master url...",
                    );
                    if !self
                        .refresh_urls_from_master(streams, &master_url, config, limit)
                        .await?
                    {
                        return Err(error);
                    }
                    // Even an earlier, reachable sibling may have rotated or
                    // imported old master variables. Restart once as a set.
                    refreshed = true;
                    requires_binary_merge = false;
                    index = 0;
                    continue;
                }
                Err(error) => return Err(error),
            };
            push_allow_hls_multi_ext_map_warning(config);
            let apply = match config.custom_hls_scope {
                crate::CustomHlsScope::All => true,
                crate::CustomHlsScope::Audio => {
                    stream.media_type == Some(MediaType::Audio) || audio_only_variant(stream)
                }
                crate::CustomHlsScope::Video => {
                    matches!(stream.media_type, None | Some(MediaType::Video))
                        && !audio_only_variant(stream)
                }
            };
            let parent = config.diagnostics.master.get(&config.url)?;
            let (media, _, _) =
                prepare_text(loaded.text.into(), &loaded.final_url, &child, Some(parent)).await?;
            let mut scoped;
            let effective = if apply {
                &child
            } else {
                scoped = child.clone();
                scoped.custom_method = None;
                scoped.custom_key = None;
                scoped.custom_iv = None;
                &scoped
            };
            let playlist = self
                .parse_media_playlist(&media, &loaded.final_url, effective)
                .await?;
            requires_binary_merge |= playlist_has_unknown_encryption(&playlist);
            if stream.media_type == Some(MediaType::Subtitles) {
                if playlist_contains_extension(&playlist, ".ttml") {
                    stream.extension = Some("ttml".to_string());
                } else if playlist_contains_extension(&playlist, ".vtt")
                    || playlist_contains_extension(&playlist, ".webvtt")
                {
                    stream.extension = Some("vtt".to_string());
                }
            } else {
                stream.extension = Some(if playlist.media_init.is_some() {
                    "m4s".to_string()
                } else {
                    "ts".to_string()
                });
            }
            match &mut stream.playlist {
                Some(existing) if existing.media_init.is_some() => {
                    existing.media_init = playlist.media_init;
                    existing.sections = playlist.sections;
                    existing.media_parts = playlist.media_parts;
                    existing.is_live = playlist.is_live;
                    existing.refresh_interval_ms = playlist.refresh_interval_ms;
                    existing.target_duration = playlist.target_duration;
                }
                _ => stream.playlist = Some(playlist),
            }
        }
        Ok(requires_binary_merge)
    }

    /// Refreshes selected playlists.
    pub async fn refresh_playlists(
        &self,
        streams: &mut [Stream],
        config: &mut ParserConfig,
    ) -> Result<bool> {
        self.fetch_playlists_inner(streams, config, true, None)
            .await
    }

    pub(crate) async fn refresh_live_playlists(
        &self,
        streams: &mut [Stream],
        config: &mut ParserConfig,
        limit: Duration,
    ) -> Result<bool> {
        self.fetch_playlists_inner(streams, config, true, Some(limit))
            .await
    }

    async fn parse_master(
        &self,
        text: &str,
        url: &str,
        config: &ParserConfig,
        prefer_first_audio_format: bool,
    ) -> Result<Vec<Stream>> {
        let mut streams = Vec::new();
        let mut audio_formats = std::collections::BTreeMap::new();
        let mut pending_variant: Option<Stream> = None;
        for (index, line) in text.lines().filter(|line| !line.is_empty()).enumerate() {
            if index % 512 == 511 {
                tokio::task::yield_now().await;
            }
            if let Some(value) = line.strip_prefix("#EXT-X-STREAM-INF:") {
                let average_bandwidth = hls_attribute(value, "AVERAGE-BANDWIDTH")?;
                let bandwidth_value = if average_bandwidth.as_deref().is_none_or(str::is_empty) {
                    hls_attribute(value, "BANDWIDTH")?
                } else {
                    average_bandwidth
                };
                let bandwidth = Some(parse_hls_int_as_i64(
                    bandwidth_value.as_deref(),
                    "HLS bandwidth",
                )?);
                let audio_id = non_empty_hls_attribute(value, "AUDIO")?;
                let codecs = hls_attribute(value, "CODECS")?;
                let frame_rate = match hls_attribute(value, "FRAME-RATE")? {
                    Some(value) if !value.is_empty() => {
                        Some(parse_manifest_f64(&value, "HLS frame rate")?)
                    }
                    _ => None,
                };
                pending_variant = Some(Stream {
                    original_url: config.original_url.clone(),
                    bandwidth,
                    codecs,
                    resolution: hls_attribute(value, "RESOLUTION")?,
                    frame_rate,
                    audio_id,
                    video_id: non_empty_hls_attribute(value, "VIDEO")?,
                    subtitle_id: non_empty_hls_attribute(value, "SUBTITLES")?,
                    video_range: non_empty_hls_attribute(value, "VIDEO-RANGE")?,
                    ..Stream::default()
                });
            } else if let Some(value) = line.strip_prefix("#EXT-X-MEDIA:") {
                if let Some(stream) = self.parse_media_rendition(value, url, config)? {
                    streams.push(stream);
                }
            } else if line.starts_with('#') {
                continue;
            } else if let Some(mut stream) = pending_variant.take() {
                stream.url = self.process_url(line, url, config)?;
                if stream.audio_id.is_some()
                    && let Some(codecs) = stream.codecs.take()
                {
                    // For identical video bytes, a larger combined bitrate can
                    // simply mean a different audio format. Keep the source's
                    // first format for automatic selection, ranking links within it.
                    if prefer_first_audio_format && let Some(format) = single_audio_codec(&codecs) {
                        let first = audio_formats
                            .entry(stream.url.clone())
                            .or_insert_with(|| format.to_owned());
                        if !first.eq_ignore_ascii_case(format) {
                            continue;
                        }
                    }
                    stream.codecs = Some(video_codecs(codecs));
                }
                stream.id = stream.url.clone();
                streams.push(stream);
            }
        }
        Ok(deduplicate_master_streams(streams))
    }

    fn parse_media_rendition(
        &self,
        value: &str,
        url: &str,
        config: &ParserConfig,
    ) -> Result<Option<Stream>> {
        let media_type_value = hls_attribute(value, "TYPE")?
            .ok_or_else(|| Error::protocol("HLS media rendition requires TYPE"))?;
        let media_type = match media_type_value.replace('-', "_").as_str() {
            "AUDIO" => Some(MediaType::Audio),
            "VIDEO" => Some(MediaType::Video),
            "SUBTITLES" => Some(MediaType::Subtitles),
            "CLOSED_CAPTIONS" => return Ok(None),
            _ => None,
        };
        let Some(uri) = non_empty_hls_attribute(value, "URI")? else {
            return Ok(None);
        };
        let stream_url = self.process_url(&uri, url, config)?;
        // Use explicit rendition metadata only. The variant's aggregate
        // bandwidth does not describe an individual rendition.
        let (codecs, bandwidth) = if matches!(media_type, Some(MediaType::Audio | MediaType::Video))
        {
            let codecs = non_empty_hls_attribute(value, "CODECS")?
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let codecs = if media_type == Some(MediaType::Video) {
                codecs.map(video_codecs)
            } else {
                codecs
            };
            let bandwidth = non_empty_hls_attribute(value, "BANDWIDTH")?
                .and_then(|s| s.trim().parse::<i64>().ok())
                .filter(|&v| v > 0);
            (codecs, bandwidth)
        } else {
            (None, None)
        };
        let characteristics =
            non_empty_hls_attribute(value, "CHARACTERISTICS")?.and_then(|value| {
                value
                    .split(',')
                    .next_back()
                    .and_then(|item| item.split('.').next_back())
                    .map(str::to_string)
            });
        Ok(Some(Stream {
            id: stream_url.clone(),
            media_type,
            codecs,
            bandwidth,
            group_id: hls_attribute(value, "GROUP-ID")?,
            language: non_empty_hls_attribute(value, "LANGUAGE")?,
            name: non_empty_hls_attribute(value, "NAME")?,
            default: None,
            forced: None,
            channels: non_empty_hls_attribute(value, "CHANNELS")?,
            characteristics,
            url: stream_url,
            original_url: config.original_url.clone(),
            ..Stream::default()
        }))
    }

    async fn parse_media_playlist(
        &self,
        text: &str,
        url: &str,
        config: &ParserConfig,
    ) -> Result<Playlist> {
        let vod = text
            .lines()
            .any(|line| matches!(line.trim(), "#EXT-X-ENDLIST" | "#EXT-X-PLAYLIST-TYPE:VOD"));
        let allow_multi_map = vod
            || config
                .custom_parser_args
                .get("AllowHlsMultiExtMap")
                .is_some_and(|value| value == "true");
        let mut playlist = Playlist {
            url: url.to_string(),
            ..Playlist::default()
        };
        let mut parts: Vec<MediaPart> = Vec::new();
        let mut section_id = 0usize;
        let mut current_init = None;
        let mut current_segments: Vec<MediaSegment> = Vec::new();
        let mut segment_count = 0usize;
        let mut pending_segment = MediaSegment::default();
        let mut expect_segment = false;
        let mut is_endlist = false;
        let mut segment_index = 0_i64;
        let mut current_encryption = initial_encryption(config);
        let mut last_key_line = String::new();
        let mut previous_range: Option<(String, i64)> = None;
        let mut pending_range = None;
        let mut provider_ad_removed = false;
        let mut inside_provider_ad = false;

        for (index, line) in text.lines().filter(|line| !line.is_empty()).enumerate() {
            if index % 512 == 511 {
                tokio::task::yield_now().await;
            }
            if let Some(value) = line.strip_prefix("#EXT-X-BYTERANGE:") {
                pending_range = Some(value);
                expect_segment = true;
            } else if let Some(value) = line.strip_prefix("#EXT-X-PLAYLIST-TYPE:") {
                is_endlist = value.trim().ends_with("VOD");
            } else if line.starts_with("#UPLYNK-SEGMENT") {
                if line.contains(",ad") {
                    inside_provider_ad = true;
                } else if line.contains(",segment") {
                    inside_provider_ad = false;
                }
                continue;
            }
            if inside_provider_ad {
                continue;
            }
            if let Some(value) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
                playlist.target_duration = segment_duration(value).filter(|v| *v > 0.0);
            } else if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                segment_index = parse_i64(value.trim(), "HLS media sequence")?;
            } else if let Some(value) = line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
                let value = value.trim();
                if parse_manifest_timestamp(value).is_none() {
                    return Err(Error::protocol("invalid HLS program date time"));
                }
                pending_segment.program_date_time = Some(value.to_string());
            } else if let Some(value) = line.strip_prefix("#EXT-X-DISCONTINUITY-SEQUENCE:") {
                section_id = value
                    .trim()
                    .parse()
                    .map_err(|_| Error::protocol("invalid HLS discontinuity sequence"))?;
            } else if line == "#EXT-X-DISCONTINUITY" {
                // An ad-only discontinuity is folded back into its preceding
                // section. Restore the map as well as the segment list.
                if provider_ad_removed && current_segments.is_empty() {
                    provider_ad_removed = false;
                    if let Some(part) = parts.pop() {
                        current_segments = part.media_segments;
                        if let Some(section) = current_segments
                            .first()
                            .and_then(|first| playlist.sections.get(&first.index))
                        {
                            section_id = section.id;
                            current_init.clone_from(&section.init);
                        }
                        continue;
                    }
                }
                section_id = section_id.saturating_add(1);
                if !current_segments.is_empty() {
                    parts.push(MediaPart {
                        media_segments: current_segments,
                    });
                    current_segments = Vec::new();
                }
            } else if line.starts_with("#EXT-X-KEY:") {
                if line != last_key_line {
                    current_encryption = self.parse_key(line, url, text, config).await?;
                }
                last_key_line = line.to_string();
            } else if let Some(value) = line.strip_prefix("#EXTINF:") {
                pending_segment.duration =
                    segment_duration(value.split(',').next().unwrap_or_default()).unwrap_or(-1.0);
                pending_segment.index = segment_index;
                apply_encryption(&mut pending_segment, &current_encryption, segment_index);
                expect_segment = true;
                segment_index = segment_index
                    .checked_add(1)
                    .ok_or_else(|| Error::protocol("HLS sequence overflow"))?;
            } else if line.starts_with("#EXT-X-ENDLIST") {
                if !current_segments.is_empty() {
                    parts.push(MediaPart {
                        media_segments: current_segments,
                    });
                    current_segments = Vec::new();
                }
                is_endlist = true;
            } else if let Some(value) = line.strip_prefix("#EXT-X-MAP:") {
                let init =
                    self.parse_map(value, url, config, &current_encryption, segment_index)?;
                if current_init.as_ref() != Some(&init) {
                    if !current_segments.is_empty() {
                        parts.push(MediaPart {
                            media_segments: std::mem::take(&mut current_segments),
                        });
                    }
                    if current_init.is_some() && !provider_ad_removed && !allow_multi_map {
                        is_endlist = true;
                        break;
                    }
                    playlist.media_init = Some(init.clone());
                }
                current_init = Some(init);
            } else if line.starts_with('#') {
                continue;
            } else if expect_segment {
                let segment_url = self.process_url(line, url, config)?;
                // Only the preceding media range on this object can supply
                // an implicit offset. An intervening map is a separate resource.
                previous_range = if let Some(value) = pending_range.take() {
                    let offset = previous_range
                        .as_ref()
                        .filter(|(previous, _)| previous == &segment_url)
                        .map(|(_, end)| *end);
                    let (length, start) = parse_byte_range(value, offset)?;
                    pending_segment.start_range = Some(start);
                    pending_segment.expected_length = Some(length);
                    Some((segment_url.clone(), start + length))
                } else {
                    None
                };
                pending_segment.url = segment_url;
                if is_provider_ad_segment(&pending_segment.url) {
                    segment_index = segment_index.saturating_sub(1);
                    provider_ad_removed = true;
                    pending_segment = MediaSegment::default();
                    expect_segment = false;
                    continue;
                }
                if current_segments.is_empty() {
                    playlist.sections.insert(
                        pending_segment.index,
                        crate::manifest::MediaSection {
                            id: section_id,
                            init: current_init.clone(),
                            ..Default::default()
                        },
                    );
                }
                provider_ad_removed = false;
                segment_count += 1;
                if segment_count > crate::ResourceLimits::default().max_segments_per_stream {
                    return Err(Error::protocol("HLS playlist exceeds the segment limit"));
                }
                current_segments.push(pending_segment);
                pending_segment = MediaSegment::default();
                expect_segment = false;
            }
        }
        if !current_segments.is_empty() || !is_endlist {
            parts.push(MediaPart {
                media_segments: current_segments,
            });
        }
        let segments = || parts.iter().flat_map(|p| &p.media_segments);
        if segments().any(|s| s.duration < 0.0) {
            let estimate = playlist
                .target_duration
                .or_else(|| segments().map(|s| s.duration).find(|d| *d > 0.0))
                .ok_or_else(|| {
                    Error::protocol("invalid HLS segment duration and no valid fallback")
                })?;
            for s in parts
                .iter_mut()
                .flat_map(|p| &mut p.media_segments)
                .filter(|s| s.duration < 0.0)
            {
                s.duration = estimate;
            }
            config.push_diagnostic(
                LogLevel::Warn,
                "Invalid HLS segment durations were estimated from the playlist. Recording duration may be approximate.",
            );
        }
        playlist.media_parts = parts;
        playlist.select_initialization();
        playlist.is_live = !is_endlist;
        if playlist.is_live {
            playlist.refresh_interval_ms =
                refresh_interval_i32_value(playlist.target_duration.unwrap_or(5.0) * 2.0 * 1000.0);
        }
        Ok(playlist)
    }

    fn parse_map(
        &self,
        value: &str,
        url: &str,
        config: &ParserConfig,
        current_encryption: &EncryptionInfo,
        segment_index: i64,
    ) -> Result<MediaSegment> {
        let uri = hls_attribute(value, "URI")?
            .ok_or_else(|| Error::protocol("#EXT-X-MAP requires URI"))?;
        let mut segment = MediaSegment {
            index: -1,
            url: self.process_url(&uri, url, config)?,
            ..MediaSegment::default()
        };
        if let Some(range) = hls_attribute(value, "BYTERANGE")? {
            let (length, start) = parse_byte_range(&range, Some(0))?;
            segment.expected_length = Some(length);
            segment.start_range = Some(start);
        }
        apply_encryption(&mut segment, current_encryption, segment_index);
        Ok(segment)
    }

    async fn parse_key(
        &self,
        line: &str,
        url: &str,
        text: &str,
        config: &ParserConfig,
    ) -> Result<EncryptionInfo> {
        for processor in &self.key_processors {
            if processor.can_process(ExtractorType::Hls, line, url, text, config) {
                return processor.process(line, url, text, config).await;
            }
        }
        Err(Error::protocol(
            "no HLS key processor accepted the key line",
        ))
    }

    fn process_url(&self, value: &str, url: &str, config: &ParserConfig) -> Result<String> {
        let processors = self
            .url_processors
            .iter()
            .map(|processor| processor.as_ref())
            .collect::<Vec<_>>();
        resolve_media_url(ExtractorType::Hls, value, url, config, &processors)
    }

    async fn refresh_urls_from_master(
        &self,
        streams: &mut [Stream],
        master_url: &str,
        config: &mut ParserConfig,
        limit: Option<Duration>,
    ) -> Result<bool> {
        if master_url.is_empty() {
            return Ok(false);
        }
        let mut master_config = config.clone();
        let loaded = match refresh_request(
            limit,
            self.source_loader
                .load_source(master_url, &mut master_config),
        )
        .await?
        {
            Err(first) if !config.original_url.is_empty() && master_url != config.original_url => {
                refresh_request(
                    limit,
                    self.source_loader
                        .load_source(&config.original_url, &mut master_config),
                )
                .await?
                .map_err(|_| first)?
            }
            other => other?,
        };
        let (text, vars, _) =
            prepare_text(loaded.text.into(), &loaded.final_url, &master_config, None).await?;
        let refreshed = self
            .parse_master(&text, &loaded.final_url, &master_config, false)
            .await?;
        let mut replacements = Vec::with_capacity(streams.len());
        let mut used = std::collections::BTreeSet::new();
        for stream in streams.iter() {
            let Some(replacement) = refreshed_rendition(stream, &refreshed) else {
                return Ok(false);
            };
            if !used.insert(&replacement.url) {
                return Ok(false);
            }
            replacements.push(&replacement.url);
        }
        config.diagnostics.master.set(&loaded.final_url, vars)?;
        config.url = loaded.final_url;
        for (stream, url) in streams.iter_mut().zip(replacements) {
            stream.url.clone_from(url);
        }
        config.push_diagnostic(LogLevel::Debug, "Refreshed HLS rendition URLs");
        Ok(true)
    }
}

fn push_allow_hls_multi_ext_map_warning(config: &ParserConfig) {
    if config
        .custom_parser_args
        .get("AllowHlsMultiExtMap")
        .is_some_and(|value| value == "true")
    {
        config.push_diagnostic(LogLevel::Warn, ALLOW_HLS_MULTI_EXT_MAP_WARNING);
    }
}

async fn prepare_text(
    raw: std::borrow::Cow<'_, str>,
    url: &str,
    config: &ParserConfig,
    parent: Option<std::sync::Arc<variables::Variables>>,
) -> Result<(String, variables::Variables, bool)> {
    fn prepare(
        raw: std::borrow::Cow<'_, str>,
        url: &str,
        config: &ParserConfig,
        parent: Option<&variables::Variables>,
    ) -> Result<(String, variables::Variables, bool)> {
        let text = if parent.is_some() {
            raw.into_owned()
        } else {
            preprocess_hls_text(&raw, config)?
        };
        let master = is_master_playlist(&text);
        if parent.is_some() && (!text.starts_with("#EXTM3U") || master) {
            return Err(Error::protocol(
                "expected an HLS media playlist for selected stream",
            ));
        }
        if !text.starts_with("#EXTM3U") {
            return Err(Error::protocol("HLS input must start with #EXTM3U"));
        }
        let (text, variables) = variables::expand(text, url, parent)?;
        Ok((text, variables, master))
    }

    // Avoid a task round trip for short live updates. Large playlists share
    // the same bounded blocking pool as DASH and Smooth Streaming.
    if raw.len() < 64 * 1024 {
        return prepare(raw, url, config, parent.as_deref());
    }
    let raw = raw.into_owned();
    let config = config.clone();
    let url = url.to_owned();
    crate::hardening::parse_manifest(move || prepare(raw.into(), &url, &config, parent.as_deref()))
        .await
}

fn preprocess_hls_text(raw_text: &str, config: &ParserConfig) -> Result<String> {
    let trimmed = raw_text.trim().trim_start_matches('\u{feff}').trim_start();
    if !trimmed.starts_with("#EXTM3U") {
        return Ok(trimmed.to_string());
    }
    let processor = DefaultHlsContentProcessor;
    if processor.can_process(ExtractorType::Hls, trimmed, config) {
        processor.process(trimmed, config)
    } else {
        Ok(trimmed.to_string())
    }
}

fn should_refresh_from_master(master_url: &str, stream: &Stream) -> bool {
    !master_url.is_empty() && master_url != stream.url
}

fn refreshed_rendition<'a>(stream: &Stream, refreshed: &'a [Stream]) -> Option<&'a Stream> {
    let candidates = refreshed
        .iter()
        .filter(|c| stream_refresh_identity_matches(stream, c));
    let mut exact = candidates
        .clone()
        .filter(|c| c.bandwidth == stream.bandwidth);
    if let Some(first) = exact.next() {
        // Only a stable URL can resolve an ambiguous exact match.
        return if first.url == stream.url || exact.clone().next().is_none() {
            Some(first)
        } else {
            exact.find(|c| c.url == stream.url)
        };
    }

    // Same displayed kbps, with at most 0.1% drift even for audio.
    let old = stream.bandwidth.filter(|n| *n > 0)?;
    let mut close = candidates.filter(|c| {
        c.bandwidth.is_some_and(|new| {
            new > 0
                && old / 1000 == new / 1000
                && old.abs_diff(new) <= old.min(new).unsigned_abs() / 1000
        })
    });
    let first = close.next()?;
    close.next().is_none().then_some(first)
}

fn stream_refresh_identity_matches(left: &Stream, right: &Stream) -> bool {
    left.media_type == right.media_type
        && left.group_id == right.group_id
        && left.audio_id == right.audio_id
        && left.video_id == right.video_id
        && left.subtitle_id == right.subtitle_id
        && left.characteristics == right.characteristics
        && left.language == right.language
        && left.name == right.name
        && left.codecs == right.codecs
        && left.resolution == right.resolution
        && left.frame_rate == right.frame_rate
        && left.channels == right.channels
        && left.video_range == right.video_range
}

fn is_master_playlist(text: &str) -> bool {
    text.lines()
        .any(|line| line.trim_start().starts_with("#EXT-X-STREAM-INF:"))
}

// CODECS has no presentation order. Keep multiple video formats and avoid
// guessing when none of the identifiers are recognized as video.
fn video_codecs(codecs: String) -> String {
    const VIDEO: &[&str] = &[
        "avc1", "avc3", "hvc1", "hev1", "dvh1", "dvhe", "dva1", "dvav", "av01", "vp8", "vp08",
        "vp9", "vp09", "vvc1", "vvi1", "mp4v",
    ];
    let video = codecs
        .split(',')
        .map(str::trim)
        .filter(|codec| {
            let id = codec.split('.').next().unwrap_or_default();
            VIDEO.iter().any(|v| v.eq_ignore_ascii_case(id))
        })
        .collect::<Vec<_>>();
    if video.is_empty() {
        codecs
    } else {
        video.join(",")
    }
}

fn is_audio_codec(codec: &str) -> bool {
    const AUDIO: &[&str] = &[
        "mp4a", "ac-3", "ec-3", "ec+3", "alac", "flac", "opus", "mp3", "dtsc", "dtse", "dtsh",
        "dtsl", "mha1", "mha2", "mhm1", "mhm2",
    ];
    let id = codec.trim().split('.').next().unwrap_or_default();
    AUDIO.iter().any(|audio| audio.eq_ignore_ascii_case(id))
}

fn single_audio_codec(codecs: &str) -> Option<&str> {
    let mut audio = codecs
        .split(',')
        .map(str::trim)
        .filter(|c| is_audio_codec(c));
    let first = audio.next()?;
    audio.next().is_none().then_some(first)
}

// Infer the scope only for unambiguous, standalone audio variants.
// Mixed or unspecified codec lists retain the primary video scope.
fn audio_only_variant(stream: &Stream) -> bool {
    stream.media_type.is_none()
        && stream.resolution.is_none()
        && stream.frame_rate.is_none()
        && stream.video_range.is_none()
        && stream.video_id.is_none()
        && stream.audio_id.is_none()
        && stream
            .codecs
            .as_deref()
            .is_some_and(|codecs| codecs.split(',').all(is_audio_codec))
}

fn deduplicate_master_streams(streams: Vec<Stream>) -> Vec<Stream> {
    let mut seen = std::collections::BTreeSet::new();
    streams
        .into_iter()
        .filter(|stream| {
            // A shared video playlist can advertise several combinations of
            // renditions. Keep the first declaration for each set of links.
            let variant = stream.media_type.is_none().then(|| {
                (
                    stream.audio_id.clone(),
                    stream.video_id.clone(),
                    stream.subtitle_id.clone(),
                )
            });
            seen.insert((stream.url.clone(), variant))
        })
        .collect()
}

fn initial_encryption(config: &ParserConfig) -> EncryptionInfo {
    let mut info = EncryptionInfo::default();
    if let Some(method) = config.custom_method {
        info.method = method;
    }
    if let Some(key) = &config.custom_key
        && !key.is_empty()
    {
        info.key = Some(key.clone());
        info.source = KeySource::Custom;
    }
    if let Some(iv) = &config.custom_iv
        && !iv.is_empty()
    {
        info.iv = Some(iv.clone());
    }
    info
}

fn apply_encryption(segment: &mut MediaSegment, current: &EncryptionInfo, segment_index: i64) {
    if current.method == EncryptionMethod::None {
        return;
    }
    segment.encryption = current.clone();
    if segment.encryption.iv.is_none() {
        segment.encryption.iv = Some(default_iv(segment_index));
    }
}

fn default_iv(segment_index: i64) -> Vec<u8> {
    let value = if segment_index >= 0 {
        segment_index as u128
    } else {
        u128::from(segment_index as u64)
    };
    value.to_be_bytes().to_vec()
}

fn segment_duration(value: &str) -> Option<f64> {
    parse_manifest_f64(value, "HLS duration")
        .ok()
        .filter(|v| (0.0..=i64::MAX as f64 / 10_000_000.0).contains(v))
}

fn parse_i64(value: &str, field: &str) -> Result<i64> {
    value
        .parse::<i64>()
        .map_err(|_| Error::protocol(format!("{field} is invalid")))
}

fn parse_byte_range(value: &str, fallback_start: Option<i64>) -> Result<(i64, i64)> {
    let (length, start) = match value.split_once('@') {
        Some((length, start)) => (length.trim(), Some(start.trim())),
        None => (value.trim(), None),
    };
    let length = length
        .parse::<i64>()
        .map_err(|_| Error::protocol("byte range length is invalid"))?;
    let start = match start {
        Some(start) => start
            .parse::<i64>()
            .map_err(|_| Error::protocol("byte range start is invalid"))?,
        None => fallback_start.ok_or_else(|| Error::protocol("byte range start is missing"))?,
    };
    if length <= 0 || start < 0 || start.checked_add(length).is_none() {
        return Err(Error::protocol("invalid HLS byte range"));
    }
    Ok((length, start))
}

fn parse_hls_int_as_i64(value: Option<&str>, label: &str) -> Result<i64> {
    let parsed = match value {
        Some(value) => value
            .trim()
            .parse::<i32>()
            .map_err(|_| Error::protocol(format!("{label} is invalid")))?,
        None => 0,
    };
    Ok(i64::from(parsed))
}

fn playlist_has_unknown_encryption(playlist: &Playlist) -> bool {
    playlist
        .media_init
        .as_ref()
        .is_some_and(|segment| segment.encryption.method == EncryptionMethod::Unknown)
        || playlist.media_parts.iter().any(|part| {
            part.media_segments
                .iter()
                .any(|segment| segment.encryption.method == EncryptionMethod::Unknown)
        })
}

fn playlist_contains_extension(playlist: &Playlist, extension: &str) -> bool {
    playlist.media_parts.iter().any(|part| {
        part.media_segments
            .iter()
            .any(|segment| segment.url.contains(extension))
    })
}

fn is_provider_ad_segment(url: &str) -> bool {
    (url.contains("ccode=") && url.contains("/ad/") && url.contains("duration="))
        || (url.contains("ccode=0902") && url.contains("duration="))
}
