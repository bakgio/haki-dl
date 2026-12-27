//! Session state models.

mod cleanup;
mod delivery;
mod direct;
mod key_resolution;
mod output;
mod refresh;
use output::{cleanup_mux_inputs, finalize_mux_output_path, install_processed_file};

use key_resolution::{
    preferred_decrypt_kid, select_supplied_decrypt_key, stream_encryption_segments,
};

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use time::OffsetDateTime;
use tokio::io::AsyncReadExt;
use tokio::process::{Child as TokioChild, Command};

use crate::api::{DownloadRequest, ProgressCallback};
use crate::cancellation::CancellationToken;
use crate::config::{
    CustomRange, DecryptionEngine, DownloadOptions, LogLevel, MuxAfterDoneOptions, MuxerKind,
    SubtitleFormat,
};
use crate::dash::DashParser;
use crate::datetime::{current_local_iso_timestamp, parse_manifest_timestamp_millis};
use crate::decrypt::{
    SelectedKey, decrypt_hls_segment_file, read_mp4_protection_info, redact_secrets,
};
use crate::download::{
    DownloadEventEmitter, DownloadHooks, DownloadScheduler, SegmentCompletedHook,
    StreamCompletedHook, StreamDownloadResult, planned_output_path,
};
use crate::error::{Error, Result};
use crate::event::ProgressEvent;
use crate::hls::HlsParser;
use crate::http::{
    DefaultHttpClient, LIVE_REFRESH_RETRY_ATTEMPTS, LIVE_REFRESH_RETRY_DELAY,
    SOURCE_RETRY_ATTEMPTS, SOURCE_RETRY_DELAY, SOURCE_RETRY_DELAY_INCREMENT, apply_request_headers,
    sleep_for_retry,
};
use crate::live::{
    HttpLiveTsState, LiveStreamState, add_recorded_duration, compute_live_wait_seconds,
    filter_recording, live_option_effects, plan_live_pipe_mux, sync_live_startup_windows,
    update_http_live_ts_state,
};
use crate::manifest::{
    EncryptionMethod, ExtractorType, Manifest, MediaSegment, MediaType, Stream, StreamSelector,
};
use crate::media_info::{media_info_console_label, probe_ffmpeg_media_infos};
use crate::mss::MssParser;
use crate::mux::{
    FfmpegMergeMetadata, FfmpegMergeRequest, MediaInfo, MergeOutputFormat, Mp4forgeSupportMatrix,
    MuxCommandPlan, MuxFormat, OutputArtifact, OutputFile, combine_files,
    mp4forge_support_for_stream, mux_extension, output_files_with_imports, plan_mkvmerge_mux,
    plan_timed_ffmpeg_mux, validate_mp4forge_mux_after_done,
};
use crate::observability::{
    DEFAULT_UPDATE_CHECK_URL, LogFilePlan, LogPlanConfig, UpdateCheckHttpClient, append_log_file,
    check_update_with_client, initialize_log_file, should_log, streams_metadata_json,
};
use crate::processor::ParserConfig;
use crate::progress::AggregateProgress;
use crate::selection::{
    apply_custom_range, auto_select_for_extractor, clean_ad_segments, filter_drop,
    format_save_pattern, handle_file_collision, handle_file_collision_with_reserved,
    interactive_default_streams, order_streams, save_name_from_input, subtitle_only_streams,
    valid_file_name,
};
use crate::source::{
    HTTP_LIVE_TS_MARKER, LoadedSource, LoadedSourceKind, SourceLoader, write_raw_files,
};
use crate::stream_label::{stream_full_label, stream_short_label};
use crate::subtitle::{
    WebVttSubtitle, check_stpp_init, check_wvtt_init, extract_stpp_from_files,
    extract_ttml_from_files, extract_wvtt_from_files_with_console_lines, format_subtitle,
    parse_webvtt_bytes, write_image_pngs,
};

/// High-level session state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SessionState {
    /// Session was created but has not started.
    #[default]
    Planned,
    /// Session is running.
    Running,
    /// Session completed successfully.
    Finished,
    /// Session failed.
    Failed,
    /// Session was cancelled.
    Cancelled,
}

/// A planned download session.
#[derive(Debug)]
pub struct DownloadSession {
    request: DownloadRequest,
    state: tokio::sync::watch::Sender<SessionState>,
}
impl Clone for DownloadSession {
    fn clone(&self) -> Self {
        Self::new(self.request.clone())
    }
}

#[derive(Clone)]
struct WorkDirectories {
    temp_root: PathBuf,
    save_dir: PathBuf,
}

struct ExternalDecryptCommand {
    arguments: Vec<String>,
    working_directory: Option<PathBuf>,
}

const KEEP_IMAGE_SEGMENTS_ENV: &str = "HAKI_DL_KEEP_IMAGE_SEGMENTS";
const LIVE_PIPE_OPTIONS_ENV: &str = "HAKI_DL_LIVE_PIPE_OPTIONS";
const LIVE_PIPE_TMP_DIR_ENV: &str = "HAKI_DL_LIVE_PIPE_TMP_DIR";

#[derive(Clone, Debug, Eq, PartialEq)]
struct LivePipeEnvironment {
    custom_destination: Option<String>,
    pipe_dir: PathBuf,
}

fn live_pipe_environment() -> LivePipeEnvironment {
    live_pipe_environment_from(|name| env::var_os(name), env::temp_dir())
}

fn live_pipe_environment_from(
    mut lookup: impl FnMut(&str) -> Option<OsString>,
    default_pipe_dir: PathBuf,
) -> LivePipeEnvironment {
    let custom_destination = lookup(LIVE_PIPE_OPTIONS_ENV)
        .and_then(|value| value.into_string().ok())
        .filter(|value| !value.is_empty());
    let pipe_dir = lookup(LIVE_PIPE_TMP_DIR_ENV)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(default_pipe_dir);

    LivePipeEnvironment {
        custom_destination,
        pipe_dir,
    }
}

impl DownloadSession {
    /// Creates a new planned session.
    pub fn new(request: DownloadRequest) -> Self {
        Self {
            request,
            state: tokio::sync::watch::Sender::new(SessionState::Planned),
        }
    }

    /// Returns the original request.
    pub fn request(&self) -> &DownloadRequest {
        &self.request
    }

    /// Returns current session state.
    pub fn state(&self) -> SessionState {
        *self.state.borrow()
    }

    /// Runs the session and returns the event history in callback order.
    /// For long recordings use [`Self::run`] to avoid retaining every event.
    pub async fn start(self) -> Result<Vec<ProgressEvent>> {
        self.execute(true).await
    }
}

async fn execute_request(mut request: DownloadRequest) -> Result<Vec<ProgressEvent>> {
    request.cancellation_token.check()?;
    request.options.validate()?;
    validate_source_option_shape(&request.options).await?;
    let progress_callback = request.progress_callback.clone();
    let mut emitted_event_count = 0_usize;
    let mut events = vec![ProgressEvent::PlanningStarted];
    emit_new_progress_events(
        &events,
        progress_callback.as_ref(),
        &mut emitted_event_count,
    )?;
    request.cancellation_token.check()?;
    let log_plan = initialize_session_log(&request.options, &mut events).await;
    spawn_update_check_logger(
        request.options.disable_update_check,
        progress_callback.clone(),
        log_plan.clone(),
    );
    let live_pipe_mux_requested = request.options.live_pipe_mux;
    let mux_after_done_forced_binary =
        request.options.mux_after_done.is_some() && !request.options.binary_merge;
    normalize_session_options(&mut request.options);
    if live_pipe_mux_requested {
        push_session_log(
            &mut events,
            &log_plan,
            request.options.log_level,
            LogLevel::Warn,
            "LivePipeMux detected, forced enable LiveRealTimeMerge",
        )
        .await;
    }
    if mux_after_done_forced_binary {
        push_session_log(
            &mut events,
            &log_plan,
            request.options.log_level,
            LogLevel::Warn,
            "MuxAfterDone is detected, binary merging is automatically enabled",
        )
        .await;
    }
    validate_runtime_tools(&mut request.options).await?;
    push_startup_extra_logs(&mut events, &log_plan, &request.options).await;
    emit_new_progress_events(
        &events,
        progress_callback.as_ref(),
        &mut emitted_event_count,
    )?;
    wait_for_task_start(
        &request.options,
        &request.cancellation_token,
        &mut events,
        &log_plan,
    )
    .await?;
    emit_new_progress_events(
        &events,
        progress_callback.as_ref(),
        &mut emitted_event_count,
    )?;
    push_session_log(
        &mut events,
        &log_plan,
        request.options.log_level,
        LogLevel::Info,
        format!("Loading URL: {}", redact_secrets(&request.input)),
    )
    .await;
    events.push(ProgressEvent::ManifestLoading);
    emit_new_progress_events(
        &events,
        progress_callback.as_ref(),
        &mut emitted_event_count,
    )?;
    let mut config = ParserConfig::from_options(&request.options);
    if is_http_url(&request.input) {
        push_session_log(
            &mut events,
            &log_plan,
            request.options.log_level,
            LogLevel::Debug,
            format_fetch_debug_message(&request.input, &config.headers),
        )
        .await;
    }
    let clock = crate::live::catchup::now();
    let catchup = request
        .options
        .live_catchup
        .map(|s| crate::live::catchup::Catchup::new(s, request.options.live_record_limit, clock))
        .transpose()?;
    let transport = DefaultHttpClient::from_options(&request.options);
    let loader = source_loader_for_transport(&transport);
    let session_http_client = transport.async_client().await?;
    let (loaded, direct_input) = tokio::select! {
        _ = request.cancellation_token.cancelled() => return Err(Error::UserCancelled),
        result = load_source_with_retry(&loader, &request, &mut config, &mut events, &log_plan) => result?,
    };
    request.cancellation_token.check()?;
    for debug_log in &loaded.debug_logs {
        push_session_log(
            &mut events,
            &log_plan,
            request.options.log_level,
            LogLevel::Debug,
            debug_log,
        )
        .await;
    }
    push_session_log(
        &mut events,
        &log_plan,
        request.options.log_level,
        LogLevel::Info,
        format!("Content Matched: {}", source_content_label(loaded.kind)),
    )
    .await;
    push_session_log(
        &mut events,
        &log_plan,
        request.options.log_level,
        LogLevel::Info,
        "Parsing streams...",
    )
    .await;
    push_parser_diagnostics(&mut events, &log_plan, request.options.log_level, &config).await;
    emit_new_progress_events(
        &events,
        progress_callback.as_ref(),
        &mut emitted_event_count,
    )?;
    let finite = loaded.kind == LoadedSourceKind::BinaryData
        || direct_input
            .as_ref()
            .is_some_and(|d| crate::transfer::length(&d.response).is_some());
    if !matches!(
        loaded.kind,
        LoadedSourceKind::Iptv | LoadedSourceKind::HttpLiveTs | LoadedSourceKind::BinaryData
    ) {
        ensure_session_save_name(&mut request.options, &request.input);
    }
    let opts = &request.options;
    if opts.live_catchup.is_some()
        && !matches!(loaded.kind, LoadedSourceKind::Dash | LoadedSourceKind::Hls)
    {
        return Err(Error::config("live catch-up requires HLS or DASH"));
    }
    if matches!(
        loaded.kind,
        LoadedSourceKind::Iptv | LoadedSourceKind::HttpLiveTs | LoadedSourceKind::BinaryData
    ) && (opts.vod_list_parts
        || !opts.vod_drop_parts.is_empty()
        || opts.vod_select_parts == Some(true))
    {
        return Err(Error::config(
            "VOD options do not apply to a direct live stream",
        ));
    }
    let mut dirs = prepare_work_directories(&request.options)?;
    if matches!(
        loaded.kind,
        LoadedSourceKind::Iptv | LoadedSourceKind::HttpLiveTs | LoadedSourceKind::BinaryData
    ) {
        if loaded.kind != LoadedSourceKind::Iptv && !is_http_url(&loaded.original_url) {
            return Err(Error::config("direct binary input requires HTTP"));
        }
        if !opts.skip_download
            && (opts.custom_range.is_some()
                || opts.mux_after_done.is_some()
                || !opts.mux_imports.is_empty()
                || !opts.keys.is_empty()
                || opts.key_text_file.is_some()
                || (finite && opts.save_pattern.is_some()))
        {
            return Err(Error::config(
                "Range, mux, decryption, and save-pattern options do not apply to binary direct downloads.",
            ));
        }
        if opts.write_meta_json {
            dirs.temp_root = cleanup::reserve(&dirs.temp_root).await?;
        }
        if loaded.kind == LoadedSourceKind::Iptv {
            return execute_iptv(
                &loaded,
                &request,
                &config,
                &session_http_client,
                &dirs,
                &log_plan,
                events,
                emitted_event_count,
            )
            .await;
        }
        if request.options.write_meta_json {
            let stream = direct_http_live_stream(&loaded.final_url, &loaded.original_url);
            push_session_log(
                &mut events,
                &log_plan,
                request.options.log_level,
                LogLevel::Warn,
                "Writing meta json",
            )
            .await;
            let _ = write_source_sidecars(&dirs.temp_root, &loaded.raw_files, &[stream]).await?;
        }
        let events = execute_http_live_ts(
            &session_http_client,
            &request,
            &loaded.original_url,
            loaded.kind,
            direct_input,
            &mut emitted_event_count,
            &config.headers,
            &dirs,
            events,
            &log_plan,
        )
        .await?;
        emit_new_progress_events(
            &events,
            progress_callback.as_ref(),
            &mut emitted_event_count,
        )?;
        return Ok(events);
    }

    let mut manifest = request
        .cancellation_token
        .until_cancelled(parse_loaded_manifest(
            &loaded.text,
            loaded.kind,
            &loaded.final_url,
            &config,
            &transport,
            &request,
        ))
        .await??;
    push_parser_diagnostics(&mut events, &log_plan, request.options.log_level, &config).await;
    for warning in &manifest.warnings {
        events.push(ProgressEvent::Warning {
            message: warning.clone(),
        });
    }
    events.push(ProgressEvent::ManifestParsed {
        stream_count: manifest.streams.len(),
    });
    let mut cleanup = cleanup::OwnedFiles::default();
    if request.options.write_meta_json && !request.options.vod_list_parts {
        dirs.temp_root = cleanup::reserve(&dirs.temp_root).await?;
        push_session_log(
            &mut events,
            &log_plan,
            request.options.log_level,
            LogLevel::Warn,
            "Writing meta json",
        )
        .await;
        cleanup.sidecars =
            write_source_sidecars(&dirs.temp_root, &loaded.raw_files, &manifest.streams).await?;
    }
    push_extracted_stream_logs(
        &mut events,
        &log_plan,
        request.options.log_level,
        &manifest.streams,
    )
    .await;
    emit_new_progress_events(
        &events,
        progress_callback.as_ref(),
        &mut emitted_event_count,
    )?;
    // Resolve exclusions against the whole presentation, including periods
    // whose codecs prevent them from sharing a track with the main program.
    let dash_vod = loaded.kind == LoadedSourceKind::Dash
        && !manifest.streams.iter().any(stream_is_live)
        && !request.options.vod_list_parts;
    let prompt_parts = request.options.vod_select_parts.unwrap_or_else(|| {
        request.stream_selector == StreamSelector::Interactive
            && !request.options.auto_select
            && !has_keep_filters(&request.options)
            && request.options.vod_drop_parts.is_empty()
            && std::io::stdin().is_terminal()
            && std::io::stdout().is_terminal()
    });
    let dash_range = dash_vod
        && request.options.custom_range.is_some()
        && crate::vod::list_parts(&manifest.streams)?.len() > 1;
    // A single-file representation is a placeholder until its index is
    // resolved. Read it before count/duration filters, even for one period.
    // Without those filters a single period can probe just the final choices.
    let o = &request.options;
    let preindex = dash_range
        || (dash_vod
            && o.custom_range.is_some()
            && [
                &o.select_video,
                &o.select_audio,
                &o.select_subtitle,
                &o.drop_video,
                &o.drop_audio,
                &o.drop_subtitle,
            ]
            .into_iter()
            .flatten()
            .any(needs_segment_metadata));
    let mut labels = crate::dash::TrackContext::default();
    let explicit_filters = request.stream_selector == StreamSelector::Interactive
        && has_keep_filters(&request.options);
    if dash_vod {
        // A removed alternative still makes an unlabelled continuation ambiguous.
        labels = crate::dash::TrackContext::new(&manifest.streams);
        if preindex || !request.options.ad_keywords.is_empty() {
            let previous = crate::dash::period_predecessors(&manifest.streams, &labels);
            if preindex {
                request
                    .cancellation_token
                    .until_cancelled(resolve_dash_period_indexes(
                        &mut manifest.streams,
                        &previous,
                        &request,
                        &transport,
                        &config,
                    ))
                    .await??;
            }
            crate::dash::index_periods(&mut manifest.streams, &previous);
        }
        crate::vod::drop_parts(&mut manifest.streams, &request.options.vod_drop_parts)?;
        if !request.options.ad_keywords.is_empty() {
            clean_ad_segments_with_logs(
                &mut manifest.streams,
                &request.options.ad_keywords,
                &mut events,
                &log_plan,
                request.options.log_level,
            )
            .await?;
            manifest.streams.retain(|s| s.segments_count() > 0);
        }
        manifest.streams = exclude_dash_tracks(manifest.streams, &request)?;
        if prompt_parts {
            let drop = crate::vod::prompt(&manifest.streams, &request, &transport, &config).await?;
            crate::vod::drop_parts(&mut manifest.streams, &drop)?;
            request.options.vod_drop_parts.extend(drop);
        }
        let range = request.options.custom_range.as_ref().filter(|_| dash_range);
        manifest.streams = plan_dash_vod(manifest.streams, &request, &labels, range)?;
        if request.stream_selector == StreamSelector::Auto
            || (request.stream_selector == StreamSelector::Interactive
                && request.options.auto_select
                && !has_keep_filters(&request.options))
        {
            crate::vod::prefer_complete_tracks(&mut manifest.streams, &labels);
        }
    }
    // Static DASH lists the whole presentation. HLS must resolve selection
    // first so an excluded rendition never triggers a playlist request.
    let mut selected = if request.options.vod_list_parts
        && loaded.kind == LoadedSourceKind::Dash
        && !manifest.is_live
    {
        manifest.streams.clone()
    } else {
        select_streams(&manifest, &request).await?
    };
    if loaded.kind == LoadedSourceKind::Hls {
        // Several selected variants can refer to the same media playlist.
        let mut urls = std::collections::BTreeSet::new();
        selected.retain(|stream| urls.insert(stream.url.clone()));
    }
    if request.options.vod_list_parts && selected.is_empty() {
        return Err(Error::compatibility("no streams were selected"));
    }
    if selected_requires_playlist_fetch(loaded.kind, &selected) {
        push_session_log(
            &mut events,
            &log_plan,
            request.options.log_level,
            LogLevel::Info,
            "Parsing streams...",
        )
        .await;
        match loaded.kind {
            LoadedSourceKind::Hls => {
                request
                    .cancellation_token
                    .until_cancelled(
                        hls_parser_for_transport(&transport)
                            .fetch_playlists(&mut selected, &mut config),
                    )
                    .await??;
            }
            LoadedSourceKind::Dash => {
                DashParser::new().process_stream_urls(&mut selected, &config)?;
            }
            LoadedSourceKind::Mss => {
                MssParser::new().process_stream_urls(&mut selected, &config)?;
            }
            LoadedSourceKind::BinaryData => {}
            _ => {}
        }
        push_parser_diagnostics(&mut events, &log_plan, request.options.log_level, &config).await;
    }
    if loaded.kind == LoadedSourceKind::Dash
        && !preindex
        && !request.options.vod_list_parts
        && request.options.custom_range.is_some()
    {
        request
            .cancellation_token
            .until_cancelled(DashParser::new().resolve_segment_indexes(
                &mut selected,
                &transport,
                &config,
            ))
            .await??;
        push_parser_diagnostics(&mut events, &log_plan, request.options.log_level, &config).await;
    }
    let selected_is_live = selected.iter().any(stream_is_live);
    let mut live_states = Vec::new();
    if selected_is_live && !request.options.live_perform_as_vod {
        for stream in &selected {
            let mut state = LiveStreamState::default();
            state.observe_window(
                stream,
                loaded.kind == LoadedSourceKind::Hls,
                &request.options,
            );
            live_states.push(state);
        }
    }
    let ended = catchup
        .map(|window| window.trim(&mut selected, crate::live::catchup::now(), true))
        .transpose()?;
    if matches!(loaded.kind, LoadedSourceKind::Hls | LoadedSourceKind::Dash)
        && (!selected_is_live || request.options.live_perform_as_vod)
    {
        for p in selected.iter_mut().filter_map(|s| s.playlist.as_mut()) {
            if loaded.kind == LoadedSourceKind::Dash && !p.is_live {
                p.refresh_interval_ms = crate::Playlist::default().refresh_interval_ms;
            }
            if !dash_range {
                p.capture_vod_timeline();
            }
        }
    }
    if request.options.vod_list_parts {
        let parts = if loaded.kind == LoadedSourceKind::Hls {
            crate::vod::inspect_parts(&selected, &request, &transport, &config).await?
        } else {
            crate::vod::list_parts(&selected)?
        };
        for part in parts {
            events.push(ProgressEvent::Log {
                level: LogLevel::Info,
                message: part.to_string(),
            });
        }
        events.push(ProgressEvent::Finished { success: true });
        emit_new_progress_events(
            &events,
            progress_callback.as_ref(),
            &mut emitted_event_count,
        )?;
        return Ok(events);
    }
    if !dash_vod {
        crate::vod::drop_parts(&mut selected, &request.options.vod_drop_parts)?;
        if prompt_parts && (!selected_is_live || request.options.vod_select_parts == Some(true)) {
            let drop = crate::vod::prompt(&selected, &request, &transport, &config).await?;
            crate::vod::drop_parts(&mut selected, &drop)?;
            request.options.vod_drop_parts.extend(drop);
        }
    } else if !explicit_filters {
        crate::vod::check_dash_coverage(&manifest.streams, &selected, &labels)?;
    }
    let mut live_record_limit_reached_logged = false;
    if selected_is_live && !request.options.live_perform_as_vod {
        apply_live_runtime_option_effects(&mut request.options, &selected);
        push_session_log(
            &mut events,
            &log_plan,
            request.options.log_level,
            LogLevel::Warn,
            "Live stream found",
        )
        .await;
        emit_new_progress_events(
            &events,
            progress_callback.as_ref(),
            &mut emitted_event_count,
        )?;
    }
    let hls_vod = loaded.kind == LoadedSourceKind::Hls
        && (!selected_is_live || request.options.live_perform_as_vod);
    let hls_media = hls_vod
        && selected
            .iter()
            .any(|s| s.media_type != Some(MediaType::Subtitles));
    if !selected_is_live || request.options.live_perform_as_vod {
        if let Some(custom_range) = &request.options.custom_range {
            push_session_log(
                &mut events,
                &log_plan,
                request.options.log_level,
                LogLevel::Info,
                format!("User customed range: {}", custom_range_input(custom_range)),
            )
            .await;
            push_session_log(
                &mut events,
                &log_plan,
                request.options.log_level,
                LogLevel::Warn,
                "Please note that custom range may sometimes result in audio and video being out of sync",
            )
            .await;
        }
        if let Some(range) = &request.options.custom_range {
            if dash_vod {
                if !dash_range {
                    crate::vod::VodTimeline::cut_media(&mut selected, range);
                }
                // Only selected, surviving media can supply a caption clock.
                // A subtitle-only selection uses its own original positions.
                if !selected
                    .iter()
                    .any(|s| s.media_type != Some(MediaType::Subtitles) && s.segments_count() > 0)
                {
                    apply_custom_range(&mut selected, Some(range));
                }
            } else if hls_media {
                crate::vod::VodTimeline::cut_media(&mut selected, range);
            } else {
                apply_custom_range(&mut selected, Some(range));
            }
        }
    }
    if !dash_vod {
        clean_ad_segments_with_logs(
            &mut selected,
            &request.options.ad_keywords,
            &mut events,
            &log_plan,
            request.options.log_level,
        )
        .await?;
    }
    // Never let an uncut caption playlist resurrect an empty media selection.
    if hls_media
        && !selected
            .iter()
            .any(|s| s.media_type != Some(MediaType::Subtitles) && s.segments_count() > 0)
    {
        return Err(Error::compatibility("no streams were selected"));
    }
    let hls_cut = hls_vod
        && (request.options.custom_range.is_some()
            || !request.options.ad_keywords.is_empty()
            || !request.options.vod_drop_parts.is_empty());
    let timeline = if dash_vod {
        crate::vod::VodTimeline::align_dash(&mut selected, &request.options)
    } else if hls_vod
        && (hls_cut
            || selected
                .iter()
                .any(|s| s.media_type == Some(MediaType::Subtitles)))
    {
        crate::vod::VodTimeline::align_hls(&mut selected)
    } else {
        None
    };
    if !selected_is_live || request.options.live_perform_as_vod {
        selected.retain(|stream| stream.segments_count() > 0);
    }
    if selected.is_empty() {
        return Err(Error::compatibility("no streams were selected"));
    }
    validate_mp4forge_decrypt_before_download(&selected, &request.options)?;
    validate_explicit_mp4forge_before_download(&selected, &request.options)?;
    for stream in &selected {
        crate::validate_resource_limits(
            std::slice::from_ref(stream),
            &crate::ResourceLimits::default(),
        )?;
        events.push(ProgressEvent::StreamSelected {
            stream_id: stream_identity(stream),
        });
    }
    push_selected_stream_logs(&mut events, &log_plan, request.options.log_level, &selected).await;
    if request.options.write_meta_json {
        push_session_log(
            &mut events,
            &log_plan,
            request.options.log_level,
            LogLevel::Warn,
            "Writing meta json",
        )
        .await;
        let mut selected_file = BTreeMap::new();
        selected_file.insert(
            "meta_selected.json".to_string(),
            streams_metadata_json(&selected),
        );
        for path in write_raw_files(&selected_file, &dirs.temp_root).await? {
            cleanup.sidecars.push(path.clone());
            events.push(ProgressEvent::OutputArtifact(OutputArtifact::new(path)));
        }
    }
    emit_new_progress_events(
        &events,
        progress_callback.as_ref(),
        &mut emitted_event_count,
    )?;
    request.cancellation_token.check()?;
    drop(manifest);
    if request.options.skip_download {
        events.push(ProgressEvent::Finished { success: true });
        emit_new_progress_events(
            &events,
            progress_callback.as_ref(),
            &mut emitted_event_count,
        )?;
        return Ok(events);
    }

    push_save_name_log(
        &mut events,
        &log_plan,
        request.options.log_level,
        request.options.save_name.as_deref(),
    )
    .await;
    if !request.options.write_meta_json {
        dirs.temp_root = cleanup::reserve(&dirs.temp_root).await?;
    }
    tokio::fs::create_dir_all(&dirs.save_dir).await?;
    if selected_is_live && !request.options.live_perform_as_vod {
        if request.options.live_catchup.is_none() {
            sync_live_startup_windows(&mut selected, request.options.live_take_count);
        }
        let live_wait_seconds =
            compute_live_wait_seconds(&selected, request.options.live_wait_time);
        push_session_log(
            &mut events,
            &log_plan,
            request.options.log_level,
            LogLevel::Warn,
            format!("set refresh interval to {live_wait_seconds} seconds"),
        )
        .await;
        if let Some(limit) = request.options.live_record_limit {
            push_session_log(
                &mut events,
                &log_plan,
                request.options.log_level,
                LogLevel::Warn,
                format!(
                    "Live recording duration limit: {}",
                    format_duration_short_for_log(limit)
                ),
            )
            .await;
        }
        if matches!(
            loaded.kind,
            LoadedSourceKind::Hls | LoadedSourceKind::Dash | LoadedSourceKind::Mss
        ) {
            seed_live_states(
                &mut selected,
                &mut live_states,
                loaded.kind == LoadedSourceKind::Hls,
                request
                    .options
                    .live_record_limit
                    .filter(|_| catchup.is_none()),
                &mut events,
            )?;
            if let Some(ended) = ended {
                for (state, done) in live_states.iter_mut().zip(ended) {
                    state.record_limit_reached |= done;
                }
            }
            log_live_record_limit_reached_if_needed(
                &live_states,
                &request.options,
                &mut live_record_limit_reached_logged,
                &mut events,
                &log_plan,
            )
            .await;
        }
        if !request.options.binary_merge && live_streams_need_fmp4_binary_merge(&selected) {
            request.options.binary_merge = true;
            push_session_log(
                &mut events,
                &log_plan,
                request.options.log_level,
                LogLevel::Warn,
                "fMP4 is detected, binary merging is automatically enabled",
            )
            .await;
        }
    }
    emit_new_progress_events(
        &events,
        progress_callback.as_ref(),
        &mut emitted_event_count,
    )?;
    let mut realtime_hooks = realtime_decrypt_hooks(&request.options, &request.cancellation_token);
    let mut feed = live_states
        .iter()
        .any(|s| !s.record_limit_reached)
        .then(|| {
            refresh::Feed::start(
                &selected,
                &request,
                loaded.kind,
                &config,
                &transport,
                catchup,
                &live_states,
                &dirs,
                &session_http_client,
            )
        });
    if !live_states.is_empty() {
        let recovery = feed
            .as_ref()
            .map(|f| f.recovery.clone())
            .unwrap_or_default();
        recovery.update(
            &selected,
            compute_live_wait_seconds(&selected, request.options.live_wait_time),
            loaded.kind == LoadedSourceKind::Hls,
        );
        realtime_hooks.recovery = Some(recovery);
    }
    let (download_result, download_events) = request
        .cancellation_token
        .until_cancelled(
            DownloadScheduler::new()
                .download_streams_with_first_media_probe_and_http_client_capture_with_hooks(
                    &selected,
                    &dirs.temp_root,
                    &dirs.save_dir,
                    &request.options,
                    &config.headers,
                    loaded.kind == LoadedSourceKind::Mss,
                    &session_http_client,
                    progress_callback.as_ref(),
                    &realtime_hooks,
                ),
        )
        .await?;
    append_extra_log_events(&log_plan, &download_events).await;
    drop(download_events);
    let mut download_results = download_result?;
    if let Some(recovery) = &realtime_hooks.recovery {
        for (i, s) in selected.iter_mut().enumerate() {
            recovery.remove_missing(i, s);
        }
    }
    apply_media_info_decisions(
        &mut selected,
        &mut download_results,
        &mut request.options,
        loaded.kind,
        &dirs.save_dir,
        &mut events,
        &log_plan,
    )
    .await?;
    emit_new_progress_events(
        &events,
        progress_callback.as_ref(),
        &mut emitted_event_count,
    )?;
    request.cancellation_token.check()?;
    let is_live_session = selected_is_live && !request.options.live_perform_as_vod;
    let live_audio_start_ms = if is_live_session {
        request
            .cancellation_token
            .until_cancelled(probe_live_audio_start_ms(
                &selected,
                &download_results,
                &request.options,
            ))
            .await??
    } else {
        None
    };
    let retire = request.options.del_after_done
        && !request.options.skip_merge
        && (!is_live_session
            || (request.options.live_real_time_merge && !request.options.live_keep_segments));
    if retire {
        for result in &download_results {
            cleanup.track(result);
        }
    }
    if is_live_session && request.options.live_pipe_mux {
        let mut live_pipe_session = LivePipeMuxSession::start(
            &selected,
            &download_results,
            &request.options,
            &dirs,
            &mut events,
        )
        .await?;
        emit_new_progress_events(
            &events,
            progress_callback.as_ref(),
            &mut emitted_event_count,
        )?;
        stream_downloads_to_live_pipe(
            &selected,
            &download_results,
            &request.options,
            true,
            live_audio_start_ms,
            &mut events,
            &mut live_pipe_session,
            &request.cancellation_token,
        )
        .await?;
        emit_new_progress_events(
            &events,
            progress_callback.as_ref(),
            &mut emitted_event_count,
        )?;
        if selected_is_live
            && !request.options.live_perform_as_vod
            && matches!(
                loaded.kind,
                LoadedSourceKind::Hls | LoadedSourceKind::Dash | LoadedSourceKind::Mss
            )
        {
            record_live_downloaded_durations(&selected, &mut live_states, &mut events);
            download_live_refreshes(
                feed.as_mut(),
                &selected,
                &mut live_states,
                &download_results,
                retire.then_some(&mut cleanup),
                &request,
                Some(&mut live_pipe_session),
                live_audio_start_ms,
                &mut events,
                &mut emitted_event_count,
            )
            .await?;
            log_live_record_limit_reached_if_needed(
                &live_states,
                &request.options,
                &mut live_record_limit_reached_logged,
                &mut events,
                &log_plan,
            )
            .await;
            emit_new_progress_events(
                &events,
                progress_callback.as_ref(),
                &mut emitted_event_count,
            )?;
        }
        live_pipe_session
            .finish(&mut events, &request.cancellation_token)
            .await?;
        emit_new_progress_events(
            &events,
            progress_callback.as_ref(),
            &mut emitted_event_count,
        )?;
    } else {
        let write_live_outputs = !is_live_session || request.options.live_real_time_merge;
        let merged_outputs = if write_live_outputs {
            let clocks = if !is_live_session && loaded.kind == LoadedSourceKind::Hls {
                hls_subtitle_clocks(
                    timeline.as_ref(),
                    &selected,
                    &download_results,
                    &request.options,
                    &request.cancellation_token,
                )
                .await?
            } else {
                None
            };
            let outputs = finalize_downloads(
                &selected,
                &download_results,
                &request.options,
                SubtitleTimingContext {
                    is_live_session,
                    live_audio_start_ms,
                    hls: clocks.as_ref(),
                    timeline: timeline.as_ref().filter(|_| dash_vod || hls_cut),
                },
                &mut events,
                &request.cancellation_token,
            )
            .await?;
            emit_new_progress_events(
                &events,
                progress_callback.as_ref(),
                &mut emitted_event_count,
            )?;
            outputs
        } else {
            Vec::new()
        };
        if selected_is_live
            && !request.options.live_perform_as_vod
            && matches!(
                loaded.kind,
                LoadedSourceKind::Hls | LoadedSourceKind::Dash | LoadedSourceKind::Mss
            )
        {
            record_live_downloaded_durations(&selected, &mut live_states, &mut events);
            download_live_refreshes(
                feed.as_mut(),
                &selected,
                &mut live_states,
                &download_results,
                retire.then_some(&mut cleanup),
                &request,
                None,
                live_audio_start_ms,
                &mut events,
                &mut emitted_event_count,
            )
            .await?;
            log_live_record_limit_reached_if_needed(
                &live_states,
                &request.options,
                &mut live_record_limit_reached_logged,
                &mut events,
                &log_plan,
            )
            .await;
            emit_new_progress_events(
                &events,
                progress_callback.as_ref(),
                &mut emitted_event_count,
            )?;
        }
        if !merged_outputs.is_empty() {
            for output in &merged_outputs {
                if !tokio::fs::symlink_metadata(&output.file_path)
                    .await
                    .is_ok_and(|m| m.is_file() && m.len() > 0)
                {
                    return Err(Error::mux("merge produced no media"));
                }
            }
            let delays = selected
                .iter()
                .zip(&merged_outputs)
                .filter_map(|(stream, output)| {
                    let delay = timeline
                        .as_ref()
                        .filter(|_| dash_vod || hls_cut)?
                        .delay(stream)?;
                    (delay > 0).then(|| (output.file_path.clone(), delay))
                })
                .collect::<Vec<_>>();
            run_mux_after_done(
                &merged_outputs,
                &delays,
                &request.options,
                &mut events,
                &request.cancellation_token,
            )
            .await?;
        }
        emit_new_progress_events(
            &events,
            progress_callback.as_ref(),
            &mut emitted_event_count,
        )?;
    }
    if realtime_hooks
        .recovery
        .as_ref()
        .is_some_and(|r| r.incomplete())
    {
        return Err(Error::live(
            "recording incomplete because media expired, available media retained",
        ));
    }
    if retire {
        cleanup.finish(&dirs.temp_root, &mut events).await?;
        emit_new_progress_events(
            &events,
            progress_callback.as_ref(),
            &mut emitted_event_count,
        )?;
    }
    events.push(ProgressEvent::Finished { success: true });
    emit_new_progress_events(
        &events,
        progress_callback.as_ref(),
        &mut emitted_event_count,
    )?;
    if should_log(request.options.log_level, LogLevel::Info) {
        append_session_log_file(&log_plan, LogLevel::Info, "session finished").await;
    }
    Ok(events)
}

fn spawn_update_check_logger(
    disabled: bool,
    progress_callback: Option<ProgressCallback>,
    log_plan: LogFilePlan,
) {
    if disabled {
        return;
    }
    tokio::spawn(async move {
        let client = UpdateCheckHttpClient::new();
        let Ok(result) =
            check_update_with_client(&client, DEFAULT_UPDATE_CHECK_URL, env!("CARGO_PKG_VERSION"))
                .await
        else {
            return;
        };
        let Some(latest_version) = result.latest_version.filter(|_| result.update_available) else {
            return;
        };
        let message = format!("New version detected! {latest_version}");
        append_session_log_file(&log_plan, LogLevel::Info, &message).await;
        let Some(progress_callback) = progress_callback else {
            return;
        };
        let _ = progress_callback.emit(&ProgressEvent::Log {
            level: LogLevel::Info,
            message,
        });
    });
}

async fn validate_source_option_shape(options: &DownloadOptions) -> Result<()> {
    validate_mux_after_done_fallback_shape(options)?;
    for import in &options.mux_imports {
        if !tokio::fs::metadata(&import.path)
            .await
            .is_ok_and(|metadata| metadata.is_file())
        {
            return Err(Error::config("--mux-import path must be an existing file"));
        }
    }
    for (name, filters) in [
        ("--select-video", options.select_video.as_slice()),
        ("--select-audio", options.select_audio.as_slice()),
        ("--select-subtitle", options.select_subtitle.as_slice()),
        ("--drop-video", options.drop_video.as_slice()),
        ("--drop-audio", options.drop_audio.as_slice()),
        ("--drop-subtitle", options.drop_subtitle.as_slice()),
    ] {
        if filters.len() > 1 {
            return Err(Error::config(format!("{name} expects a single value")));
        }
    }
    Ok(())
}

fn validate_mux_after_done_fallback_shape(options: &DownloadOptions) -> Result<()> {
    let Some(mux_options) = &options.mux_after_done else {
        return Ok(());
    };
    let Some(fallback_muxer) = mux_options.fallback_muxer else {
        return Ok(());
    };
    if mux_options.muxer != MuxerKind::Mp4forge {
        return Err(Error::config(
            "fallback_muxer is only valid with muxer=mp4forge",
        ));
    }
    match fallback_muxer {
        MuxerKind::Ffmpeg => Ok(()),
        MuxerKind::Mkvmerge => Err(Error::config(
            "mkvmerge cannot be used as an mp4forge fallback for mp4 mux-after-done",
        )),
        MuxerKind::Mp4forge => Err(Error::config("fallback_muxer must be ffmpeg")),
    }
}

fn emit_new_progress_events(
    events: &[ProgressEvent],
    progress_callback: Option<&ProgressCallback>,
    emitted_event_count: &mut usize,
) -> Result<()> {
    let Some(progress_callback) = progress_callback else {
        *emitted_event_count = events.len();
        return Ok(());
    };
    while *emitted_event_count < events.len() {
        progress_callback.emit(&events[*emitted_event_count])?;
        *emitted_event_count += 1;
    }
    Ok(())
}

fn normalize_session_options(options: &mut DownloadOptions) {
    if options
        .custom_proxy
        .as_deref()
        .is_some_and(|value| value.trim().is_empty())
    {
        options.custom_proxy = None;
    }
    if options
        .custom_hls_key
        .as_ref()
        .is_some_and(|value| value.is_empty())
    {
        options.custom_hls_key = None;
    }
    if options
        .custom_hls_iv
        .as_ref()
        .is_some_and(|value| value.is_empty())
    {
        options.custom_hls_iv = None;
    }
    if options.use_shaka_packager {
        options.decryption_engine = DecryptionEngine::ShakaPackager;
    }
    if options.live_pipe_mux {
        options.live_real_time_merge = true;
    }
    if let Some(mux_options) = &options.mux_after_done {
        options.binary_merge = true;
        if mux_options.muxer == MuxerKind::Ffmpeg && options.ffmpeg_binary_path.is_none() {
            options.ffmpeg_binary_path = mux_options.bin_path.clone();
        }
    }
}

fn ensure_session_save_name(options: &mut DownloadOptions, input: &str) {
    if options
        .save_name
        .as_deref()
        .is_none_or(|value| value.is_empty())
    {
        options.save_name = Some(save_name_from_input(input, true));
    }
}

fn source_loader_for_transport(transport: &DefaultHttpClient) -> SourceLoader {
    SourceLoader::new().with_http(transport.clone())
}

fn hls_parser_for_transport(transport: &DefaultHttpClient) -> HlsParser {
    HlsParser::new().with_http(transport.clone())
}

async fn load_source_with_retry(
    loader: &SourceLoader,
    request: &DownloadRequest,
    config: &mut ParserConfig,
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
) -> Result<(LoadedSource, Option<crate::http::DirectResponse>)> {
    if SOURCE_RETRY_ATTEMPTS == 0 {
        return Err(Error::http("Failed to execute action after 0 retries."));
    }
    let mut retry_count = 0_usize;
    let mut next_delay = SOURCE_RETRY_DELAY;
    loop {
        match loader.load_for_session(&request.input, config).await {
            Ok(loaded) => return Ok(loaded),
            Err(error) if source_retryable_error(&error) => {
                retry_count += 1;
                let message = format!(
                    "{} ({retry_count}/{SOURCE_RETRY_ATTEMPTS})",
                    error.compatibility_message()
                );
                if should_log(request.options.log_level, LogLevel::Warn) {
                    append_session_log_file(log_plan, LogLevel::Warn, &message).await;
                }
                events.push(ProgressEvent::Warning { message });
                sleep_for_retry(next_delay, Some(&request.cancellation_token)).await?;
                if retry_count >= SOURCE_RETRY_ATTEMPTS {
                    return Err(Error::http(format!(
                        "Failed to execute action after {SOURCE_RETRY_ATTEMPTS} retries."
                    )));
                }
                next_delay = next_delay.saturating_add(SOURCE_RETRY_DELAY_INCREMENT);
            }
            Err(error) => return Err(error),
        }
    }
}

fn source_retryable_error(error: &Error) -> bool {
    matches!(error, Error::Http { .. } | Error::Io(_))
}

async fn validate_runtime_tools(options: &mut DownloadOptions) -> Result<()> {
    validate_ffmpeg_runtime_tool(options).await?;
    validate_mkvmerge_runtime_tool(options).await?;
    validate_decrypt_runtime_tool(options).await
}

async fn validate_ffmpeg_runtime_tool(options: &mut DownloadOptions) -> Result<()> {
    if let Some(path) = &options.ffmpeg_binary_path {
        validate_runtime_tool_path(path, "ffmpeg").await?;
    } else {
        let path = find_runtime_tool(&["ffmpeg"])
            .await
            .ok_or_else(|| Error::config("ffmpeg runtime tool was not found"))?;
        options.ffmpeg_binary_path = Some(path);
    }

    Ok(())
}

async fn validate_mkvmerge_runtime_tool(options: &mut DownloadOptions) -> Result<()> {
    let Some(mux_options) = &options.mux_after_done else {
        return Ok(());
    };
    let needs_mkvmerge = mux_options.muxer == MuxerKind::Mkvmerge
        || mux_options.fallback_muxer == Some(MuxerKind::Mkvmerge);
    if !needs_mkvmerge {
        return Ok(());
    }
    if mux_options.muxer == MuxerKind::Mkvmerge
        && let Some(path) = &mux_options.bin_path
    {
        validate_runtime_tool_path(path, "mkvmerge").await?;
        return Ok(());
    }
    if let Some(path) = &options.mkvmerge_binary_path {
        validate_runtime_tool_path(path, "mkvmerge").await?;
        return Ok(());
    }
    let path = find_runtime_tool(&["mkvmerge"])
        .await
        .ok_or_else(|| Error::config("mkvmerge runtime tool was not found"))?;
    options.mkvmerge_binary_path = Some(path);
    Ok(())
}

async fn validate_decrypt_runtime_tool(options: &mut DownloadOptions) -> Result<()> {
    validate_decrypt_runtime_tool_with_dirs(options, &runtime_tool_search_dirs()).await
}

async fn validate_decrypt_runtime_tool_with_dirs(
    options: &mut DownloadOptions,
    search_dirs: &[PathBuf],
) -> Result<()> {
    if !decrypt_runtime_tool_required(options) {
        return Ok(());
    }
    if options.decryption_engine != DecryptionEngine::Mp4forge
        && let Some(path) = &options.decryption_binary_path
    {
        validate_runtime_tool_path(path, "decryption").await?;
        return Ok(());
    }
    let path = match options.decryption_engine {
        DecryptionEngine::Mp4forge => return validate_mp4forge_decrypt_feature(),
        DecryptionEngine::Ffmpeg => {
            // Any explicit decrypt path was validated above.
            options
                .ffmpeg_binary_path
                .clone()
                .ok_or_else(|| Error::config("ffmpeg runtime tool was not found"))?
        }
        DecryptionEngine::Mp4decrypt => find_runtime_tool_in_dirs(&["mp4decrypt"], search_dirs)
            .await
            .ok_or_else(|| Error::config("mp4decrypt runtime tool was not found"))?,
        DecryptionEngine::ShakaPackager => find_runtime_tool_in_dirs(
            &[
                "shaka-packager",
                "shaka_packager",
                "packager-linux-x64",
                "packager-osx-x64",
                "packager-win-x64",
            ],
            search_dirs,
        )
        .await
        .ok_or_else(|| Error::config("shaka-packager runtime tool was not found"))?,
    };
    options.decryption_binary_path = Some(path);
    Ok(())
}

async fn initialize_session_log(
    options: &DownloadOptions,
    events: &mut Vec<ProgressEvent>,
) -> LogFilePlan {
    let started_at = log_timestamp();
    let config = LogPlanConfig {
        level: options.log_level,
        no_log: options.no_log,
        log_file_path: options.log_file_path.clone(),
        default_log_dir: default_log_dir(),
        suffix: log_file_suffix(&started_at),
    };
    match initialize_log_file(&config, &started_at, None).await {
        Ok(plan) => {
            if let Some(path) = &plan.path {
                events.push(ProgressEvent::LogFileCreated { path: path.clone() });
            }
            push_session_log(
                events,
                &plan,
                options.log_level,
                LogLevel::Info,
                format!("haki-dl {}", env!("CARGO_PKG_VERSION")),
            )
            .await;
            plan
        }
        Err(error) => {
            events.push(ProgressEvent::Warning {
                message: format!("log init failed: {error}"),
            });
            LogFilePlan {
                enabled: false,
                path: None,
            }
        }
    }
}

async fn push_session_log(
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
    active_level: LogLevel,
    level: LogLevel,
    message: impl Into<String>,
) {
    if !should_log(active_level, level) {
        return;
    }
    let message = redact_secrets(&message.into());
    append_session_log_file(log_plan, level, &message).await;
    events.push(ProgressEvent::Log { level, message });
}

async fn push_media_info_log(
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
    active_level: LogLevel,
    stream_id: Option<String>,
    media_infos: &[MediaInfo],
) {
    let show_warn = should_log(active_level, LogLevel::Warn);
    let show_info = should_log(active_level, LogLevel::Info);
    if !show_warn && !show_info {
        return;
    }
    if show_warn {
        append_session_log_file(log_plan, LogLevel::Warn, "Reading media info...").await;
    }
    let lines = media_infos
        .iter()
        .map(media_info_console_label)
        .collect::<Vec<_>>();
    if show_info {
        for line in &lines {
            append_session_log_file(log_plan, LogLevel::Info, line).await;
        }
    }
    events.push(ProgressEvent::MediaInfo { stream_id, lines });
}

fn push_raw_console_lines<I>(events: &mut Vec<ProgressEvent>, lines: I)
where
    I: IntoIterator<Item = String>,
{
    for message in lines {
        events.push(ProgressEvent::ConsoleLine { message });
    }
}

async fn log_live_record_limit_reached_if_needed(
    live_states: &[LiveStreamState],
    options: &DownloadOptions,
    already_logged: &mut bool,
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
) {
    if *already_logged
        || options.live_record_limit.is_none()
        || live_states.is_empty()
        || live_states.iter().any(|state| !state.record_limit_reached)
    {
        return;
    }
    push_session_log(
        events,
        log_plan,
        options.log_level,
        LogLevel::Warn,
        "Live recording limit reached, will stop recording soon",
    )
    .await;
    *already_logged = true;
}

async fn push_parser_diagnostics(
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
    active_level: LogLevel,
    config: &ParserConfig,
) {
    for diagnostic in config.drain_diagnostics() {
        push_session_log(
            events,
            log_plan,
            active_level,
            diagnostic.level,
            diagnostic.message,
        )
        .await;
    }
}

fn parser_diagnostic_events(config: &ParserConfig) -> Vec<ProgressEvent> {
    config
        .drain_diagnostics()
        .into_iter()
        .map(|diagnostic| ProgressEvent::Log {
            level: diagnostic.level,
            message: diagnostic.message,
        })
        .collect()
}

fn log_file_level_prefix(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Debug => "DEBUG:",
        LogLevel::Info => "INFO :",
        LogLevel::Warn => "WARN :",
        LogLevel::Error => "ERROR:",
        LogLevel::Off => "OFF:",
    }
}

async fn append_session_log_file(log_plan: &LogFilePlan, level: LogLevel, message: &str) {
    let prefix = log_file_level_prefix(level);
    if message.is_empty() {
        let _ = append_log_file(log_plan, &format!("{} {prefix}", log_file_time())).await;
        return;
    }
    for line in message.lines() {
        let _ = append_log_file(log_plan, &format!("{} {prefix} {line}", log_file_time())).await;
    }
}

async fn append_extra_log_file(log_plan: &LogFilePlan, message: impl AsRef<str>) {
    append_extra_messages(log_plan, std::iter::once(message.as_ref())).await;
}

async fn append_extra_log_events(log_plan: &LogFilePlan, events: &[ProgressEvent]) {
    append_extra_messages(
        log_plan,
        events.iter().filter_map(|event| match event {
            ProgressEvent::ExtraLog { message } => Some(message.as_str()),
            _ => None,
        }),
    )
    .await;
}

async fn append_extra_messages<'a>(plan: &LogFilePlan, messages: impl Iterator<Item = &'a str>) {
    use std::fmt::Write;
    if plan.path.is_none() {
        return;
    }
    let mut buffer = String::new();
    for message in messages {
        let now = log_file_time();
        if message.is_empty() {
            let _ = writeln!(buffer, "{now} EXTRA:");
        }
        for line in message.lines() {
            let _ = writeln!(buffer, "{now} EXTRA: {line}");
        }
        if buffer.len() >= 65536 {
            let _ = append_log_file(plan, buffer.trim_end_matches('\n')).await;
            buffer.clear();
        }
    }
    if !buffer.is_empty() {
        let _ = append_log_file(plan, buffer.trim_end_matches('\n')).await;
    }
}

fn log_file_time() -> String {
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        now.hour(),
        now.minute(),
        now.second(),
        now.nanosecond() / 1_000_000
    )
}

fn format_fetch_debug_message(url: &str, headers: &BTreeMap<String, String>) -> String {
    if !is_http_url(url) {
        return format!("Fetch: {}", redact_secrets(url));
    }
    let mut message = format!("Fetch: {}", redact_secrets(url));
    message.push_str("\nAccept-Encoding: gzip, deflate");
    message.push_str("\nCache-Control: no-cache");
    for (key, value) in headers {
        message.push('\n');
        message.push_str(key);
        message.push_str(": ");
        if crate::http::private_header(key) {
            message.push_str("[redacted]");
        } else {
            message.push_str(&redact_secrets(value));
        }
    }
    message
}

fn format_request_headers_debug_message(headers: &BTreeMap<String, String>) -> String {
    headers
        .iter()
        .map(|(key, value)| {
            format!(
                "{key}: {}",
                if crate::http::private_header(key) {
                    "[redacted]".to_string()
                } else {
                    redact_secrets(value)
                }
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn push_startup_extra_logs(
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
    options: &DownloadOptions,
) {
    if let Some(path) = &options.ffmpeg_binary_path {
        append_extra_log_file(log_plan, format!("ffmpeg => {}", path.display())).await;
    }
    if let Some(path) = selected_mkvmerge_path(options) {
        append_extra_log_file(log_plan, format!("mkvmerge => {}", path.display())).await;
    }
    if decrypt_runtime_tool_required(options) {
        match options.decryption_engine {
            DecryptionEngine::Mp4forge => {
                append_extra_log_file(log_plan, "mp4forge => in-process").await;
            }
            DecryptionEngine::Mp4decrypt => {
                if let Some(path) = &options.decryption_binary_path {
                    append_extra_log_file(log_plan, format!("mp4decrypt => {}", path.display()))
                        .await;
                }
            }
            DecryptionEngine::ShakaPackager => {
                if let Some(path) = &options.decryption_binary_path {
                    append_extra_log_file(
                        log_plan,
                        format!("shaka-packager => {}", path.display()),
                    )
                    .await;
                }
            }
            DecryptionEngine::Ffmpeg => {}
        }
    }
    for (key, value) in &options.headers {
        push_startup_extra_log(
            events,
            log_plan,
            format!(
                "User-Defined Header => {key}: {}",
                if crate::http::private_header(key) {
                    "[redacted]".to_string()
                } else {
                    redact_secrets(value)
                }
            ),
        )
        .await;
    }
    push_filter_extra_logs(events, log_plan, options).await;
}

async fn push_startup_extra_log(
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
    message: impl AsRef<str>,
) {
    let message = message.as_ref().to_string();
    append_extra_log_file(log_plan, &message).await;
    events.push(ProgressEvent::ExtraLog { message });
}

fn selected_mkvmerge_path(options: &DownloadOptions) -> Option<&Path> {
    let mux_options = options.mux_after_done.as_ref()?;
    if mux_options.muxer != MuxerKind::Mkvmerge
        && mux_options.fallback_muxer != Some(MuxerKind::Mkvmerge)
    {
        return None;
    }
    mux_options
        .bin_path
        .as_deref()
        .or(options.mkvmerge_binary_path.as_deref())
}

async fn push_filter_extra_logs(
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
    options: &DownloadOptions,
) {
    push_filter_extra_log(
        events,
        log_plan,
        options,
        "DropVideoFilter",
        &options.drop_video,
    )
    .await;
    push_filter_extra_log(
        events,
        log_plan,
        options,
        "DropAudioFilter",
        &options.drop_audio,
    )
    .await;
    push_filter_extra_log(
        events,
        log_plan,
        options,
        "DropSubtitleFilter",
        &options.drop_subtitle,
    )
    .await;
    push_filter_extra_log(
        events,
        log_plan,
        options,
        "VideoFilter",
        &options.select_video,
    )
    .await;
    push_filter_extra_log(
        events,
        log_plan,
        options,
        "AudioFilter",
        &options.select_audio,
    )
    .await;
    push_filter_extra_log(
        events,
        log_plan,
        options,
        "SubtitleFilter",
        &options.select_subtitle,
    )
    .await;
}

async fn push_filter_extra_log(
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
    _options: &DownloadOptions,
    name: &str,
    filters: &[crate::config::StreamFilter],
) {
    if filters.is_empty() {
        return;
    }
    let value = filters
        .iter()
        .map(format_stream_filter_for_log)
        .collect::<Vec<_>>()
        .join(";");
    let message = format!("{name} => {value}");
    append_extra_log_file(log_plan, &message).await;
    events.push(ProgressEvent::ExtraLog { message });
}

fn format_stream_filter_for_log(filter: &crate::config::StreamFilter) -> String {
    let mut parts = Vec::new();
    if !filter.for_choice.is_empty() {
        parts.push(format!("for={}", filter.for_choice));
    }
    push_filter_part(&mut parts, "id", filter.id.as_deref());
    push_filter_part(&mut parts, "lang", filter.language.as_deref());
    push_filter_part(&mut parts, "name", filter.name.as_deref());
    push_filter_part(&mut parts, "codecs", filter.codecs.as_deref());
    push_filter_part(&mut parts, "res", filter.resolution.as_deref());
    push_filter_part(&mut parts, "frame", filter.frame_rate.as_deref());
    push_filter_part(&mut parts, "channel", filter.channels.as_deref());
    push_filter_part(&mut parts, "range", filter.range.as_deref());
    push_filter_part(&mut parts, "period", filter.period.as_deref());
    push_filter_part(&mut parts, "url", filter.url.as_deref());
    push_filter_part_i64(&mut parts, "segsMin", filter.segment_count_min);
    push_filter_part_i64(&mut parts, "segsMax", filter.segment_count_max);
    push_filter_part_f64(&mut parts, "plistDurMin", filter.playlist_duration_min);
    push_filter_part_f64(&mut parts, "plistDurMax", filter.playlist_duration_max);
    push_filter_part_i64(&mut parts, "bwMin", filter.bandwidth_min);
    push_filter_part_i64(&mut parts, "bwMax", filter.bandwidth_max);
    if let Some(role) = filter.role {
        parts.push(format!("role={role:?}"));
    }
    if parts.is_empty() {
        "all".to_string()
    } else {
        parts.join(":")
    }
}

fn push_filter_part(parts: &mut Vec<String>, name: &str, value: Option<&str>) {
    if let Some(value) = value.filter(|value| !value.is_empty()) {
        parts.push(format!("{name}={value}"));
    }
}

fn push_filter_part_i64(parts: &mut Vec<String>, name: &str, value: Option<i64>) {
    if let Some(value) = value {
        parts.push(format!("{name}={value}"));
    }
}

fn push_filter_part_f64(parts: &mut Vec<String>, name: &str, value: Option<f64>) {
    if let Some(value) = value {
        parts.push(format!("{name}={value}"));
    }
}

fn is_http_url(url: &str) -> bool {
    let lower = url
        .get(..url.len().min(8))
        .unwrap_or(url)
        .to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn push_debug_event(events: &mut Vec<ProgressEvent>, message: impl Into<String>) {
    events.push(ProgressEvent::Log {
        level: LogLevel::Debug,
        message: message.into(),
    });
}

async fn push_save_name_log(
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
    active_level: LogLevel,
    save_name: Option<&str>,
) {
    if let Some(save_name) = save_name.filter(|value| !value.is_empty()) {
        push_session_log(
            events,
            log_plan,
            active_level,
            LogLevel::Info,
            format!("Save Name: {save_name}"),
        )
        .await;
    }
}

fn push_decrypt_protection_logs(
    events: &mut Vec<ProgressEvent>,
    stream_id: Option<String>,
    init_info: &crate::decrypt::Mp4ProtectionInfo,
    file_info: &crate::decrypt::Mp4ProtectionInfo,
    kid: Option<&str>,
) {
    if let Some(scheme) = file_info.scheme.as_ref().or(init_info.scheme.as_ref()) {
        events.push(ProgressEvent::DecryptProgress {
            stream_id: stream_id.clone(),
            message: format!("Type: {scheme}"),
        });
    }
    for (label, pssh) in pssh_console_fields(file_info, init_info) {
        events.push(ProgressEvent::DecryptProgress {
            stream_id: stream_id.clone(),
            message: format!("PSSH({label}): {pssh}"),
        });
    }
    if let Some(kid) = kid.filter(|value| !value.is_empty()) {
        events.push(ProgressEvent::DecryptProgress {
            stream_id,
            message: format!("KID: {kid}"),
        });
    }
}

fn pssh_console_fields<'a>(
    file_info: &'a crate::decrypt::Mp4ProtectionInfo,
    init_info: &'a crate::decrypt::Mp4ProtectionInfo,
) -> Vec<(&'static str, &'a str)> {
    file_info
        .psshs
        .iter()
        .chain(init_info.psshs.iter())
        .map(|info| (pssh_system_label(info.system), info.data.as_str()))
        .collect()
}

fn pssh_system_label(system: crate::decrypt::PsshSystem) -> &'static str {
    match system {
        crate::decrypt::PsshSystem::Widevine => "WV",
        crate::decrypt::PsshSystem::PlayReady => "PR",
        crate::decrypt::PsshSystem::FairPlay => "FP",
    }
}

async fn push_extracted_stream_logs(
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
    active_level: LogLevel,
    streams: &[Stream],
) {
    let (basic_streams, audio_streams, subtitle_streams) = split_stream_groups(streams);
    push_session_log(
        events,
        log_plan,
        active_level,
        LogLevel::Info,
        format!(
            "Extracted, there are {} streams, with {} basic streams, {} audio streams, {} subtitle streams",
            streams.len(),
            basic_streams.len(),
            audio_streams.len(),
            subtitle_streams.len()
        ),
    )
    .await;
    for stream in display_stream_order(streams) {
        push_session_log(
            events,
            log_plan,
            active_level,
            LogLevel::Info,
            stream_full_label(&stream),
        )
        .await;
    }
}

async fn push_selected_stream_logs(
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
    active_level: LogLevel,
    streams: &[Stream],
) {
    push_session_log(
        events,
        log_plan,
        active_level,
        LogLevel::Info,
        "Selected streams:",
    )
    .await;
    for stream in streams {
        push_session_log(
            events,
            log_plan,
            active_level,
            LogLevel::Info,
            stream_full_label(stream),
        )
        .await;
    }
}

fn display_stream_order(streams: &[Stream]) -> Vec<Stream> {
    let mut streams = streams.to_vec();
    order_streams(&mut streams);
    let (basic_streams, audios, subtitles) = split_stream_groups(&streams);
    basic_streams
        .into_iter()
        .chain(audios)
        .chain(subtitles)
        .collect()
}

fn source_content_label(kind: LoadedSourceKind) -> &'static str {
    match kind {
        LoadedSourceKind::Hls => "HTTP Live Streaming",
        LoadedSourceKind::Dash => "Dynamic Adaptive Streaming over HTTP",
        LoadedSourceKind::Mss => "Microsoft Smooth Streaming",
        LoadedSourceKind::Iptv => "IPTV M3U",
        LoadedSourceKind::HttpLiveTs => "HTTP Live MPEG2-TS",
        LoadedSourceKind::BinaryData => "Binary Data",
    }
}

async fn clean_ad_segments_with_logs(
    streams: &mut [Stream],
    keywords: &[String],
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
    active_level: LogLevel,
) -> Result<()> {
    if keywords.is_empty() {
        return Ok(());
    }
    for keyword in keywords {
        push_session_log(
            events,
            log_plan,
            active_level,
            LogLevel::Info,
            format!("User customed Ad keyword: {keyword}"),
        )
        .await;
    }
    let before = streams
        .iter()
        .map(Stream::segments_count)
        .collect::<Vec<_>>();
    clean_ad_segments(streams, keywords)?;
    for (stream, count_before) in streams.iter().zip(before) {
        let count_after = stream.segments_count();
        if count_before != count_after {
            push_session_log(
                events,
                log_plan,
                active_level,
                LogLevel::Warn,
                format!("{count_before} segments => {count_after} segments"),
            )
            .await;
        }
    }
    Ok(())
}

fn custom_range_input(range: &CustomRange) -> &str {
    match range {
        CustomRange::Segment { input, .. } | CustomRange::Time { input, .. } => input,
    }
}

async fn wait_for_task_start(
    options: &DownloadOptions,
    cancellation_token: &crate::cancellation::CancellationToken,
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
) -> Result<()> {
    let Some(task_start_at) = &options.task_start_at else {
        return Ok(());
    };
    let Some(remaining) = task_start_at.duration_until_now()? else {
        return Ok(());
    };
    events.push(ProgressEvent::TaskStartDelay {
        until: task_start_at.as_str().to_string(),
        remaining,
    });
    if should_log(options.log_level, LogLevel::Info) {
        append_session_log_file(
            log_plan,
            LogLevel::Info,
            &format!("The program will wait until: {}", task_start_at.as_str()),
        )
        .await;
    }
    let deadline = Instant::now()
        .checked_add(remaining)
        .ok_or_else(|| Error::config("task start delay is too large"))?;
    loop {
        cancellation_token.check()?;
        let now = Instant::now();
        if now >= deadline {
            return Ok(());
        }
        let sleep_for = (deadline - now).min(Duration::from_secs(1));
        tokio::time::sleep(sleep_for).await;
    }
}

fn default_log_dir() -> PathBuf {
    if let Ok(current_exe) = env::current_exe()
        && let Some(parent) = current_exe.parent()
        && !parent.as_os_str().is_empty()
    {
        return parent.join("Logs");
    }
    env::current_dir()
        .map(|path| path.join("Logs"))
        .unwrap_or_else(|_| PathBuf::from("Logs"))
}

fn log_timestamp() -> String {
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    format!(
        "{:04}/{:02}/{:02} {:02}:{:02}:{:02}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

fn log_file_suffix(started_at: &str) -> String {
    started_at
        .chars()
        .map(|ch| if ch.is_ascii_digit() { ch } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

fn decrypt_runtime_tool_required(options: &DownloadOptions) -> bool {
    !options.keys.is_empty() || options.key_text_file.is_some()
}

#[cfg(feature = "mp4forge")]
fn validate_mp4forge_decrypt_feature() -> Result<()> {
    Ok(())
}

#[cfg(not(feature = "mp4forge"))]
fn validate_mp4forge_decrypt_feature() -> Result<()> {
    Err(Error::config(
        "mp4forge decryption requires the mp4forge feature",
    ))
}

async fn validate_runtime_tool_path(path: &Path, name: &str) -> Result<()> {
    if tokio::fs::metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_file())
    {
        return Ok(());
    }
    Err(Error::config(format!(
        "{name} runtime tool path does not exist: {}",
        path.display()
    )))
}

pub(crate) async fn find_runtime_tool(names: &[&str]) -> Option<PathBuf> {
    find_runtime_tool_in_dirs(names, &runtime_tool_search_dirs()).await
}

async fn find_runtime_tool_in_dirs(names: &[&str], directories: &[PathBuf]) -> Option<PathBuf> {
    for directory in directories {
        for name in names {
            for file_name in runtime_tool_file_names(name) {
                let path = directory.join(file_name);
                if tokio::fs::metadata(&path)
                    .await
                    .is_ok_and(|metadata| metadata.is_file())
                {
                    return Some(path);
                }
            }
        }
    }
    None
}

fn runtime_tool_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(current) = env::current_dir() {
        dirs.push(current);
    }
    if let Ok(current_exe) = env::current_exe()
        && let Some(parent) = current_exe.parent()
        && !parent.as_os_str().is_empty()
    {
        dirs.push(parent.to_path_buf());
    }
    if let Some(path) = env::var_os("PATH") {
        dirs.extend(env::split_paths(&path));
    }
    dirs
}

fn runtime_tool_file_names(name: &str) -> Vec<String> {
    if cfg!(windows) && !name.to_ascii_lowercase().ends_with(".exe") {
        vec![format!("{name}.exe")]
    } else {
        vec![name.to_string()]
    }
}

fn apply_live_runtime_option_effects(options: &mut DownloadOptions, streams: &[Stream]) {
    let effects = live_option_effects(options, streams);
    if effects.concurrent_download {
        options.concurrent_download = true;
    }
    if effects.mp4_real_time_decryption {
        options.mp4_real_time_decryption = true;
    }
    options.live_fix_vtt_by_audio = effects.live_fix_vtt_by_audio;
}

fn live_streams_need_fmp4_binary_merge(streams: &[Stream]) -> bool {
    streams.iter().any(|stream| {
        stream.media_type != Some(MediaType::Subtitles)
            && stream
                .playlist
                .as_ref()
                .is_some_and(|playlist| playlist.media_init.is_some())
    })
}

fn seed_live_states(
    streams: &mut [Stream],
    states: &mut [LiveStreamState],
    extractor_is_hls: bool,
    record_limit: Option<Duration>,
    events: &mut Vec<ProgressEvent>,
) -> Result<()> {
    for (stream_index, (stream, state)) in streams.iter_mut().zip(states).enumerate() {
        let mut refresh = filter_recording(stream, state, extractor_is_hls, record_limit)?;
        state.record_limit_reached |= !stream_is_live(stream);
        annotate_live_refresh_events(&mut refresh.events, stream, stream_index, false, None);
        events.extend(refresh.events);
    }
    Ok(())
}

fn record_live_downloaded_durations(
    streams: &[Stream],
    states: &mut [LiveStreamState],
    events: &mut Vec<ProgressEvent>,
) {
    for (stream_index, (stream, state)) in streams.iter().zip(states.iter_mut()).enumerate() {
        let segments = stream_media_segments(stream);
        add_recorded_duration(state, &segments);
        let (recorded_segments, total_segments) = live_display_segment_counts(stream, state);
        events.push(ProgressEvent::LiveRefresh {
            stream_id: Some(live_stream_task_id(stream, stream_index)),
            label: Some(stream_short_label(stream)),
            refreshed_duration: state.refreshed_duration(),
            recorded_duration: state.recorded_duration(),
            recorded_segments,
            total_segments,
            is_waiting: recorded_segments >= total_segments,
            recorded_size: None,
        });
    }
}

fn live_display_segment_counts(stream: &Stream, state: &LiveStreamState) -> (u64, u64) {
    let init_count = u64::from(
        stream
            .playlist
            .as_ref()
            .is_some_and(|playlist| playlist.media_init.is_some()),
    );
    (
        state.recorded_segments.saturating_add(init_count),
        state.refreshed_segments.saturating_add(init_count),
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct HlsClock {
    origin_ms: i64,
    decode_ms: Option<i64>,
    duration_ms: i64,
    local_start_ms: i64,
}

async fn hls_subtitle_clocks(
    timeline: Option<&crate::vod::VodTimeline>,
    streams: &[Stream],
    results: &[StreamDownloadResult],
    options: &DownloadOptions,
    cancel: &CancellationToken,
) -> Result<Option<BTreeMap<usize, HlsClock>>> {
    if !options.auto_subtitle_fix
        || !streams.iter().any(|s| {
            s.media_type == Some(MediaType::Subtitles) && should_format_raw_webvtt_subtitle(s)
        })
    {
        return Ok(None);
    }
    let mut clocks = BTreeMap::new();
    let media = streams
        .iter()
        .zip(results)
        .filter(|(s, _)| s.media_type != Some(MediaType::Subtitles))
        .min_by_key(|(s, _)| s.media_type == Some(MediaType::Audio));
    let Some((stream, result)) = media else {
        return Ok((options.custom_range.is_some()
            || !options.vod_drop_parts.is_empty()
            || !options.ad_keywords.is_empty())
        .then_some(clocks));
    };
    let Some(p) = stream.playlist.as_ref() else {
        return Ok(None);
    };
    let mut init = p.media_init.as_ref();
    let mut init_idx = 0;
    let mut pos = usize::from(init.is_some());
    for (ordinal, part) in p.media_parts.iter().enumerate() {
        cancel.check()?;
        let Some(first) = part.media_segments.first() else {
            continue;
        };
        let section = p.section(first.index);
        let id = section.map_or(ordinal, |s| s.id);
        if let Some(section) = section
            && init != section.init.as_ref()
        {
            init = section.init.as_ref();
            init_idx = pos;
            pos += usize::from(init.is_some());
        }
        let duration_ms = (part.total_duration() * 1000.).round() as i64;
        if let Some(clock) = clocks.get_mut(&id) {
            clock.duration_ms = clock.duration_ms.saturating_add(duration_ms);
        } else if let Some(path) = result.files.get(pos) {
            let mut paths = Vec::new();
            if init.is_some()
                && let Some(map) = result.files.get(init_idx)
            {
                paths.push(map.clone());
            }
            paths.push(path.clone());
            let cached = if pos == 0 {
                result.media_infos.iter().find_map(|m| m.start_time_millis)
            } else {
                None
            };
            let probe = if cached.is_some() {
                cached
            } else {
                probe_hls_pts(&paths, options).await
            };
            let decode_ms = if let [init, media] = paths.as_slice() {
                let (init, media) = (init.clone(), media.clone());
                tokio::task::spawn_blocking(move || crate::fragment::decode_anchor(&init, &media))
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            if let Some(origin_ms) = probe.or(decode_ms) {
                clocks.insert(
                    id,
                    HlsClock {
                        origin_ms,
                        decode_ms,
                        duration_ms,
                        local_start_ms: p
                            .segment_time(first.index)
                            .map_or(0, |(t, _)| (t * 1000.).round() as i64),
                    },
                );
            }
        }
        pos += part.media_segments.len();
    }
    if let Some(timeline) = timeline {
        for (id, clock) in &mut clocks {
            if let Some(duration) = timeline.duration(*id) {
                clock.duration_ms = duration;
            }
        }
    }
    // Preserve the subtitle track when a media timestamp is unavailable.
    Ok((!clocks.is_empty()).then_some(clocks))
}

async fn probe_hls_pts(paths: &[PathBuf], options: &DownloadOptions) -> Option<i64> {
    let binary = options
        .ffmpeg_binary_path
        .as_deref()
        .unwrap_or(Path::new("ffmpeg"));
    let input = crate::concat::Input::serve(paths).await.ok()?;
    let mut probe = Command::new(binary);
    probe
        .kill_on_drop(true)
        .args(["-hide_banner", "-nostdin", "-i", &input.url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let out = tokio::time::timeout(Duration::from_secs(10), probe.output())
        .await
        .ok()?
        .ok()?;
    let text = String::from_utf8_lossy(&out.stderr);
    text.contains("start: ")
        .then(|| parse_ffmpeg_start_ms(&text))
}

async fn probe_live_audio_start_ms(
    streams: &[Stream],
    results: &[StreamDownloadResult],
    options: &DownloadOptions,
) -> Result<Option<i64>> {
    if !options.live_fix_vtt_by_audio {
        return Ok(None);
    }
    let Some((stream, result)) = streams
        .iter()
        .zip(results.iter())
        .find(|(stream, _)| stream.media_type == Some(MediaType::Audio))
    else {
        return Ok(None);
    };
    let Some(path) = first_media_file_for_probe(stream, result) else {
        return Ok(None);
    };
    let binary = options
        .ffmpeg_binary_path
        .clone()
        .unwrap_or_else(|| PathBuf::from("ffmpeg"));
    probe_ffmpeg_start_ms(&binary, path).await.map(Some)
}

fn first_media_file_for_probe<'a>(
    stream: &Stream,
    result: &'a StreamDownloadResult,
) -> Option<&'a Path> {
    let offset = usize::from(
        stream
            .playlist
            .as_ref()
            .is_some_and(|playlist| playlist.media_init.is_some()),
    );
    result
        .files
        .get(offset)
        .or_else(|| result.files.first())
        .map(PathBuf::as_path)
}

async fn probe_ffmpeg_start_ms(binary: &Path, file: &Path) -> Result<i64> {
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new(binary)
            .kill_on_drop(true)
            .arg("-hide_banner")
            .arg("-i")
            .arg(file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output(),
    )
    .await
    .map_err(|_| Error::live("audio probe timed out"))??;
    Ok(parse_ffmpeg_start_ms(&String::from_utf8_lossy(
        &output.stderr,
    )))
}

fn parse_ffmpeg_start_ms(output: &str) -> i64 {
    output
        .lines()
        .find_map(|line| {
            let start = line.find("start: ")? + "start: ".len();
            let value = line.get(start..)?.split(',').next()?.trim();
            crate::media_info::parse_seconds_to_millis(value)
        })
        .unwrap_or_default()
}

async fn apply_media_info_decisions(
    streams: &mut [Stream],
    results: &mut [StreamDownloadResult],
    options: &mut DownloadOptions,
    source_kind: LoadedSourceKind,
    save_dir: &Path,
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
) -> Result<()> {
    let ffmpeg = options
        .ffmpeg_binary_path
        .clone()
        .ok_or_else(|| Error::config("ffmpeg runtime tool was not found"))?;
    let mut supports_dv = None;
    for (index, (stream, result)) in streams.iter_mut().zip(results.iter_mut()).enumerate() {
        let media_infos = if result.media_infos.is_empty() {
            probe_download_media_info(stream, result, source_kind, &ffmpeg).await?
        } else {
            result.media_infos.clone()
        };
        if !media_infos.is_empty() && result.media_infos.is_empty() {
            push_media_info_log(
                events,
                log_plan,
                options.log_level,
                Some(result.stream_id.clone()),
                &media_infos,
            )
            .await;
        }
        if supports_dv.is_none() && media_infos.iter().any(|i| i.dolby_vision) {
            supports_dv = Some(crate::media_info::supports_dolby_vision(&ffmpeg).await);
        }
        apply_change_spec_info(
            stream,
            result,
            options,
            &media_infos,
            supports_dv.unwrap_or(false),
            events,
        );
        result.media_infos = media_infos;
        result.output_path = planned_output_path(save_dir, stream, index, options);
    }
    reserve_unique_output_paths(streams, results);
    Ok(())
}

fn reserve_unique_output_paths(streams: &[Stream], results: &mut [StreamDownloadResult]) {
    let mut reserved = HashSet::new();
    for (stream, result) in streams.iter().zip(results.iter_mut()) {
        result.output_path =
            handle_file_collision_with_reserved(&result.output_path, stream, &reserved);
        reserved.insert(result.output_path.clone());
    }
}

async fn probe_download_media_info(
    stream: &Stream,
    result: &StreamDownloadResult,
    source_kind: LoadedSourceKind,
    ffmpeg: &Path,
) -> Result<Vec<MediaInfo>> {
    let Some(path) = media_info_probe_file(stream, result, source_kind) else {
        return Ok(Vec::new());
    };
    probe_ffmpeg_media_infos(ffmpeg, path).await
}

fn media_info_probe_file<'a>(
    stream: &Stream,
    result: &'a StreamDownloadResult,
    source_kind: LoadedSourceKind,
) -> Option<&'a Path> {
    if source_kind != LoadedSourceKind::Mss
        && stream
            .playlist
            .as_ref()
            .is_some_and(|playlist| playlist.media_init.is_some())
    {
        return result.files.first().map(PathBuf::as_path);
    }
    first_media_file_for_probe(stream, result)
}

fn apply_change_spec_info(
    stream: &mut Stream,
    result: &mut StreamDownloadResult,
    options: &mut DownloadOptions,
    media_infos: &[MediaInfo],
    supports_dv: bool,
    events: &mut Vec<ProgressEvent>,
) {
    if media_infos.is_empty() {
        return;
    }
    let legacy_dv = !supports_dv && media_infos.iter().any(|info| info.dolby_vision);
    if legacy_dv && !options.binary_merge {
        options.binary_merge = true;
        result.binary_merge_required = true;
        events.push(ProgressEvent::Warning {
            message: "Dolby Vision content is detected, binary merging is automatically enabled"
                .to_string(),
        });
    }
    if legacy_dv
        && options
            .mux_after_done
            .as_ref()
            .is_some_and(|mux| mux.muxer == MuxerKind::Ffmpeg)
    {
        options.mux_after_done = None;
        events.push(ProgressEvent::Warning {
            message: "Dolby Vision content is detected, mux after done is automatically disabled"
                .to_string(),
        });
    }
    if media_infos
        .iter()
        .filter(|info| info.media_type.as_deref() == Some("Audio"))
        .all(|info| {
            info.base_info
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase()
                .contains("aac")
        })
    {
        result.use_aac_filter = true;
    }
    if media_infos
        .iter()
        .all(|info| info.media_type.as_deref() == Some("Audio"))
    {
        stream.media_type = Some(MediaType::Audio);
    } else if media_infos
        .iter()
        .all(|info| info.media_type.as_deref() == Some("Subtitle"))
    {
        stream.media_type = Some(MediaType::Subtitles);
        if stream
            .extension
            .as_deref()
            .is_none_or(|extension| extension.eq_ignore_ascii_case("ts"))
        {
            stream.extension = Some("vtt".to_string());
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn download_live_refreshes(
    feed: Option<&mut refresh::Feed>,
    base_streams: &[Stream],
    states: &mut [LiveStreamState],
    initial_results: &[StreamDownloadResult],
    mut cleanup: Option<&mut cleanup::OwnedFiles>,
    request: &DownloadRequest,
    live_pipe_session: Option<&mut LivePipeMuxSession>,
    live_audio_start_ms: Option<i64>,
    events: &mut Vec<ProgressEvent>,
    emitted: &mut usize,
) -> Result<()> {
    if states.is_empty() || states.iter().all(|state| state.record_limit_reached) {
        return Ok(());
    }
    let output_paths = initial_results
        .iter()
        .map(|result| result.output_path.clone())
        .collect::<Vec<_>>();
    let pipe_indexes = live_pipe_indexes(base_streams);
    let mut live_pipe_session = live_pipe_session;
    emit_new_progress_events(events, request.progress_callback.as_ref(), emitted)?;
    let checkpoint = events.len();
    let Some(feed) = feed else { return Ok(()) };
    let mut last_new = Instant::now();
    while states.iter().any(|state| !state.record_limit_reached) {
        request.cancellation_token.check()?;
        let idle = request.options.live_idle_timeout;
        let remaining = || idle.map(|d| d.saturating_sub(last_new.elapsed()));
        let refresh = request.cancellation_token.until_cancelled(feed.next());
        let next = if let Some(limit) = remaining() {
            match tokio::time::timeout(limit, refresh).await {
                Ok(result) => result??,
                Err(_) => {
                    events.push(ProgressEvent::Log {
                        level: LogLevel::Info,
                        message: "Live idle timeout reached".into(),
                    });
                    break;
                }
            }
        } else {
            refresh.await??
        };
        let mut next = next;
        events.truncate(checkpoint);
        *emitted = checkpoint;
        events.append(&mut next.events);
        emit_new_progress_events(events, request.progress_callback.as_ref(), emitted)?;
        for (state, updated) in states.iter_mut().zip(next.states) {
            state.advance_window(updated);
        }
        if next.jobs.is_empty() {
            continue;
        }
        let download = request
            .cancellation_token
            .until_cancelled(next.jobs.join_next());
        let job = if let Some(limit) = remaining() {
            tokio::time::timeout(limit, download)
                .await
                .map_err(|_| Error::live("live idle timeout while downloading media"))??
        } else {
            download.await?
        };
        let (mut downloaded, mut progress) = job
            .ok_or_else(|| Error::live("missing live media batch"))?
            .map_err(|_| Error::live("live media batch stopped"))??;
        // Snapshots may have been queued before a previous batch was written.
        for event in &mut progress {
            if let ProgressEvent::LiveRefresh {
                stream_id: Some(id),
                recorded_duration,
                recorded_segments,
                total_segments,
                ..
            } = event
                && let Some(item) = downloaded
                    .iter()
                    .find(|item| live_stream_task_id(&item.stream, item.stream_index) == *id)
                && let Some(state) = states.get(item.stream_index)
            {
                *recorded_duration = state.recorded_duration();
                (*recorded_segments, *total_segments) =
                    live_display_segment_counts(&item.stream, state);
            }
        }
        events.append(&mut progress);
        for batch in &mut downloaded {
            if let Some(path) = output_paths.get(batch.stream_index) {
                batch.result.output_path = path.clone();
            }
        }
        if let Some(session) = live_pipe_session.as_deref_mut() {
            stream_indexed_downloads_to_live_pipe(
                &downloaded,
                &request.options,
                true,
                live_audio_start_ms,
                events,
                session,
                &pipe_indexes,
                &request.cancellation_token,
            )
            .await?;
        } else {
            append_live_refresh_downloads(
                &downloaded,
                &request.options,
                live_audio_start_ms,
                events,
                &request.cancellation_token,
            )
            .await?;
        }
        if let Some(files) = &mut cleanup {
            for item in &downloaded {
                files.track(&item.result);
            }
        }
        record_live_downloaded_indexed(&downloaded, states, events);
        emit_new_progress_events(events, request.progress_callback.as_ref(), emitted)?;
        last_new = Instant::now();
        if states.iter().all(|state| state.record_limit_reached) {
            break;
        }
    }
    Ok(())
}

struct LiveQueuedSegments {
    stream_index: usize,
    timeout: Duration,
    stream: Stream,
    events: Vec<ProgressEvent>,
}

struct LiveDownloadedBatch {
    stream_index: usize,
    stream: Stream,
    result: StreamDownloadResult,
}

#[allow(clippy::too_many_arguments)]
async fn download_live_batches(
    batches: &mut [LiveQueuedSegments],
    request: &DownloadRequest,
    source_kind: LoadedSourceKind,
    dirs: &WorkDirectories,
    headers: &BTreeMap<String, String>,
    http_client: &reqwest::Client,
    events: &mut Vec<ProgressEvent>,
    recovery: &crate::live::recovery::Recovery,
) -> Result<Vec<LiveDownloadedBatch>> {
    let shared_events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut realtime_hooks = realtime_decrypt_hooks(&request.options, &request.cancellation_token);
    realtime_hooks.recovery = Some(recovery.clone());
    let mut handles = tokio::task::JoinSet::new();
    let mut queue = batches.iter();
    let mut downloaded = Vec::new();
    loop {
        while handles.len() < crate::ResourceLimits::default().max_concurrent_streams {
            let Some(batch) = queue.next() else {
                break;
            };
            let scheduler = DownloadScheduler::new();
            let stream = batch.stream.clone();
            let stream_index = batch.stream_index;
            let dirs = dirs.clone();
            let options = request.options.clone();
            let headers = headers.clone();
            let http_client = http_client.clone();
            let events = Arc::clone(&shared_events);
            let emitter = DownloadEventEmitter::default().with_live_timeout(batch.timeout);
            let hooks = realtime_hooks.clone();
            handles.spawn(async move {
                let mut local_events = Vec::new();
                let result = scheduler
                    .download_stream_with_http_client_and_hooks(
                        &stream,
                        stream_index,
                        &dirs.temp_root,
                        &dirs.save_dir,
                        &options,
                        &headers,
                        source_kind == LoadedSourceKind::Mss,
                        &mut local_events,
                        &http_client,
                        &emitter,
                        &hooks,
                    )
                    .await;
                if let Ok(mut guard) = events.lock() {
                    guard.extend(local_events);
                }
                result.map(|result| LiveDownloadedBatch {
                    stream_index,
                    stream,
                    result,
                })
            });
        }
        let Some(joined) = handles.join_next().await else {
            break;
        };
        match joined {
            Ok(Ok(mut batch)) => {
                recovery.remove_missing(batch.stream_index, &mut batch.stream);
                downloaded.push(batch);
            }
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(Error::http("live download worker failed")),
        }
    }
    if let Ok(mut guard) = shared_events.lock() {
        events.append(&mut guard);
    }
    downloaded.sort_by_key(|batch| batch.stream_index);
    Ok(downloaded)
}

fn record_live_downloaded_indexed(
    downloaded: &[LiveDownloadedBatch],
    states: &mut [LiveStreamState],
    events: &mut Vec<ProgressEvent>,
) {
    for item in downloaded {
        let Some(state) = states.get_mut(item.stream_index) else {
            continue;
        };
        let segments = stream_media_segments(&item.stream);
        add_recorded_duration(state, &segments);
        let (recorded_segments, total_segments) = live_display_segment_counts(&item.stream, state);
        events.push(ProgressEvent::LiveRefresh {
            stream_id: Some(item.result.stream_id.clone()),
            label: Some(stream_short_label(&item.stream)),
            refreshed_duration: state.refreshed_duration(),
            recorded_duration: state.recorded_duration(),
            recorded_segments,
            total_segments,
            is_waiting: recorded_segments >= total_segments,
            recorded_size: None,
        });
    }
}

async fn refresh_live_streams(
    streams: &mut [Stream],
    source_kind: LoadedSourceKind,
    request: &DownloadRequest,
    config: &mut ParserConfig,
    transport: &DefaultHttpClient,
    limit: Duration,
) -> Result<()> {
    match source_kind {
        LoadedSourceKind::Hls => hls_parser_for_transport(transport)
            .refresh_live_playlists(streams, config, limit)
            .await
            .map(|_| ()),
        LoadedSourceKind::Dash => {
            let loaded =
                reload_live_manifest(source_kind, request, config, transport, limit).await?;
            DashParser::new().refresh_streams(streams, &loaded.text, &loaded.final_url, config)
        }
        LoadedSourceKind::Mss => {
            let loaded =
                reload_live_manifest(source_kind, request, config, transport, limit).await?;
            MssParser::new().refresh_streams(streams, &loaded.text, &loaded.final_url, config)
        }
        LoadedSourceKind::Iptv | LoadedSourceKind::HttpLiveTs => Ok(()),
        LoadedSourceKind::BinaryData => Ok(()),
    }
}

async fn reload_live_manifest(
    expected_kind: LoadedSourceKind,
    request: &DownloadRequest,
    config: &mut ParserConfig,
    transport: &DefaultHttpClient,
    limit: Duration,
) -> Result<crate::source::LoadedSource> {
    let original_url = config.original_url.clone();
    let current_url = if config.url.is_empty() {
        request.input.clone()
    } else {
        config.url.clone()
    };
    let loader = source_loader_for_transport(transport);
    match crate::live::refresh_request(Some(limit), loader.load_source(&current_url, config))
        .await?
    {
        Ok(loaded) => {
            if !original_url.is_empty() {
                config.original_url = original_url;
            }
            ensure_loaded_kind(expected_kind, loaded)
        }
        Err(first_error) if !original_url.is_empty() && original_url != current_url => {
            let loaded = crate::live::refresh_request(
                Some(limit),
                loader.load_source(&original_url, config),
            )
            .await?
            .map_err(|_| first_error)?;
            config.original_url = original_url;
            ensure_loaded_kind(expected_kind, loaded)
        }
        Err(error) => Err(error),
    }
}

fn ensure_loaded_kind(
    expected_kind: LoadedSourceKind,
    loaded: crate::source::LoadedSource,
) -> Result<crate::source::LoadedSource> {
    if loaded.kind == expected_kind {
        Ok(loaded)
    } else {
        Err(Error::live("live refresh source kind changed"))
    }
}

async fn wait_for_live_refresh(
    wait_seconds: u32,
    cancellation_token: &crate::cancellation::CancellationToken,
) -> Result<()> {
    let wait = Duration::from_secs(u64::from(wait_seconds.max(1)));
    cancellation_token
        .until_cancelled(tokio::time::sleep(wait))
        .await
}

async fn append_live_refresh_downloads(
    batches: &[LiveDownloadedBatch],
    options: &DownloadOptions,
    live_audio_start_ms: Option<i64>,
    events: &mut Vec<ProgressEvent>,
    cancellation_token: &CancellationToken,
) -> Result<()> {
    for batch in batches {
        let stream = &batch.stream;
        let result = &batch.result;
        if !options.live_real_time_merge {
            continue;
        }
        decrypt_stream_files(stream, result, options, events, cancellation_token).await?;
        if result.files.is_empty() {
            continue;
        }
        if options.skip_merge {
            for path in &result.files {
                events.push(ProgressEvent::OutputArtifact(OutputArtifact::new(
                    path.clone(),
                )));
            }
            continue;
        }
        if should_format_subtitle(stream, options) {
            events.push(ProgressEvent::MergeProgress {
                stream_id: Some(result.stream_id.clone()),
                message: "appending refreshed live segments".to_string(),
            });
            append_live_subtitle_refresh(
                stream,
                result,
                options,
                SubtitleTimingContext {
                    is_live_session: true,
                    live_audio_start_ms,
                    hls: None,
                    timeline: None,
                },
                events,
            )
            .await?;
            events.push(ProgressEvent::OutputArtifact(OutputArtifact::new(
                result.output_path.clone(),
            )));
            continue;
        }
        events.push(ProgressEvent::MergeProgress {
            stream_id: Some(result.stream_id.clone()),
            message: "appending refreshed live segments".to_string(),
        });
        // Live batches are independently initialized. Header consolidation
        // belongs to the VOD join, which also rewrites fragment timestamps.
        cancellation_token
            .until_cancelled(append_files(&result.files, &result.output_path))
            .await??;
        events.push(ProgressEvent::OutputArtifact(OutputArtifact::new(
            result.output_path.clone(),
        )));
    }
    Ok(())
}

async fn append_files(files: &[PathBuf], output_path: &Path) -> Result<()> {
    if let Some(parent) = output_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut output = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true) // The staged prefix, if present, was validated against the server.
        .open(output_path)
        .await?;
    for file in files {
        let mut input = tokio::fs::File::open(file).await?;
        tokio::io::copy(&mut input, &mut output).await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn execute_iptv(
    loaded: &crate::source::LoadedSource,
    request: &DownloadRequest,
    config: &ParserConfig,
    session_http_client: &reqwest::Client,
    dirs: &WorkDirectories,
    log_plan: &LogFilePlan,
    mut events: Vec<ProgressEvent>,
    mut emitted_event_count: usize,
) -> Result<Vec<ProgressEvent>> {
    let opts = &request.options;
    let progress_callback = &request.progress_callback;
    let channels = crate::iptv::parse(&loaded.text, &loaded.final_url, config)?;
    if opts.sub_only
        || !opts.select_audio.is_empty()
        || !opts.select_subtitle.is_empty()
        || request.stream_selector == StreamSelector::SubtitlesOnly
    {
        return Err(Error::config("IPTV selection requires a video filter"));
    }
    let available = apply_drop_filter_list(channels.clone(), &opts.drop_video)?;
    let chosen = match &request.stream_selector {
        StreamSelector::ExplicitIds(ids) => available
            .into_iter()
            .filter(|s| ids.iter().any(|id| stream_matches_id(s, id)))
            .collect(),
        StreamSelector::Auto => available.into_iter().take(1).collect(),
        _ if opts.auto_select => available.into_iter().take(1).collect(),
        _ if !opts.select_video.is_empty() => {
            crate::selection::apply_keep_filters_to_group(&available, &opts.select_video)?
        }
        _ => select_streams_interactively(&available, request).await?,
    };
    if chosen.is_empty() {
        return Err(Error::config("no IPTV channels selected"));
    }
    if opts.write_meta_json {
        write_source_sidecars(&dirs.temp_root, &loaded.raw_files, &channels).await?;
        write_raw_files(
            &BTreeMap::from([("meta_selected.json".into(), streams_metadata_json(&chosen))]),
            &dirs.temp_root,
        )
        .await?;
    }
    events.push(ProgressEvent::ManifestParsed {
        stream_count: channels.len(),
    });
    push_extracted_stream_logs(&mut events, log_plan, opts.log_level, &channels).await;
    for stream in &chosen {
        events.push(ProgressEvent::StreamSelected {
            stream_id: stream_identity(stream),
        });
    }
    push_selected_stream_logs(&mut events, log_plan, opts.log_level, &chosen).await;
    emit_new_progress_events(
        &events,
        progress_callback.as_ref(),
        &mut emitted_event_count,
    )?;
    if !opts.skip_download {
        let count = chosen.len();
        let mut tasks = tokio::task::JoinSet::<Result<Vec<ProgressEvent>>>::new();
        if chosen.iter().any(|s| !is_http_url(&s.url)) {
            return Err(Error::config(
                "IPTV recording requires HTTP or HTTPS channels",
            ));
        }
        let mut failure = None;
        let mut reserved = HashSet::new();
        let mut collect =
            |joined: std::result::Result<Result<Vec<ProgressEvent>>, tokio::task::JoinError>| {
                match joined.unwrap_or_else(|_| Err(Error::live("IPTV recording worker failed"))) {
                    Ok(results) => events.extend(results),
                    Err(error) => {
                        failure.get_or_insert(error);
                    }
                }
            };
        for (i, stream) in chosen.into_iter().enumerate() {
            request.cancellation_token.check()?;
            if tasks.len()
                >= if opts.thread_count == -1 {
                    crate::ResourceLimits::default().max_concurrent_streams
                } else {
                    (opts.thread_count as usize)
                        .min(crate::ResourceLimits::default().max_concurrent_streams)
                }
                && let Some(joined) = tasks.join_next().await
            {
                collect(joined);
            }
            let client = session_http_client.clone();
            let job = request.clone();
            let name = if let Some(pattern) =
                opts.save_pattern.as_ref().filter(|s| !s.trim().is_empty())
            {
                format_save_pattern(pattern, &stream, opts.save_name.as_deref(), i)
            } else {
                match (&opts.save_name, &stream.name) {
                    (Some(base), Some(channel)) if count > 1 => format!("{base}.{channel}"),
                    (Some(base), _) => base.clone(),
                    (_, Some(channel)) => channel.clone(),
                    _ => format!("channel-{}", i + 1),
                }
            };
            let output = direct::live_path(&dirs.save_dir, &name, &stream, &reserved);
            reserved.insert(output.clone());
            let dirs = dirs.clone();
            let log = log_plan.clone();
            let mut headers = config.headers.clone();
            if is_http_url(&loaded.final_url) {
                crate::http::redirect_headers(
                    &mut headers,
                    &loaded.final_url,
                    &stream.url,
                    &mut 0,
                )?;
            }
            tasks.spawn(async move {
                let mut emitted = 0;
                let results = record_http_stream(
                    &client,
                    &job,
                    stream,
                    LoadedSourceKind::HttpLiveTs,
                    None,
                    Some(output),
                    &mut emitted,
                    &headers,
                    &dirs,
                    Vec::new(),
                    &log,
                )
                .await?;
                emit_new_progress_events(&results, job.progress_callback.as_ref(), &mut emitted)?;
                Ok::<_, Error>(results)
            });
        }
        while let Some(joined) = tasks.join_next().await {
            collect(joined);
        }
        if let Some(error) = failure {
            return Err(error);
        }
        emitted_event_count = events.len();
    }
    events.push(ProgressEvent::Finished { success: true });
    emit_new_progress_events(
        &events,
        progress_callback.as_ref(),
        &mut emitted_event_count,
    )?;

    Ok(events)
}

#[allow(clippy::too_many_arguments)]
async fn execute_http_live_ts(
    client: &reqwest::Client,
    request: &DownloadRequest,
    final_url: &str,
    kind: LoadedSourceKind,
    direct_input: Option<crate::http::DirectResponse>,
    emitted_event_count: &mut usize,
    headers: &BTreeMap<String, String>,
    dirs: &WorkDirectories,
    mut events: Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
) -> Result<Vec<ProgressEvent>> {
    let stream = direct_http_live_stream(final_url, final_url);
    events.push(ProgressEvent::ManifestParsed { stream_count: 1 });
    push_extracted_stream_logs(
        &mut events,
        log_plan,
        request.options.log_level,
        std::slice::from_ref(&stream),
    )
    .await;
    events.push(ProgressEvent::StreamSelected {
        stream_id: stream_identity(&stream),
    });
    push_selected_stream_logs(
        &mut events,
        log_plan,
        request.options.log_level,
        std::slice::from_ref(&stream),
    )
    .await;
    if request.options.write_meta_json {
        push_session_log(
            &mut events,
            log_plan,
            request.options.log_level,
            LogLevel::Warn,
            "Writing meta json",
        )
        .await;
        let mut selected_file = BTreeMap::new();
        selected_file.insert(
            "meta_selected.json".to_string(),
            streams_metadata_json(std::slice::from_ref(&stream)),
        );
        let _ = write_raw_files(&selected_file, &dirs.temp_root).await?;
    }
    if request.options.skip_download {
        events.push(ProgressEvent::Finished { success: true });
        return Ok(events);
    }
    push_save_name_log(
        &mut events,
        log_plan,
        request.options.log_level,
        request.options.save_name.as_deref(),
    )
    .await;
    let mut results = record_http_stream(
        client,
        request,
        stream,
        kind,
        direct_input,
        None,
        emitted_event_count,
        headers,
        dirs,
        events,
        log_plan,
    )
    .await?;
    results.push(ProgressEvent::Finished { success: true });
    Ok(results)
}

#[allow(clippy::too_many_arguments)]
async fn record_http_stream(
    client: &reqwest::Client,
    request: &DownloadRequest,
    stream: Stream,
    kind: LoadedSourceKind,
    direct_input: Option<crate::http::DirectResponse>,
    planned: Option<PathBuf>,
    emitted_event_count: &mut usize,
    headers: &BTreeMap<String, String>,
    dirs: &WorkDirectories,
    mut events: Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
) -> Result<Vec<ProgressEvent>> {
    let final_url = &stream.url;
    let incoming = match direct_input {
        Some(input) => input,
        None => direct::open(client, request, final_url, headers).await?,
    };
    let response = &incoming.response;
    let live = kind == LoadedSourceKind::HttpLiveTs && crate::transfer::length(response).is_none();
    if live && let Some(limit) = request.options.live_record_limit {
        push_session_log(
            &mut events,
            log_plan,
            request.options.log_level,
            LogLevel::Warn,
            format!(
                "Live recording duration limit: {}",
                format_duration_short_for_log(limit)
            ),
        )
        .await;
    }
    let output_path = planned.unwrap_or_else(|| {
        if live {
            let name = direct_http_live_save_name(&request.options, &stream, final_url, 0);
            direct::live_path(&dirs.save_dir, &name, &stream, &HashSet::new())
        } else {
            direct_output_path(response, &dirs.save_dir, &request.options, kind)
        }
    });
    if tokio::fs::try_exists(&output_path).await? {
        if !tokio::fs::metadata(&output_path).await?.is_file() {
            return Err(Error::config("direct output must be a file"));
        }
        events.push(ProgressEvent::Log {
            level: LogLevel::Info,
            message: "Output already exists, skipping download".into(),
        });
        return Ok(events);
    }
    let dir_name = direct_http_live_dir_name(&request.options, &stream, 0);
    let save_name = direct_http_live_save_name(&request.options, &stream, final_url, 0);
    push_session_log(
        &mut events,
        log_plan,
        request.options.log_level,
        LogLevel::Debug,
        format!(
            "dirName: {}; saveDir: {}; saveName: {}",
            dir_name,
            dirs.save_dir.display(),
            save_name
        ),
    )
    .await;
    push_session_log(
        &mut events,
        log_plan,
        request.options.log_level,
        LogLevel::Debug,
        format_request_headers_debug_message(headers),
    )
    .await;
    events.push(ProgressEvent::StreamTaskCreated {
        stream_id: stream_identity(&stream),
        label: stream_full_label(&stream),
    });
    events.push(ProgressEvent::SegmentQueued {
        stream_id: stream_identity(&stream),
        segment_index: 0,
    });
    events.push(ProgressEvent::SegmentStarted {
        stream_id: stream_identity(&stream),
        segment_index: 0,
    });
    tokio::fs::create_dir_all(&dirs.save_dir).await?;
    Box::pin(direct::transfer(
        client,
        request,
        &stream,
        headers,
        incoming,
        &output_path,
        live,
        &mut events,
        emitted_event_count,
    ))
    .await?;
    if let Ok(metadata) = tokio::fs::metadata(&output_path).await {
        push_session_log(
            &mut events,
            log_plan,
            request.options.log_level,
            LogLevel::Info,
            format!("File Size: {}", format_console_file_size(metadata.len())),
        )
        .await;
    }
    events.push(ProgressEvent::SegmentFinished {
        stream_id: stream_identity(&stream),
        segment_index: 0,
    });
    events.push(ProgressEvent::OutputArtifact(OutputArtifact::new(
        output_path,
    )));
    Ok(events)
}

async fn record_direct_to_file(
    mut reader: direct::Reader,
    request: &DownloadRequest,
    live: bool,
    stream: &Stream,
    staging: &crate::transfer::Transfer,
    events: &mut Vec<ProgressEvent>,
    emitted_event_count: &mut usize,
) -> Result<()> {
    let cancellation_token = &request.cancellation_token;
    let callback = request.progress_callback.as_ref();
    let total_bytes = staging.total;
    let output_path = staging.path()?;
    let limit = request.options.live_record_limit.filter(|_| live);
    let idle = request.options.live_idle_timeout.filter(|_| live);
    emit_new_progress_events(events, callback, emitted_event_count)?;
    let checkpoint = events.len();
    if let Some(parent) = output_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    cancellation_token.check()?;
    let mut output = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(true)
        .open(output_path)
        .await?;
    let started = Instant::now();
    let mut last_progress = started;
    let mut last_progress_bytes = staging.offset;
    let mut state = HttpLiveTsState {
        recording_size_bytes: staging.offset,
        ..Default::default()
    };
    let mut info_buffer = Vec::new();
    let mut service_info_emitted = false;
    loop {
        cancellation_token.check()?;
        let remaining = limit.map(|d| d.saturating_sub(started.elapsed()));
        let deadline = idle.into_iter().chain(remaining).min();
        let read = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return Err(Error::UserCancelled),
            _ = tokio::time::sleep(deadline.unwrap_or_default()), if deadline.is_some() => break,
            result = reader.chunk() => result,
        };
        let Some(chunk) = read? else {
            break;
        };
        let size = chunk.len();
        if live && !service_info_emitted && info_buffer.len() < 188 * 5000 {
            let remaining = (188 * 5000_usize).saturating_sub(info_buffer.len());
            info_buffer.extend_from_slice(&chunk[..size.min(remaining)]);
            if let Some(info) = parse_http_live_ts_service_info(&info_buffer) {
                events.push(ProgressEvent::LiveServiceInfo {
                    program_id: info.program_id,
                    service_provider: non_empty_string(info.service_provider),
                    service_name: non_empty_string(info.service_name),
                });
                service_info_emitted = true;
            }
        }
        tokio::io::AsyncWriteExt::write_all(&mut output, &chunk).await?;
        let elapsed = started.elapsed();
        update_http_live_ts_state(&mut state, size, elapsed, limit);
        if !live && let Some(rate) = request.options.max_speed.filter(|v| *v > 0) {
            let sent = state.recording_size_bytes.saturating_sub(staging.offset);
            let budget = Duration::try_from_secs_f64(sent as f64 / rate as f64)
                .map_err(|_| Error::config("invalid speed limit"))?;
            if budget > elapsed {
                tokio::time::sleep(budget - elapsed).await;
            }
        }
        emit_direct_progress(
            stream,
            events,
            &state,
            live,
            total_bytes,
            &mut last_progress,
            &mut last_progress_bytes,
            false,
        );
        emit_new_progress_events(events, callback, emitted_event_count)?;
        events.truncate(checkpoint);
        *emitted_event_count = checkpoint;
        if state.stop_requested {
            break;
        }
    }
    emit_direct_progress(
        stream,
        events,
        &state,
        live,
        total_bytes,
        &mut last_progress,
        &mut last_progress_bytes,
        true,
    );
    tokio::io::AsyncWriteExt::flush(&mut output).await?;
    if total_bytes.is_some_and(|expected| state.recording_size_bytes != expected) {
        return Err(Error::http("direct response length mismatch"));
    }
    emit_new_progress_events(events, callback, emitted_event_count)
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct HttpLiveTsServiceInfo {
    program_id: String,
    service_provider: String,
    service_name: String,
}

fn parse_http_live_ts_service_info(data: &[u8]) -> Option<HttpLiveTsServiceInfo> {
    let mut info = HttpLiveTsServiceInfo::default();
    for offset in 0..data.len().saturating_sub(188) {
        if data.get(offset) != Some(&0x47) || data.get(offset + 188) != Some(&0x47) {
            continue;
        }
        let packet = data.get(offset..offset + 188)?;
        let header = u32::from_be_bytes([packet[0], packet[1], packet[2], packet[3]]);
        let pid = (header & 0x1fff00) >> 8;
        let payload = packet.get(4..)?;
        if pid == 0 {
            if let Some(program_id) = read_be_u16(payload.get(9..11)?) {
                info.program_id = program_id.to_string();
            }
        } else if pid == 0x0011
            && payload.get(1) == Some(&0x42)
            && let Some(section_length) =
                read_be_u16(payload.get(2..4)?).map(|value| value & 0x0fff)
        {
            let section_len = usize::from(section_length);
            let section = payload.get(4..4 + section_len)?;
            let descriptor_root = section.get(8..)?;
            let descriptor_loop_length =
                usize::from(read_be_u16(descriptor_root.get(3..5)?)? & 0x0fff);
            let descriptors = descriptor_root.get(5..5 + descriptor_loop_length)?;
            let provider_len = usize::from(*descriptors.get(3)?);
            let provider_start = 4;
            let provider_end = provider_start + provider_len;
            let name_len = usize::from(*descriptors.get(provider_end)?);
            let name_start = provider_end + 1;
            let name_end = name_start + name_len;
            info.service_provider =
                String::from_utf8_lossy(descriptors.get(provider_start..provider_end)?).to_string();
            info.service_name =
                String::from_utf8_lossy(descriptors.get(name_start..name_end)?).to_string();
        }
        if !info.program_id.is_empty()
            && (!info.service_name.is_empty() || !info.service_provider.is_empty())
        {
            return Some(info);
        }
    }
    None
}

fn read_be_u16(bytes: &[u8]) -> Option<u16> {
    Some(u16::from_be_bytes([*bytes.first()?, *bytes.get(1)?]))
}

fn non_empty_string(value: String) -> Option<String> {
    if value.is_empty() { None } else { Some(value) }
}

#[allow(clippy::too_many_arguments)]
fn emit_direct_progress(
    stream: &Stream,
    events: &mut Vec<ProgressEvent>,
    state: &HttpLiveTsState,
    live: bool,
    total_bytes: Option<u64>,
    last_progress: &mut Instant,
    last_progress_bytes: &mut u64,
    force: bool,
) {
    let elapsed = last_progress.elapsed();
    if !force && elapsed < Duration::from_secs(1) {
        return;
    }
    let elapsed_secs = elapsed.as_secs().max(1);
    let bytes_delta = state
        .recording_size_bytes
        .saturating_sub(*last_progress_bytes);
    let display_size = state.recording_size_bytes;
    let display_speed = bytes_delta / elapsed_secs;
    *last_progress = Instant::now();
    *last_progress_bytes = state.recording_size_bytes;
    events.push(ProgressEvent::StreamProgress(crate::StreamProgress {
        stream_id: stream_identity(stream),
        downloaded_bytes: display_size,
        total_bytes,
        bytes_per_second: display_speed,
        completed_segments: u64::from(force),
        total_segments: Some(1),
        low_speed_count: 0,
    }));
    events.push(ProgressEvent::AggregateProgress(AggregateProgress {
        downloaded_bytes: display_size,
        total_bytes,
        bytes_per_second: display_speed,
    }));
    if !live {
        return;
    }
    let duration = Duration::from_secs(state.recording_duration_secs);
    events.push(ProgressEvent::LiveRefresh {
        stream_id: Some(stream_identity(stream)),
        label: Some(if stream.name.is_some() {
            stream_short_label(stream)
        } else {
            format!("Vid Kbps | {HTTP_LIVE_TS_MARKER}")
        }),
        refreshed_duration: duration,
        recorded_duration: duration,
        recorded_segments: 0,
        total_segments: 1,
        is_waiting: false,
        recorded_size: Some(display_size),
    });
}

fn format_console_file_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit_index = 0_usize;
    while value >= 1024.0 && unit_index + 1 < UNITS.len() {
        value /= 1024.0;
        unit_index += 1;
    }
    format!("{value:.2}{}", UNITS[unit_index])
}

fn direct_output_path(
    response: &reqwest::Response,
    dir: &Path,
    options: &DownloadOptions,
    kind: LoadedSourceKind,
) -> PathBuf {
    let disposition = response
        .headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let field = |key: &str| {
        disposition
            .split(';')
            .filter_map(|s| s.trim().split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(key))
            .map(|(_, v)| v.trim().trim_matches('"'))
            .filter(|v| !v.is_empty())
    };
    let source = field("filename*")
        .and_then(|s| s.splitn(3, '\'').nth(2))
        .map(crate::selection::percent_decode_lossy)
        .or_else(|| field("filename").map(str::to_owned))
        .or_else(|| {
            response
                .url()
                .path_segments()
                .and_then(|mut s| s.next_back())
                .map(crate::selection::percent_decode_lossy)
        })
        .unwrap_or_default();
    let suggested = source.rsplit(['/', '\\']).next().unwrap_or_default().trim();
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let fallback = match mime.as_str() {
        "audio/mp4" | "video/mp4" => "mp4",
        "video/mp2t" => "ts",
        _ if kind == LoadedSourceKind::HttpLiveTs => "ts",
        _ => "bin",
    };
    let suggested = valid_file_name(suggested, "_", true);
    let name = valid_file_name(
        options
            .save_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&suggested)
            .trim(),
        "_",
        true,
    );
    let path = Path::new(&name);
    let ext = path
        .extension()
        .or_else(|| Path::new(&suggested).extension())
        .and_then(|e| e.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback);
    let ext = if ext.len() > 31 { "bin" } else { ext };
    let mut stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .trim()
        .to_owned();
    if stem.is_empty() {
        stem = "download".into();
    }
    dir.join(crate::selection::bounded_name(
        &stem,
        &format!(".{ext}"),
        200,
    ))
}

fn direct_http_live_save_name(
    options: &DownloadOptions,
    stream: &Stream,
    input: &str,
    task_id: usize,
) -> String {
    if let Some(pattern) = &options.save_pattern
        && !pattern.trim().is_empty()
    {
        return format_save_pattern(pattern, stream, options.save_name.as_deref(), task_id);
    }
    if let Some(value) = options.save_name.as_ref().filter(|value| !value.is_empty()) {
        return format!(
            "{}.{}",
            valid_file_name(value, "_", false),
            stream.language.as_deref().unwrap_or_default()
        )
        .trim_end_matches('.')
        .to_string();
    }
    save_name_from_input(input, false)
}

fn direct_http_live_dir_name(options: &DownloadOptions, stream: &Stream, task_id: usize) -> String {
    let base_name = options
        .save_name
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(|value| valid_file_name(value, "_", false))
        .unwrap_or_else(|| "haki-dl".to_string());
    format!(
        "{}_{}_{}_{}_{}_{}",
        base_name,
        task_id,
        valid_file_name(stream.group_id.as_deref().unwrap_or_default(), "-", false),
        stream.codecs.as_deref().unwrap_or_default(),
        stream
            .bandwidth
            .map(|value| value.to_string())
            .unwrap_or_default(),
        stream.language.as_deref().unwrap_or_default()
    )
}

fn direct_http_live_stream(input: &str, original_url: &str) -> Stream {
    Stream {
        group_id: Some(HTTP_LIVE_TS_MARKER.to_string()),
        url: input.to_string(),
        original_url: original_url.to_string(),
        playlist: Some(crate::manifest::Playlist::default()),
        ..Stream::default()
    }
}

async fn write_source_sidecars(
    directory: &Path,
    raw_files: &BTreeMap<String, String>,
    raw_streams: &[Stream],
) -> Result<Vec<PathBuf>> {
    let mut files = raw_files.clone();
    files.insert(
        "meta.json".to_string(),
        crate::observability::raw_metadata_json(raw_streams),
    );
    write_raw_files(&files, directory).await
}

fn annotate_live_refresh_events(
    events: &mut [ProgressEvent],
    stream: &Stream,
    stream_index: usize,
    is_waiting: bool,
    recorded_size: Option<u64>,
) {
    let stream_id_value = live_stream_task_id(stream, stream_index);
    let label_value = stream_short_label(stream);
    for event in events {
        if let ProgressEvent::LiveRefresh {
            stream_id,
            label,
            is_waiting: event_is_waiting,
            recorded_size: event_recorded_size,
            ..
        } = event
        {
            if stream_id.is_none() {
                *stream_id = Some(stream_id_value.clone());
            }
            if label.is_none() {
                *label = Some(label_value.clone());
            }
            *event_is_waiting = is_waiting;
            *event_recorded_size = recorded_size;
        }
    }
}

fn live_stream_task_id(stream: &Stream, task_id: usize) -> String {
    if !stream.id.is_empty() {
        return stream.id.clone();
    }
    stream
        .group_id
        .clone()
        .unwrap_or_else(|| format!("stream-{task_id}"))
}

fn format_duration_short_for_log(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let hours = seconds / 3600;
    let minutes = (seconds / 60) % 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours:02}h{minutes:02}m{seconds:02}s")
    } else {
        format!("{minutes:02}m{seconds:02}s")
    }
}

fn prepare_work_directories(options: &DownloadOptions) -> Result<WorkDirectories> {
    let save_dir = match &options.save_dir {
        Some(path) => path.clone(),
        None => std::env::current_dir()?,
    };
    let temp_base = match &options.tmp_dir {
        Some(path) => path.clone(),
        None => std::env::current_dir()?,
    };
    let temp_name = options
        .save_name
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(|value| valid_file_name(value, "_", false))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "haki-dl".to_string());
    let temp_root = temp_base.join(crate::selection::bounded_name(&temp_name, "", 200));
    Ok(WorkDirectories {
        temp_root,
        save_dir,
    })
}

async fn parse_loaded_manifest(
    text: &str,
    kind: LoadedSourceKind,
    final_url: &str,
    config: &ParserConfig,
    transport: &DefaultHttpClient,
    request: &DownloadRequest,
) -> Result<Manifest> {
    match kind {
        LoadedSourceKind::Hls => {
            let o = &request.options;
            let prefer_first_audio_format = request.stream_selector == StreamSelector::Auto
                && !has_keep_filters(o)
                && o.drop_video.is_empty()
                && o.drop_audio.is_empty()
                && o.drop_subtitle.is_empty();
            let parsed = hls_parser_for_transport(transport)
                .parse_for_selection(text, final_url, config, prefer_first_audio_format)
                .await?;
            let warnings = if parsed.is_master {
                vec!["Master List detected, try parse all streams".to_string()]
            } else {
                Vec::new()
            };
            Ok(Manifest {
                extractor_type: Some(ExtractorType::Hls),
                source: Some(final_url.to_string()),
                is_live: parsed.streams.iter().any(stream_is_live),
                streams: parsed.streams,
                warnings,
            })
        }
        LoadedSourceKind::Dash => {
            let mut parsed = DashParser::new().parse_periods(
                text,
                final_url,
                config,
                std::time::SystemTime::now(),
            )?;
            // Keep each VOD representation intact until source positions and
            // exclusions have been resolved across the entire presentation.
            if parsed.is_dynamic || request.options.vod_list_parts {
                parsed.streams = crate::dash::plan_tracks(parsed.streams, parsed.is_dynamic);
            }
            Ok(Manifest {
                extractor_type: Some(ExtractorType::MpegDash),
                source: Some(final_url.to_string()),
                is_live: parsed.is_dynamic,
                streams: parsed.streams,
                warnings: Vec::new(),
            })
        }
        LoadedSourceKind::Mss => {
            let parsed = MssParser::new().parse(text, final_url, config)?;
            Ok(Manifest {
                extractor_type: Some(ExtractorType::Mss),
                source: Some(final_url.to_string()),
                is_live: parsed.is_live,
                streams: parsed.streams,
                warnings: parsed.warnings,
            })
        }
        LoadedSourceKind::Iptv | LoadedSourceKind::HttpLiveTs => Err(Error::live(
            "direct HTTP live TS execution requires the live recorder pipeline",
        )),
        LoadedSourceKind::BinaryData => Err(Error::compatibility("Input not supported")),
    }
}

fn selected_requires_playlist_fetch(kind: LoadedSourceKind, selected: &[Stream]) -> bool {
    selected.iter().any(|stream| stream.playlist.is_none())
        || matches!(kind, LoadedSourceKind::Dash | LoadedSourceKind::Mss)
}

fn needs_segment_metadata(filter: &crate::StreamFilter) -> bool {
    filter.segment_count_min.is_some()
        || filter.segment_count_max.is_some()
        || filter.playlist_duration_min.is_some()
        || filter.playlist_duration_max.is_some()
}

// Match only metadata available before reading an index. The final filters
// still run on the expanded, uncut representation before ranking.
fn dash_index_candidate(stream: &Stream, request: &DownloadRequest) -> Result<bool> {
    let o = &request.options;
    let kind = stream.media_type.unwrap_or(MediaType::Video);
    let (select, drop) = match kind {
        MediaType::Audio => (&o.select_audio, &o.drop_audio),
        MediaType::Subtitles => (&o.select_subtitle, &o.drop_subtitle),
        _ => (&o.select_video, &o.drop_video),
    };
    let matches = |filter: &crate::StreamFilter| {
        crate::selection::matching_streams(std::slice::from_ref(stream), filter)
            .map(|s| !s.is_empty())
    };
    for filter in drop {
        if filter.for_choice == "all" && !needs_segment_metadata(filter) && matches(filter)? {
            return Ok(false);
        }
    }
    match &request.stream_selector {
        StreamSelector::SubtitlesOnly => Ok(kind == MediaType::Subtitles),
        StreamSelector::Interactive if has_keep_filters(o) => {
            for filter in select {
                let metadata = crate::StreamFilter {
                    segment_count_min: None,
                    segment_count_max: None,
                    playlist_duration_min: None,
                    playlist_duration_max: None,
                    ..filter.clone()
                };
                if matches(&metadata)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        StreamSelector::ExplicitIds(ids) => Ok(ids.iter().any(|id| stream_matches_id(stream, id))),
        _ => Ok(true),
    }
}

async fn resolve_dash_period_indexes(
    streams: &mut [Stream],
    previous: &[Option<usize>],
    request: &DownloadRequest,
    transport: &DefaultHttpClient,
    config: &ParserConfig,
) -> Result<()> {
    let o = &request.options;
    fn period(s: &Stream) -> Option<(usize, &crate::manifest::DashPeriod)> {
        let section = s.playlist.as_ref()?.sections.get(&0)?;
        Some((section.id, section.period.as_ref()?))
    }
    let indexed = |s: &Stream| period(s).is_some_and(|(_, p)| p.index_range.is_some());
    if !streams.iter().any(indexed) {
        return Ok(());
    }
    let mut needed = vec![false; streams.len()];
    for (i, stream) in streams.iter().enumerate().rev() {
        let Some((id, p)) = period(stream) else {
            continue;
        };
        let overlaps = match &o.custom_range {
            Some(CustomRange::Time {
                start_seconds,
                end_seconds,
                ..
            }) => {
                p.start <= *end_seconds
                    && p.duration
                        .is_none_or(|d| d <= 0.0 || p.start + d > *start_seconds)
            }
            _ => true,
        };
        needed[i] |=
            overlaps && !o.vod_drop_parts.contains(&id) && dash_index_candidate(stream, request)?;
        // A segment cut still needs the counts of excluded predecessors.
        if needed[i]
            && matches!(o.custom_range, Some(CustomRange::Segment { .. }))
            && let Some(prev) = previous[i]
        {
            needed[prev] = true;
        }
    }
    let client = transport.async_client().await?;
    let parser = DashParser::new();
    let mut ends = Vec::with_capacity(streams.len());
    for ((stream, wanted), prev) in streams.iter_mut().zip(needed).zip(previous) {
        let start: i64 = prev.map_or(0, |i| ends[i]);
        let past_end = matches!(o.custom_range, Some(CustomRange::Segment {end_index,..}) if start > end_index);
        if wanted && !past_end && indexed(stream) {
            parser.resolve_period_index(stream, &client, config).await?;
        }
        ends.push(start.saturating_add(stream.segments_count() as i64));
    }
    Ok(())
}

fn exclude_dash_tracks(mut streams: Vec<Stream>, request: &DownloadRequest) -> Result<Vec<Stream>> {
    let o = &request.options;
    if !o.drop_video.is_empty() || !o.drop_audio.is_empty() || !o.drop_subtitle.is_empty() {
        let ordinal = |s: &Stream| {
            s.playlist
                .as_ref()?
                .sections
                .values()
                .next()
                .map(|sec| sec.id)
        };
        let mut retained = Vec::new();
        for period in streams.chunk_by(|a, b| ordinal(a) == ordinal(b)) {
            let (video, audio, subs) = split_stream_groups(period);
            for (group, drop) in [
                (video, &o.drop_video),
                (audio, &o.drop_audio),
                (subs, &o.drop_subtitle),
            ] {
                retained.extend(apply_drop_filter_list(group, drop)?);
            }
        }
        streams = retained;
    }
    if let StreamSelector::ExplicitIds(ids) = &request.stream_selector {
        streams.retain(|stream| ids.iter().any(|id| stream_matches_id(stream, id)));
    }
    Ok(streams)
}

fn plan_dash_vod(
    mut streams: Vec<Stream>,
    request: &DownloadRequest,
    labels: &crate::dash::TrackContext,
    range: Option<&crate::CustomRange>,
) -> Result<Vec<Stream>> {
    let o = &request.options;
    // A cut must not change count or duration filter eligibility. Only
    // surviving periods participate in compatibility checks and ranking.
    let clip = |tracks: &mut Vec<Stream>| {
        if let Some(range) = range {
            crate::vod::VodTimeline::cut_media(tracks, range);
            tracks.retain(|s| s.segments_count() > 0);
        }
    };
    if request.stream_selector != StreamSelector::Interactive || !has_keep_filters(o) {
        clip(&mut streams);
        let mut tracks = crate::dash::ranked_tracks(streams, "", labels);
        crate::dash::apply_dash_default_external_tracks(&mut tracks);
        return Ok(tracks);
    }

    // Match IDs, names and constraints on the original representations. A
    // faster incompatible rendition must not displace a valid continuation.
    let (video, audio, subs) = split_stream_groups(&streams);
    let mut selected = Vec::new();
    for (group, filters) in [
        (video, &o.select_video),
        (audio, &o.select_audio),
        (subs, &o.select_subtitle),
    ] {
        for filter in filters {
            let mut candidates = crate::selection::matching_streams(&group, filter)?;
            clip(&mut candidates);
            let choice = &filter.for_choice;
            let mut tracks = crate::dash::ranked_tracks(candidates, choice, labels);
            // Validate each explicit selection against its own surviving
            // candidates, before combining independently filtered tracks.
            if !choice.is_empty() && choice != "all" {
                crate::vod::prefer_complete_tracks(&mut tracks, labels);
                let ranked = crate::selection::apply_for_choice(tracks.clone(), choice);
                crate::vod::check_dash_coverage(&tracks, &ranked, labels)?;
                tracks = ranked;
            } else {
                crate::vod::check_dash_coverage(&tracks, &tracks, labels)?;
            }
            for track in tracks {
                if !selected.contains(&track) {
                    selected.push(track);
                }
            }
        }
    }
    crate::dash::apply_dash_default_external_tracks(&mut selected);
    Ok(selected)
}

fn filter_candidates(streams: &[Stream], request: &DownloadRequest) -> Result<Vec<Stream>> {
    let mut streams = streams.to_vec();
    order_streams(&mut streams);
    let (videos, audios, subtitles) = split_stream_groups(&streams);
    let o = &request.options;
    let mut filtered = Vec::new();
    for (group, drop, keep) in [
        (videos, &o.drop_video, &o.select_video),
        (audios, &o.drop_audio, &o.select_audio),
        (subtitles, &o.drop_subtitle, &o.select_subtitle),
    ] {
        let group = apply_drop_filter_list(group, drop)?;
        if request.stream_selector == StreamSelector::Interactive && has_keep_filters(o) {
            filtered.extend(crate::selection::apply_keep_filters_to_group(&group, keep)?);
        } else {
            filtered.extend(group);
        }
    }
    if let StreamSelector::ExplicitIds(ids) = &request.stream_selector {
        filtered.retain(|stream| ids.iter().any(|id| stream_matches_id(stream, id)));
    }
    Ok(filtered)
}

async fn select_streams(manifest: &Manifest, request: &DownloadRequest) -> Result<Vec<Stream>> {
    let filtered = if manifest.extractor_type == Some(ExtractorType::MpegDash) && !manifest.is_live
    {
        let mut streams = manifest.streams.clone();
        order_streams(&mut streams);
        streams
    } else {
        filter_candidates(&manifest.streams, request)?
    };
    Ok(match &request.stream_selector {
        StreamSelector::Interactive if has_keep_filters(&request.options) => filtered,
        StreamSelector::Interactive => select_streams_interactively(&filtered, request).await?,
        StreamSelector::Auto => auto_select_for_extractor(&filtered, manifest.extractor_type),
        StreamSelector::SubtitlesOnly => subtitle_only_streams(&filtered),
        StreamSelector::ExplicitIds(_) => filtered,
    })
}

fn split_stream_groups(streams: &[Stream]) -> (Vec<Stream>, Vec<Stream>, Vec<Stream>) {
    let basic_streams = streams
        .iter()
        .filter(|stream| stream.media_type.is_none() || stream.media_type == Some(MediaType::Video))
        .cloned()
        .collect();
    let audios = streams
        .iter()
        .filter(|stream| stream.media_type == Some(MediaType::Audio))
        .cloned()
        .collect();
    let subtitles = streams
        .iter()
        .filter(|stream| stream.media_type == Some(MediaType::Subtitles))
        .cloned()
        .collect();
    (basic_streams, audios, subtitles)
}

fn has_keep_filters(options: &DownloadOptions) -> bool {
    !options.select_video.is_empty()
        || !options.select_audio.is_empty()
        || !options.select_subtitle.is_empty()
}

fn apply_drop_filter_list(
    mut streams: Vec<Stream>,
    filters: &[crate::config::StreamFilter],
) -> Result<Vec<Stream>> {
    for filter in filters {
        streams = filter_drop(&streams, Some(filter))?;
    }
    Ok(streams)
}

async fn select_streams_interactively(
    streams: &[Stream],
    request: &DownloadRequest,
) -> Result<Vec<Stream>> {
    let options = &request.options;
    if streams.len() <= 1
        || ((!std::io::stdin().is_terminal() || !std::io::stdout().is_terminal())
            && !options.force_ansi_console)
    {
        return Ok(interactive_default_streams(streams));
    }
    let defaults = interactive_default_streams(streams);
    let default_indexes = streams
        .iter()
        .enumerate()
        .filter_map(|(index, stream)| defaults.contains(stream).then_some(index))
        .collect::<Vec<_>>();

    #[cfg(feature = "cli")]
    let selected_indexes = {
        let streams = streams.to_vec();
        let options = options.clone();
        let token = request.cancellation_token.clone();
        tokio::task::spawn_blocking(move || {
            crate::interactive_prompt::select_streams(&streams, &default_indexes, &options, &token)
        })
        .await
        .map_err(|_| Error::config("interactive selection task failed"))??
    };
    #[cfg(not(feature = "cli"))]
    let selected_indexes = {
        let _ = options;
        default_indexes
    };

    let selected = selected_indexes
        .into_iter()
        .filter_map(|index| streams.get(index).cloned())
        .collect::<Vec<_>>();
    if selected.is_empty() {
        return Err(Error::config("interactive selection cannot be empty"));
    }
    Ok(selected)
}

fn validate_explicit_mp4forge_before_download(
    streams: &[Stream],
    options: &DownloadOptions,
) -> Result<()> {
    let Some(mux_options) = &options.mux_after_done else {
        return Ok(());
    };
    if mux_options.muxer != MuxerKind::Mp4forge {
        return Ok(());
    }
    if mux_options.format != MuxFormat::Mp4 {
        return Err(Error::mux(
            "mp4forge mux-after-done supports only mp4 output",
        ));
    }
    let has_fallback = mux_options.fallback_muxer.is_some();
    let matrix = Mp4forgeSupportMatrix::default();
    for stream in streams {
        if mux_options.skip_sub && stream.media_type == Some(MediaType::Subtitles) {
            continue;
        }
        if stream.media_type == Some(MediaType::Subtitles) {
            if has_fallback {
                continue;
            }
            return Err(Error::mux(
                "mp4forge mux-after-done does not support subtitle inputs; use fallback_muxer=ffmpeg or skip_sub=true",
            ));
        }
        let support = match mp4forge_support_for_stream(stream, &matrix) {
            Ok(support) => support,
            Err(error) if has_fallback => {
                let _ = error;
                continue;
            }
            Err(error) => {
                return Err(Error::mux(format!(
                    "{}; use fallback_muxer=ffmpeg for mp4forge mux-after-done",
                    error.compatibility_message()
                )));
            }
        };
        match support {
            crate::mux::Mp4forgeSupport::Supported => {}
            crate::mux::Mp4forgeSupport::Unsupported { reason } => {
                if !has_fallback {
                    return Err(Error::mux(format!(
                        "{reason}; use fallback_muxer=ffmpeg for mp4forge mux-after-done"
                    )));
                }
            }
            crate::mux::Mp4forgeSupport::RequiresProbe { reason } => {
                if !has_fallback {
                    return Err(Error::mux(format!(
                        "mp4forge requires media probing before download: {reason}; use fallback_muxer=ffmpeg for mp4forge mux-after-done"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn validate_mp4forge_decrypt_before_download(
    streams: &[Stream],
    options: &DownloadOptions,
) -> Result<()> {
    if options.decryption_engine != DecryptionEngine::Mp4forge
        || !decrypt_runtime_tool_required(options)
    {
        return Ok(());
    }
    for stream in streams {
        if !stream_requires_external_decrypt(stream) {
            continue;
        }
        validate_mp4forge_decrypt_stream(stream)?;
    }
    Ok(())
}

fn validate_mp4forge_decrypt_stream(stream: &Stream) -> Result<()> {
    if matches!(
        stream.media_type,
        Some(MediaType::Subtitles | MediaType::ClosedCaptions)
    ) {
        return Err(Error::decrypt(
            "mp4forge decrypt does not support subtitle inputs",
        ));
    }
    let extension = stream_mp4_family_extension(stream).ok_or_else(|| {
        Error::decrypt("mp4forge decrypt requires MP4-family container metadata before download")
    })?;
    if !mp4forge_decrypt_extension_supported(&extension) {
        return Err(Error::decrypt(
            "mp4forge decrypt supports only MP4-family encrypted inputs",
        ));
    }
    validate_mp4forge_decrypt_schemes(stream)?;
    Ok(())
}

fn validate_mp4forge_decrypt_schemes(stream: &Stream) -> Result<()> {
    for segment in stream_encryption_segments(stream) {
        if !matches!(
            segment.encryption.method,
            EncryptionMethod::Cenc | EncryptionMethod::SampleAes
        ) {
            continue;
        }
        if let Some(scheme) = segment.encryption.scheme.as_deref()
            && !scheme.is_empty()
            && !mp4forge_decrypt_scheme_supported(scheme)
        {
            return Err(Error::decrypt(format!(
                "mp4forge decrypt does not support encryption scheme: {scheme}"
            )));
        }
    }
    Ok(())
}

fn stream_mp4_family_extension(stream: &Stream) -> Option<String> {
    stream
        .extension
        .as_deref()
        .and_then(normalized_extension)
        .or_else(|| {
            stream
                .playlist
                .as_ref()
                .and_then(|playlist| playlist.media_init.as_ref())
                .and_then(|segment| normalized_extension_from_url(&segment.url))
        })
        .or_else(|| {
            stream.playlist.as_ref().and_then(|playlist| {
                playlist
                    .media_parts
                    .iter()
                    .flat_map(|part| part.media_segments.iter())
                    .find_map(|segment| normalized_extension_from_url(&segment.url))
            })
        })
}

fn normalized_extension(value: &str) -> Option<String> {
    value
        .trim()
        .trim_start_matches('.')
        .split(['?', '#'])
        .next()
        .filter(|value| !value.is_empty())
        .map(|value| value.to_ascii_lowercase())
}

fn normalized_extension_from_url(value: &str) -> Option<String> {
    let path = value.split(['?', '#']).next().unwrap_or(value);
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .filter(|value| !value.is_empty())?;
    name.rsplit_once('.')
        .map(|(_, extension)| extension)
        .and_then(normalized_extension)
}

fn mp4forge_decrypt_extension_supported(extension: &str) -> bool {
    matches!(extension, "mp4" | "m4s" | "m4v" | "m4a" | "cmfv" | "cmfa")
}

fn mp4forge_decrypt_scheme_supported(scheme: &str) -> bool {
    matches!(
        scheme.to_ascii_lowercase().as_str(),
        "cenc" | "cens" | "cbc1" | "cbcs" | "piff"
    )
}

async fn finalize_downloads(
    streams: &[Stream],
    results: &[StreamDownloadResult],
    options: &DownloadOptions,
    timing: SubtitleTimingContext<'_>,
    events: &mut Vec<ProgressEvent>,
    cancellation_token: &CancellationToken,
) -> Result<Vec<OutputFile>> {
    let mut merged_outputs = Vec::new();
    let is_live_session = timing.is_live_session;
    for (index, result) in results.iter().enumerate() {
        let effective_options;
        let options = if result.disable_real_time_decryption && options.mp4_real_time_decryption {
            effective_options = DownloadOptions {
                mp4_real_time_decryption: false,
                ..options.clone()
            };
            &effective_options
        } else {
            options
        };
        if let Some(stream) = streams.get(index) {
            decrypt_stream_files(stream, result, options, events, cancellation_token).await?;
        }
        if options.skip_merge {
            if !is_live_session
                && let Some(stream) = streams
                    .get(index)
                    .filter(|s| should_format_subtitle(s, options))
            {
                // Leave a recoverable sidecar alongside the original segments.
                let vtt = should_format_raw_webvtt_subtitle(stream);
                let path = result
                    .temp_dir
                    .join(if vtt { "0.fix.vtt" } else { "0.fix.srt" });
                let mut repair = options.clone();
                repair.sub_format = if vtt {
                    SubtitleFormat::Vtt
                } else {
                    SubtitleFormat::Srt
                };
                write_subtitle_output_if_needed(
                    stream,
                    &result.files,
                    &path,
                    &result.temp_dir,
                    &repair,
                    timing,
                    events,
                )
                .await?;
                events.push(ProgressEvent::OutputArtifact(OutputArtifact::new(path)));
            }
            for path in &result.files {
                events.push(ProgressEvent::OutputArtifact(OutputArtifact::new(
                    path.clone(),
                )));
            }
            continue;
        }
        let subtitle_write = if let Some(stream) = streams.get(index) {
            write_subtitle_output_if_needed(
                stream,
                &result.files,
                &result.output_path,
                &result.temp_dir,
                options,
                timing,
                events,
            )
            .await?
        } else {
            SubtitleWriteOutcome::default()
        };
        let output_path = if subtitle_write.wrote {
            result.output_path.clone()
        } else {
            merge_stream_files(
                streams.get(index),
                result,
                options,
                timing,
                events,
                cancellation_token,
            )
            .await?
        };
        events.push(ProgressEvent::OutputArtifact(OutputArtifact::new(
            output_path.clone(),
        )));
        if let Some(stream) = streams.get(index) {
            merged_outputs.push(output_file_from_stream(index, stream, result, &output_path));
        }
    }
    Ok(merged_outputs)
}

async fn merge_stream_files(
    stream: Option<&Stream>,
    result: &StreamDownloadResult,
    options: &DownloadOptions,
    timing: SubtitleTimingContext<'_>,
    events: &mut Vec<ProgressEvent>,
    cancellation_token: &CancellationToken,
) -> Result<PathBuf> {
    let is_live_session = timing.is_live_session;
    if should_binary_merge_stream(stream, result, options, is_live_session) {
        use crate::fragment::Plan;
        let files = merge_input_files(stream, result, options);
        // Only normalize fragmented VOD media. Raw file tools and live streams
        // retain their byte-for-byte concatenation semantics.
        let fragmented = !is_live_session
            && files.len() > 1
            && stream.and_then(|s| s.playlist.as_ref()).is_some_and(|p| {
                p.media_init.is_some()
                    && (timing.timeline.is_some()
                        || p.media_parts.len() > 1
                        || p.sections.len() > 1
                        || options.mp4_real_time_decryption)
            });
        let plan = if fragmented {
            let paths = files.clone();
            let dash = timing.timeline.is_some_and(|timeline| timeline.dash);
            let gaps = timing
                .timeline
                .zip(stream.and_then(|s| s.playlist.as_ref()))
                .map(|(timeline, p)| timeline.gaps(p))
                .filter(|g| g.len() == paths.len())
                .unwrap_or_default();
            let rebase = !dash
                && !options.binary_merge
                && !gaps.is_empty()
                && stream.and_then(|s| s.playlist.as_ref()).is_some_and(|p| {
                    p.media_parts
                        .iter()
                        .flat_map(|part| &part.media_segments)
                        .next()
                        .and_then(|seg| p.segment_time(seg.index))
                        .is_some_and(|(_, source)| source > 0.)
                });
            tokio::task::spawn_blocking(move || crate::fragment::plan(&paths, &gaps, dash, rebase))
                .await
                .map_err(|_| Error::mux("fragment inspection interrupted"))??
        } else {
            Plan::Binary(None)
        };
        cancellation_token.check()?;
        let edits = match plan {
            Plan::Binary(edits) => edits,
            Plan::AvcPeriods(boundaries)
                if !options.binary_merge
                    && stream.is_some_and(|s| {
                        !stream_encryption_segments(s)
                            .iter()
                            .any(|segment| segment.is_encrypted())
                    }) =>
            {
                return merge_avc_periods(
                    &files,
                    &boundaries,
                    result,
                    options,
                    events,
                    cancellation_token,
                )
                .await;
            }
            Plan::AvcPeriods(_) | Plan::Incompatible => {
                return Err(Error::compatibility(
                    "DASH initialization changed and cannot be joined in binary mode. Use --skip-merge to retain the separate parts",
                ));
            }
        };
        events.push(ProgressEvent::MergeProgress {
            stream_id: Some(result.stream_id.clone()),
            message: "Binary merging...".to_string(),
        });
        if let Some(edits) = edits {
            tokio::select! {
                _ = cancellation_token.cancelled() => return Err(Error::UserCancelled),
                r = crate::fragment::combine(&files, &result.output_path, &edits) => r?,
            }
        } else {
            cancellation_token
                .until_cancelled(combine_files(&files, &result.output_path))
                .await??;
        }
        return external_decrypt_if_needed(
            stream,
            &result.output_path,
            options,
            events,
            cancellation_token,
        )
        .await;
    }

    let ffmpeg = options
        .ffmpeg_binary_path
        .as_deref()
        .ok_or_else(|| Error::config("ffmpeg runtime tool was not found"))?;
    let files = merge_input_files(stream, result, options);
    let mode = if options.use_ffmpeg_concat_demuxer {
        crate::FfmpegConcatMode::Demuxer
    } else {
        options.ffmpeg_concat_mode
    };
    let staging;
    let merge_files = if files.len() >= 1800 && mode == crate::FfmpegConcatMode::Protocol {
        events.push(ProgressEvent::MergeProgress {
            stream_id: Some(result.stream_id.clone()),
            message: "Segments more than 1800, start partial merge...".to_string(),
        });
        staging = crate::file_path::directory(&result.temp_dir).await?;
        let mut combined = Vec::new();
        for (i, chunk) in files
            .chunks(if files.len() <= 90_000 { 100 } else { 200 })
            .enumerate()
        {
            let path = staging.path().join(format!("T{i:04}.ts"));
            cancellation_token
                .until_cancelled(crate::combine_files(chunk, &path))
                .await??;
            combined.push(path);
        }
        combined
    } else {
        files
    };
    let local = if mode == crate::FfmpegConcatMode::LocalHttp {
        Some(crate::concat::Input::serve(&merge_files).await?)
    } else {
        None
    };
    let concat_list_path = if mode == crate::FfmpegConcatMode::Demuxer {
        let path = result.temp_dir.join("ffconcat.txt");
        write_ffmpeg_concat_list(&merge_files, &path).await?;
        Some(path)
    } else {
        None
    };
    let output_path = ffmpeg_merge_output_path(stream, &result.output_path);
    if let Some(parent) = output_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let stage = crate::file_path::directory(output_path.parent().unwrap_or(Path::new("."))).await?;
    let private = stage.path().join("media");
    events.push(ProgressEvent::MergeProgress {
        stream_id: Some(result.stream_id.clone()),
        message: "ffmpeg merging...".to_string(),
    });
    let metadata = FfmpegMergeMetadata {
        ddp_audio: ffmpeg_merge_ddp_audio_sidecar(&output_path).await?,
        ..FfmpegMergeMetadata::default()
    };
    let plan = crate::mux::plan_merge_input(
        FfmpegMergeRequest {
            binary: ffmpeg,
            files: &merge_files,
            output_base_path: &private,
            format: ffmpeg_merge_format(stream),
            use_aac_filter: result.use_aac_filter || stream_needs_aac_filter(stream),
            fast_start: false,
            write_date: !options.no_date_info,
            use_concat_demuxer: mode == crate::FfmpegConcatMode::Demuxer,
            concat_list_path: concat_list_path.as_deref(),
            metadata: &metadata,
        },
        local.as_ref().map(|input| input.url.as_str()),
        &result.media_infos,
    )?;
    run_mux_command_plan(&plan, cancellation_token, events).await?;
    drop(local);
    if let Some(list) = concat_list_path
        && options.del_after_done
    {
        tokio::fs::remove_file(list).await?;
    }
    let processed = external_decrypt_if_needed(
        stream,
        &plan.output_path,
        options,
        events,
        cancellation_token,
    )
    .await?;
    cancellation_token.check()?;
    let mut target = output_path.into_os_string();
    target.push(".");
    target.push(
        processed
            .extension()
            .ok_or_else(|| Error::mux("missing output extension"))?,
    );
    finalize_mux_output_path(processed, Path::new(&target), &[], events).await
}

// Keep each AVC initialization with its own samples. The concat demuxer
// transfers parameter sets at the boundary without re-encoding the video.
async fn merge_avc_periods(
    files: &[PathBuf],
    boundaries: &[usize],
    result: &StreamDownloadResult,
    options: &DownloadOptions,
    events: &mut Vec<ProgressEvent>,
    token: &CancellationToken,
) -> Result<PathBuf> {
    let binary = options
        .ffmpeg_binary_path
        .as_deref()
        .ok_or_else(|| Error::config("ffmpeg runtime tool was not found"))?;
    let parent = result
        .output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    tokio::fs::create_dir_all(parent).await?;
    let stage = crate::file_path::directory(parent).await?;
    events.push(ProgressEvent::MergeProgress {
        stream_id: Some(result.stream_id.clone()),
        message: "ffmpeg merging DASH periods...".to_string(),
    });
    let mut parts = Vec::new();
    for pair in boundaries.windows(2) {
        let path = stage.path().join(format!("period-{}.mp4", parts.len()));
        token
            .until_cancelled(combine_files(&files[pair[0]..pair[1]], &path))
            .await??;
        parts.push(path);
    }
    let list = stage.path().join("periods.txt");
    write_ffmpeg_concat_list(&parts, &list).await?;
    let mut plan = crate::mux::plan_merge_input(
        FfmpegMergeRequest {
            binary,
            files: &parts,
            output_base_path: &stage.path().join("joined"),
            format: MergeOutputFormat::Mp4,
            use_aac_filter: false,
            fast_start: false,
            write_date: !options.no_date_info,
            use_concat_demuxer: true,
            concat_list_path: Some(&list),
            metadata: &FfmpegMergeMetadata::default(),
        },
        None,
        &result.media_infos,
    )?;
    plan.arguments.insert_str(0, "-xerror ");
    run_mux_command_plan(&plan, token, events).await?;
    token.check()?;
    finalize_mux_output_path(plan.output_path, &result.output_path, &[], events).await
}

fn merge_input_files(
    stream: Option<&Stream>,
    result: &StreamDownloadResult,
    options: &DownloadOptions,
) -> Vec<PathBuf> {
    let mut files = result.files.clone();
    if options.mp4_real_time_decryption
        && !matches!(
            options.decryption_engine,
            DecryptionEngine::Mp4decrypt | DecryptionEngine::Mp4forge
        )
        && stream.is_some_and(stream_requires_external_decrypt)
        && stream
            .and_then(|stream| stream.playlist.as_ref())
            .and_then(|playlist| playlist.media_init.as_ref())
            .is_some()
        && !files.is_empty()
    {
        files.remove(0);
    }
    files
}

async fn write_ffmpeg_concat_list(files: &[PathBuf], path: &Path) -> Result<()> {
    write_concat_sources(files, path, |_| None).await
}

pub(crate) async fn write_concat_sources<'a>(
    files: &[PathBuf],
    path: &Path,
    url: impl Fn(usize) -> Option<&'a str>,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut text = String::new();
    for (index, file) in files.iter().enumerate() {
        if let Some(local) = url(index) {
            text.push_str(&format!("file '{local}'\n"));
            continue;
        }
        let absolute = absolute_path(file)?;
        if absolute
            .as_os_str()
            .to_string_lossy()
            .contains(['\r', '\n'])
        {
            return Err(Error::config("invalid file name in concatenation list"));
        }
        let normalized = absolute.to_string_lossy().replace('\\', "/");
        let escaped = normalized.replace('\'', "'\\''");
        text.push_str("file '");
        text.push_str(&escaped);
        text.push_str("'\n");
    }
    tokio::fs::write(path, text).await?;
    Ok(())
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

fn should_binary_merge_stream(
    stream: Option<&Stream>,
    result: &StreamDownloadResult,
    options: &DownloadOptions,
    is_live_session: bool,
) -> bool {
    is_live_session
        || options.binary_merge
        || result.binary_merge_required
        || stream.is_some_and(|stream| stream.media_type == Some(MediaType::Subtitles))
}

fn ffmpeg_merge_format(stream: Option<&Stream>) -> MergeOutputFormat {
    if stream.is_some_and(|stream| stream.media_type == Some(MediaType::Audio)) {
        MergeOutputFormat::M4a
    } else {
        MergeOutputFormat::Mp4
    }
}

fn ffmpeg_merge_output_path(stream: Option<&Stream>, binary_output_path: &Path) -> PathBuf {
    let extension = match ffmpeg_merge_format(stream) {
        MergeOutputFormat::M4a => "m4a",
        _ => "mp4",
    };
    let output = binary_output_path.with_extension(extension);
    let final_output = match stream {
        Some(stream) => handle_file_collision(&output, stream),
        None => output,
    };
    let mut output_base = final_output;
    output_base.set_extension("");
    output_base
}

async fn ffmpeg_merge_ddp_audio_sidecar(output_base_path: &Path) -> Result<Option<PathBuf>> {
    let current_dir = std::env::current_dir()?;
    ffmpeg_merge_ddp_audio_sidecar_in(output_base_path, &current_dir).await
}

async fn ffmpeg_merge_ddp_audio_sidecar_in(
    output_base_path: &Path,
    current_dir: &Path,
) -> Result<Option<PathBuf>> {
    let Some(stem) = output_base_path.file_name() else {
        return Ok(None);
    };
    let mut sidecar = current_dir.to_path_buf();
    sidecar.push(stem);
    sidecar.set_extension("txt");
    if !tokio::fs::try_exists(&sidecar).await? {
        return Ok(None);
    }
    let text = tokio::fs::read_to_string(&sidecar).await?;
    let path = PathBuf::from(text.trim());
    if path.as_os_str().is_empty() {
        Ok(None)
    } else {
        Ok(Some(path))
    }
}

fn stream_needs_aac_filter(stream: Option<&Stream>) -> bool {
    stream
        .and_then(|stream| stream.codecs.as_deref())
        .is_some_and(|codecs| codecs.to_ascii_lowercase().contains("mp4a"))
}

async fn append_live_subtitle_refresh(
    stream: &Stream,
    result: &StreamDownloadResult,
    options: &DownloadOptions,
    timing: SubtitleTimingContext<'_>,
    events: &mut Vec<ProgressEvent>,
) -> Result<()> {
    let base_timestamp_ms = subtitle_base_timestamp_ms(stream, options, timing);
    let stream_id = Some(stream_identity(stream));
    events.push(ProgressEvent::SubtitleProgress {
        stream_id: stream_id.clone(),
        message: subtitle_extraction_message(stream, &result.files).await?,
    });
    let mut extraction =
        extract_subtitle_output(stream, &result.files, base_timestamp_ms, timing).await?;
    push_raw_console_lines(events, extraction.console_lines.drain(..));
    let mut subtitle = extraction.subtitle;
    let images = write_image_pngs(&mut subtitle, &result.temp_dir).await?;
    if !images.is_empty() {
        events.push(ProgressEvent::SubtitleProgress {
            stream_id: stream_id.clone(),
            message: "Processing Image Sub".to_string(),
        });
    }
    if !images.is_empty() && env::var(KEEP_IMAGE_SEGMENTS_ENV).ok().as_deref() != Some("1") {
        for path in &result.files {
            if tokio::fs::try_exists(path).await? {
                tokio::fs::remove_file(path).await?;
            }
        }
    }
    if let Some(parent) = result.output_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let formatted = format_subtitle(&subtitle, options.sub_format);
    let existing = match tokio::fs::read_to_string(&result.output_path).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(Error::from(error)),
    };
    let merged = append_formatted_live_subtitle(&existing, &formatted, options.sub_format);
    tokio::fs::write(
        &result.output_path,
        subtitle_output_bytes(&merged, timing.is_live_session),
    )
    .await?;
    Ok(())
}

fn append_formatted_live_subtitle(
    existing: &str,
    refreshed: &str,
    format: SubtitleFormat,
) -> String {
    if existing.trim().is_empty() {
        return refreshed.to_string();
    }
    match format {
        SubtitleFormat::Srt => append_srt_text(existing, refreshed),
        SubtitleFormat::Vtt => append_vtt_text(existing, refreshed),
    }
}

fn append_srt_text(existing: &str, refreshed: &str) -> String {
    let mut output = trim_trailing_newlines(existing).to_string();
    let rewritten = reindex_srt_text(refreshed, count_srt_cues(existing));
    if !rewritten.trim().is_empty() {
        let newline = platform_newline();
        output.push_str(newline);
        output.push_str(newline);
        output.push_str(&rewritten);
        output.push_str(newline);
    }
    output
}

fn append_vtt_text(existing: &str, refreshed: &str) -> String {
    let mut output = trim_trailing_newlines(existing).to_string();
    let body = refreshed
        .strip_prefix("WEBVTT")
        .unwrap_or(refreshed)
        .trim_start_matches(['\r', '\n']);
    if !body.trim().is_empty() {
        let newline = platform_newline();
        output.push_str(newline);
        output.push_str(newline);
        output.push_str(body);
    }
    output
}

fn reindex_srt_text(text: &str, offset: usize) -> String {
    let lines = text.lines().collect::<Vec<_>>();
    let newline = platform_newline();
    let mut output = String::new();
    let mut index = 0_usize;
    let mut cue = 1_usize;
    while index < lines.len() {
        while index < lines.len() && lines[index].trim().is_empty() {
            index += 1;
        }
        if index >= lines.len() {
            break;
        }
        if index + 1 < lines.len()
            && lines[index].trim().parse::<usize>().is_ok()
            && lines[index + 1].contains(" --> ")
        {
            output.push_str(&(offset + cue).to_string());
            output.push_str(newline);
            output.push_str(lines[index + 1].trim_end());
            output.push_str(newline);
            index += 2;
            while index < lines.len() && !lines[index].trim().is_empty() {
                output.push_str(lines[index].trim_end());
                output.push_str(newline);
                index += 1;
            }
            output.push_str(newline);
            cue += 1;
            continue;
        }
        output.push_str(lines[index].trim_end());
        output.push_str(newline);
        index += 1;
    }
    if output.is_empty() {
        text.to_string()
    } else {
        output
    }
}

fn count_srt_cues(text: &str) -> usize {
    let lines = text.lines().collect::<Vec<_>>();
    lines
        .windows(2)
        .filter(|window| window[0].trim().parse::<usize>().is_ok() && window[1].contains(" --> "))
        .count()
}

fn trim_trailing_newlines(value: &str) -> &str {
    value.trim_end_matches(['\r', '\n'])
}

fn platform_newline() -> &'static str {
    #[cfg(windows)]
    {
        "\r\n"
    }
    #[cfg(not(windows))]
    {
        "\n"
    }
}

async fn write_subtitle_output_if_needed(
    stream: &Stream,
    files: &[PathBuf],
    output_path: &Path,
    temp_dir: &Path,
    options: &DownloadOptions,
    timing: SubtitleTimingContext<'_>,
    events: &mut Vec<ProgressEvent>,
) -> Result<SubtitleWriteOutcome> {
    if !should_format_subtitle(stream, options) {
        return Ok(SubtitleWriteOutcome::default());
    }
    let base_timestamp_ms = subtitle_base_timestamp_ms(stream, options, timing);
    let stream_id = Some(stream_identity(stream));
    events.push(ProgressEvent::SubtitleProgress {
        stream_id: stream_id.clone(),
        message: subtitle_extraction_message(stream, files).await?,
    });
    let mut extraction = extract_subtitle_output(stream, files, base_timestamp_ms, timing).await?;
    push_raw_console_lines(events, extraction.console_lines.drain(..));
    let mut subtitle = extraction.subtitle;
    let images = write_image_pngs(&mut subtitle, temp_dir).await?;
    if !images.is_empty() {
        events.push(ProgressEvent::SubtitleProgress {
            stream_id: stream_id.clone(),
            message: "Processing Image Sub".to_string(),
        });
    }
    if !options.skip_merge
        && !images.is_empty()
        && env::var(KEEP_IMAGE_SEGMENTS_ENV).ok().as_deref() != Some("1")
    {
        for path in files {
            if tokio::fs::try_exists(path).await? {
                tokio::fs::remove_file(path).await?;
            }
        }
    }
    if let Some(parent) = output_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let formatted = format_subtitle(&subtitle, options.sub_format);
    tokio::fs::write(
        output_path,
        subtitle_output_bytes(
            &formatted,
            timing.is_live_session
                || (timing.hls.is_some() && should_format_raw_webvtt_subtitle(stream)),
        ),
    )
    .await?;
    Ok(SubtitleWriteOutcome { wrote: true })
}

fn subtitle_output_bytes(text: &str, omit_bom: bool) -> Vec<u8> {
    if omit_bom {
        return text.as_bytes().to_vec();
    }
    let mut bytes = Vec::with_capacity(3 + text.len());
    bytes.extend_from_slice(&[0xef, 0xbb, 0xbf]);
    bytes.extend_from_slice(text.as_bytes());
    bytes
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SubtitleTimingContext<'a> {
    hls: Option<&'a BTreeMap<usize, HlsClock>>,
    timeline: Option<&'a crate::vod::VodTimeline>,
    is_live_session: bool,
    live_audio_start_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct SubtitleWriteOutcome {
    wrote: bool,
}

#[derive(Debug, Default)]
struct SubtitleExtraction {
    subtitle: WebVttSubtitle,
    console_lines: Vec<String>,
}

fn subtitle_base_timestamp_ms(
    stream: &Stream,
    options: &DownloadOptions,
    timing: SubtitleTimingContext<'_>,
) -> i64 {
    if options.live_fix_vtt_by_audio
        && stream.media_type == Some(MediaType::Subtitles)
        && should_format_raw_webvtt_subtitle(stream)
        && let Some(value) = timing.live_audio_start_ms
    {
        return value;
    }
    if timing.is_live_session
        && should_format_ttml_subtitle(stream)
        && let Some(value) = stream
            .publish_time
            .as_deref()
            .and_then(parse_manifest_timestamp_millis)
    {
        return value.saturating_sub(subtitle_batch_duration_ms(stream));
    }
    stream
        .skipped_duration
        .filter(|value| value.is_finite() && *value > 0.0)
        .map(|value| (value * 1000.0).min(i64::MAX as f64) as i64)
        .unwrap_or_default()
}

fn subtitle_batch_duration_ms(stream: &Stream) -> i64 {
    stream
        .playlist
        .as_ref()
        .map(|playlist| {
            playlist
                .media_parts
                .iter()
                .flat_map(|part| part.media_segments.iter())
                .map(|segment| segment.duration.max(0.0))
                .sum::<f64>()
        })
        .filter(|value| value.is_finite() && *value > 0.0)
        .map(|value| (value * 1000.0).min(i64::MAX as f64) as i64)
        .unwrap_or_default()
}

async fn extract_timed_subtitles(
    stream: &Stream,
    playlist: &crate::Playlist,
    files: &[PathBuf],
    timeline: &crate::vod::VodTimeline,
    clocks: Option<&BTreeMap<usize, HlsClock>>,
) -> Result<SubtitleExtraction> {
    let mut result = SubtitleExtraction::default();
    let mut paths = files.iter();
    let mut next = || {
        paths
            .next()
            .ok_or_else(|| Error::subtitle("missing timed subtitle input"))
    };
    let mut previous = None;
    let mut wvtt = None;
    let mut stpp = false;
    for part in &playlist.media_parts {
        let Some(first) = part.media_segments.first() else {
            continue;
        };
        let init = playlist.section(first.index).and_then(|s| s.init.as_ref());
        if init != previous {
            previous = init;
            wvtt = None;
            stpp = false;
            if init.is_some() {
                let bytes = tokio::fs::read(next()?).await?;
                wvtt = check_wvtt_init(&bytes)?;
                stpp = check_stpp_init(&bytes);
            }
        }
        for segment in &part.media_segments {
            let path = next()?;
            let file = std::slice::from_ref(path);
            let parsed = if let Some(scale) = wvtt {
                let extracted = extract_wvtt_from_files_with_console_lines(file, scale).await?;
                result.console_lines.extend(extracted.console_lines);
                extracted.subtitle
            } else if stpp {
                extract_stpp_from_files(file, 0, 0).await?
            } else if should_format_ttml_subtitle(stream) {
                extract_ttml_from_files(file, 0, 0).await?
            } else {
                let bytes = tokio::fs::read(path).await?;
                let mut parsed = parse_webvtt_bytes(&bytes, 0)?;
                if !timeline.dash
                    && let Some((local, source)) = playlist.segment_time(segment.index)
                {
                    let clock = playlist
                        .section(segment.index)
                        .and_then(|section| clocks?.get(&section.id));
                    let text = String::from_utf8_lossy(&bytes);
                    // The first retained media sample may be midway through the
                    // discontinuity. Normalize timestamps to its original zero.
                    let mapped = clock.filter(|_| text.contains("X-TIMESTAMP-MAP"));
                    parsed.align_hls_with_decode_time(
                        &text,
                        mapped.map(|c| c.origin_ms.saturating_sub(c.local_start_ms)),
                        mapped
                            .and_then(|c| c.decode_ms.map(|t| t.saturating_sub(c.local_start_ms))),
                        ((source - local) * 1000.).round() as i64,
                        (local * 1000.).round() as i64,
                        (segment.duration * 1000.).round() as i64,
                    )?;
                }
                parsed
            };
            timeline.append(&mut result.subtitle, parsed, playlist, segment.index);
        }
    }
    result
        .subtitle
        .cues
        .sort_by_key(|cue| (cue.start_ms, cue.end_ms));
    result.subtitle.cues.dedup();
    Ok(result)
}

async fn extract_subtitle_output(
    stream: &Stream,
    files: &[PathBuf],
    base_timestamp_ms: i64,
    timing: SubtitleTimingContext<'_>,
) -> Result<SubtitleExtraction> {
    if let Some(clock) = timing.timeline
        && let Some(p) = stream.playlist.as_ref()
    {
        return extract_timed_subtitles(stream, p, files, clock, timing.hls).await;
    }
    let init_path = stream
        .playlist
        .as_ref()
        .and_then(|playlist| playlist.media_init.as_ref())
        .and_then(|_| files.first());
    let media_files = if init_path.is_some() && files.len() > 1 {
        &files[1..]
    } else {
        files
    };
    if let Some(init_path) = init_path {
        let init = tokio::fs::read(init_path).await?;
        if let Some(timescale) = check_wvtt_init(&init)? {
            let extraction =
                extract_wvtt_from_files_with_console_lines(media_files, timescale).await?;
            let mut subtitle = extraction.subtitle;
            if !timing.is_live_session && base_timestamp_ms != 0 {
                subtitle.left_shift_ms(base_timestamp_ms);
            }
            return Ok(SubtitleExtraction {
                subtitle,
                console_lines: extraction.console_lines,
            });
        }
        if check_stpp_init(&init) {
            return extract_ttml_segmented_subtitle(
                stream,
                media_files,
                base_timestamp_ms,
                timing,
                TtmlExtractionKind::Mp4,
            )
            .await
            .map(subtitle_extraction_without_console_lines);
        }
    }
    if should_format_ttml_subtitle(stream) {
        return extract_ttml_segmented_subtitle(
            stream,
            media_files,
            base_timestamp_ms,
            timing,
            TtmlExtractionKind::Plain,
        )
        .await
        .map(subtitle_extraction_without_console_lines);
    }
    if should_format_raw_webvtt_subtitle(stream) {
        return extract_raw_webvtt_subtitle(stream, media_files, base_timestamp_ms, timing)
            .await
            .map(subtitle_extraction_without_console_lines);
    }
    Err(Error::subtitle(
        "unsupported subtitle format for automatic repair",
    ))
}

fn subtitle_extraction_without_console_lines(subtitle: WebVttSubtitle) -> SubtitleExtraction {
    SubtitleExtraction {
        subtitle,
        console_lines: Vec::new(),
    }
}

async fn subtitle_extraction_message(stream: &Stream, files: &[PathBuf]) -> Result<String> {
    let init_path = stream
        .playlist
        .as_ref()
        .and_then(|playlist| playlist.media_init.as_ref())
        .and_then(|_| files.first());
    if let Some(init_path) = init_path {
        let init = tokio::fs::read(init_path).await?;
        if check_wvtt_init(&init)?.is_some() {
            return Ok("Extracting VTT(mp4) subtitle...".to_string());
        }
        if check_stpp_init(&init) {
            return Ok("Extracting TTML(mp4) subtitle...".to_string());
        }
    }
    if should_format_ttml_subtitle(stream) {
        return Ok("Extracting TTML(raw) subtitle...".to_string());
    }
    Ok("Extracting VTT(raw) subtitle...".to_string())
}

async fn extract_aligned_webvtt(
    stream: &Stream,
    files: &[PathBuf],
    base: i64,
    clocks: &BTreeMap<usize, HlsClock>,
) -> Result<WebVttSubtitle> {
    let mut merged = WebVttSubtitle::default();
    let Some(playlist) = stream.playlist.as_ref() else {
        return Ok(merged);
    };
    let mut paths = files.iter();
    let mut output_start = 0_i64;
    let mut source_start = base;
    for (ordinal, part) in playlist.media_parts.iter().enumerate() {
        let Some(first) = part.media_segments.first() else {
            continue;
        };
        let id = playlist.section(first.index).map_or(ordinal, |s| s.id);
        let clock = clocks.get(&id);
        if let Some((_, source)) = playlist.segment_time(first.index) {
            source_start = (source * 1000.).round() as i64;
        }
        let mut elapsed = 0_i64;
        for segment in &part.media_segments {
            let Some(path) = paths.next() else { break };
            let bytes = tokio::fs::read(path).await?;
            let text = String::from_utf8_lossy(&bytes);
            let mut parsed = crate::subtitle::parse_webvtt(&text, 0)?;
            let duration = (segment.duration * 1000.).round() as i64;
            parsed.align_hls_with_decode_time(
                &text,
                clock.map(|c| c.origin_ms),
                clock.and_then(|c| c.decode_ms),
                source_start,
                elapsed,
                duration,
            )?;
            parsed.cues.retain_mut(|cue| {
                if let Some(clock) = clock {
                    cue.end_ms = cue.end_ms.min(clock.duration_ms);
                }
                cue.start_ms = cue.start_ms.saturating_add(output_start);
                cue.end_ms = cue.end_ms.saturating_add(output_start);
                cue.end_ms > cue.start_ms
            });
            merged.add_cues_from_one(parsed);
            elapsed = elapsed.saturating_add(duration);
        }
        output_start = output_start.saturating_add(clock.map_or(elapsed, |c| c.duration_ms));
        source_start = source_start.saturating_add(elapsed);
    }
    Ok(merged)
}

async fn extract_raw_webvtt_subtitle(
    stream: &Stream,
    files: &[PathBuf],
    base_timestamp_ms: i64,
    timing: SubtitleTimingContext<'_>,
) -> Result<WebVttSubtitle> {
    if let Some(clocks) = timing.hls {
        return extract_aligned_webvtt(stream, files, base_timestamp_ms, clocks).await;
    }
    let mut subtitle = None;
    let segments = stream_media_segments(stream);
    for (index, path) in files.iter().enumerate() {
        let bytes = tokio::fs::read(path).await?;
        let parse_base_timestamp_ms = if timing.is_live_session {
            base_timestamp_ms
        } else {
            0
        };
        let mut parsed = parse_webvtt_bytes(&bytes, parse_base_timestamp_ms)?;
        if parsed.mpegts_timestamp == 0
            && let Some(timestamp) =
                manual_subtitle_mpegts_timestamp(stream, &segments, index, !timing.is_live_session)
        {
            parsed.mpegts_timestamp = timestamp;
        }
        merge_subtitle_segment(&mut subtitle, parsed);
    }
    let mut subtitle = subtitle.unwrap_or_default();
    if !timing.is_live_session && base_timestamp_ms != 0 {
        subtitle.left_shift_ms(base_timestamp_ms);
    }
    Ok(subtitle)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TtmlExtractionKind {
    Plain,
    Mp4,
}

async fn extract_ttml_segmented_subtitle(
    stream: &Stream,
    files: &[PathBuf],
    base_timestamp_ms: i64,
    timing: SubtitleTimingContext<'_>,
    kind: TtmlExtractionKind,
) -> Result<WebVttSubtitle> {
    let mut subtitle = None;
    let segments = stream_media_segments(stream);
    for (index, path) in files.iter().enumerate() {
        let mut parsed = match kind {
            TtmlExtractionKind::Plain => {
                extract_ttml_from_files(
                    std::slice::from_ref(path),
                    0,
                    base_timestamp_ms_for_parse(timing, base_timestamp_ms),
                )
                .await?
            }
            TtmlExtractionKind::Mp4 => {
                extract_stpp_from_files(
                    std::slice::from_ref(path),
                    0,
                    base_timestamp_ms_for_parse(timing, base_timestamp_ms),
                )
                .await?
            }
        };
        if parsed.mpegts_timestamp == 0
            && let Some(timestamp) =
                manual_subtitle_mpegts_timestamp(stream, &segments, index, !timing.is_live_session)
        {
            parsed.mpegts_timestamp = timestamp;
        }
        merge_subtitle_segment(&mut subtitle, parsed);
    }
    let mut subtitle = subtitle.unwrap_or_default();
    if !timing.is_live_session && base_timestamp_ms != 0 {
        subtitle.left_shift_ms(base_timestamp_ms);
    }
    Ok(subtitle)
}

fn base_timestamp_ms_for_parse(timing: SubtitleTimingContext<'_>, base_timestamp_ms: i64) -> i64 {
    if timing.is_live_session {
        base_timestamp_ms
    } else {
        0
    }
}

fn merge_subtitle_segment(subtitle: &mut Option<WebVttSubtitle>, parsed: WebVttSubtitle) {
    if let Some(existing) = subtitle {
        existing.add_cues_from_one(parsed);
    } else {
        *subtitle = Some(parsed);
    }
}

fn should_format_subtitle(stream: &Stream, options: &DownloadOptions) -> bool {
    options.auto_subtitle_fix
        && stream.media_type == Some(MediaType::Subtitles)
        && (should_format_raw_webvtt_subtitle(stream)
            || should_format_ttml_subtitle(stream)
            || should_format_mp4_subtitle(stream))
}

fn should_format_ttml_subtitle(stream: &Stream) -> bool {
    stream.codecs.as_deref().is_some_and(crate::dash::is_stpp)
        || stream.extension.as_deref().is_some_and(|extension| {
            extension.eq_ignore_ascii_case("ttml") || extension.eq_ignore_ascii_case("dfxp")
        })
}

fn should_format_raw_webvtt_subtitle(stream: &Stream) -> bool {
    stream.extension.as_deref().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("vtt") || extension.eq_ignore_ascii_case("webvtt")
    })
}

fn should_format_mp4_subtitle(stream: &Stream) -> bool {
    stream
        .codecs
        .as_deref()
        .is_some_and(|codecs| codecs.eq_ignore_ascii_case("wvtt") || crate::dash::is_stpp(codecs))
        || stream.extension.as_deref().is_some_and(|extension| {
            extension.eq_ignore_ascii_case("m4s") || extension.eq_ignore_ascii_case("mp4")
        })
}

struct LivePipeMuxSession {
    endpoints: Vec<LivePipeEndpoint>,
    child: TokioChild,
    output_path: PathBuf,
    staging: Option<tempfile::TempDir>,
    #[cfg(unix)]
    _fifo_dir: tempfile::TempDir,
}

impl LivePipeMuxSession {
    async fn start(
        streams: &[Stream],
        results: &[StreamDownloadResult],
        options: &DownloadOptions,
        _dirs: &WorkDirectories,
        events: &mut Vec<ProgressEvent>,
    ) -> Result<Self> {
        let files = live_pipe_output_files(streams, results);
        if files.is_empty() {
            return Err(Error::live(
                "live pipe mux requires at least one media stream",
            ));
        }
        let output_path = mux_output_base(&files, options)?.with_extension("ts");
        if let Some(parent) = output_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let LivePipeEnvironment {
            custom_destination,
            pipe_dir,
        } = live_pipe_environment();
        tokio::fs::create_dir_all(&pipe_dir).await?;
        let pipe_names = live_pipe_names(files.len());
        #[cfg(unix)]
        let fifo_dir = crate::file_path::directory(&pipe_dir).await?;
        #[cfg(unix)]
        let pipe_dir = fifo_dir.path().to_owned();
        let mut endpoints = Vec::with_capacity(pipe_names.len());
        for name in &pipe_names {
            endpoints.push(LivePipeEndpoint::create(name, &pipe_dir).await?);
        }
        let staging = if custom_destination.is_none() {
            Some(crate::file_path::directory(output_path.parent().unwrap_or(Path::new("."))).await?)
        } else {
            None
        };
        let target = staging.as_ref().map(|dir| dir.path().join("media.ts"));
        for pipe_name in &pipe_names {
            events.push(ProgressEvent::Log {
                level: LogLevel::Info,
                message: format!("Named pipe created: {pipe_name}"),
            });
        }
        let date_string = current_local_iso_timestamp();
        let plan = plan_live_pipe_mux(
            options
                .ffmpeg_binary_path
                .clone()
                .unwrap_or_else(|| PathBuf::from("ffmpeg")),
            &pipe_names,
            target.as_deref().unwrap_or(&output_path),
            &date_string,
            custom_destination.as_deref(),
            &pipe_dir,
            cfg!(windows),
        );
        events.push(ProgressEvent::MuxProgress {
            message: format!(
                "Mux with named pipe, to {}",
                output_path
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or("output.ts")
            ),
        });
        if custom_destination.is_some() {
            events.push(ProgressEvent::MuxProgress {
                message: "Using custom live pipe destination".to_string(),
            });
        }
        let child = spawn_live_pipe_mux_command_plan(&plan)?;
        Ok(Self {
            endpoints,
            staging,
            child,
            output_path,
            #[cfg(unix)]
            _fifo_dir: fifo_dir,
        })
    }

    async fn write_stream_files_parallel(
        &mut self,
        jobs: Vec<(usize, Vec<PathBuf>)>,
        token: &CancellationToken,
    ) -> Result<()> {
        // FFmpeg opens inputs in order and may start reading one before
        // opening the next. Drive all connections and writes concurrently.
        let mut tasks = tokio::task::JoinSet::new();
        for (index, files) in jobs {
            let endpoint = self
                .endpoints
                .get(index)
                .ok_or_else(|| Error::live("missing live pipe"))?
                .clone();
            tasks.spawn(async move { endpoint.write(files).await });
        }
        let writes = async {
            while let Some(done) = tasks.join_next().await {
                done.map_err(|_| Error::live("live pipe worker stopped"))??;
            }
            Ok(())
        };
        tokio::select! {
            _ = token.cancelled() => Err(Error::UserCancelled),
            result = self.child.wait() => {
                result?;
                Err(Error::mux("muxer stopped before live input completed"))
            }
            result = tokio::time::timeout(Duration::from_secs(120), writes) => {
                result.map_err(|_| Error::live("live pipe write timed out"))?
            }
        }
    }

    async fn finish(
        mut self,
        events: &mut Vec<ProgressEvent>,
        token: &CancellationToken,
    ) -> Result<()> {
        self.endpoints.clear();
        let status = tokio::time::timeout(
            Duration::from_secs(30),
            wait_child_with_cancellation(&mut self.child, token),
        )
        .await
        .map_err(|_| Error::mux("live pipe mux finalization timed out"))??;
        if !status.success() {
            return Err(Error::mux("live pipe mux process failed"));
        }
        // An explicit destination may be a network stream with no local artifact.
        let Some(staging) = self.staging else {
            return Ok(());
        };
        let output_path = finalize_mux_output_path(
            staging.path().join("media.ts"),
            &self.output_path,
            &[],
            events,
        )
        .await?;
        events.push(ProgressEvent::OutputArtifact(OutputArtifact::new(
            output_path,
        )));
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_downloads_to_live_pipe(
    streams: &[Stream],
    results: &[StreamDownloadResult],
    options: &DownloadOptions,
    is_live_session: bool,
    live_audio_start_ms: Option<i64>,
    events: &mut Vec<ProgressEvent>,
    session: &mut LivePipeMuxSession,
    cancellation_token: &CancellationToken,
) -> Result<()> {
    let mut pipe_index = 0_usize;
    let mut pipe_jobs = Vec::new();
    for (index, result) in results.iter().enumerate() {
        let Some(stream) = streams.get(index) else {
            continue;
        };
        decrypt_stream_files(stream, result, options, events, cancellation_token).await?;
        if stream.media_type == Some(MediaType::Subtitles) {
            let subtitle_write = if !result.files.is_empty() && !options.skip_merge {
                write_subtitle_output_if_needed(
                    stream,
                    &result.files,
                    &result.output_path,
                    &result.temp_dir,
                    options,
                    SubtitleTimingContext {
                        is_live_session,
                        live_audio_start_ms,
                        hls: None,
                        timeline: None,
                    },
                    events,
                )
                .await?
            } else {
                SubtitleWriteOutcome::default()
            };
            if subtitle_write.wrote {
                events.push(ProgressEvent::OutputArtifact(OutputArtifact::new(
                    result.output_path.clone(),
                )));
            }
            continue;
        }
        if result.files.is_empty() {
            pipe_index = pipe_index.saturating_add(1);
            continue;
        }
        pipe_jobs.push((pipe_index, result.files.clone()));
        pipe_index = pipe_index.saturating_add(1);
    }
    session
        .write_stream_files_parallel(pipe_jobs, cancellation_token)
        .await?;
    Ok(())
}

fn live_pipe_indexes(streams: &[Stream]) -> Vec<Option<usize>> {
    let mut pipe_index = 0_usize;
    streams
        .iter()
        .map(|stream| {
            if stream.media_type == Some(MediaType::Subtitles) {
                None
            } else {
                let current = pipe_index;
                pipe_index = pipe_index.saturating_add(1);
                Some(current)
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn stream_indexed_downloads_to_live_pipe(
    downloaded: &[LiveDownloadedBatch],
    options: &DownloadOptions,
    is_live_session: bool,
    live_audio_start_ms: Option<i64>,
    events: &mut Vec<ProgressEvent>,
    session: &mut LivePipeMuxSession,
    pipe_indexes: &[Option<usize>],
    cancellation_token: &CancellationToken,
) -> Result<()> {
    let mut pipe_jobs = Vec::new();
    for item in downloaded {
        let stream = &item.stream;
        let result = &item.result;
        decrypt_stream_files(stream, result, options, events, cancellation_token).await?;
        if stream.media_type == Some(MediaType::Subtitles) {
            let subtitle_write = if !result.files.is_empty() && !options.skip_merge {
                write_subtitle_output_if_needed(
                    stream,
                    &result.files,
                    &result.output_path,
                    &result.temp_dir,
                    options,
                    SubtitleTimingContext {
                        is_live_session,
                        live_audio_start_ms,
                        hls: None,
                        timeline: None,
                    },
                    events,
                )
                .await?
            } else {
                SubtitleWriteOutcome::default()
            };
            if subtitle_write.wrote {
                events.push(ProgressEvent::OutputArtifact(OutputArtifact::new(
                    result.output_path.clone(),
                )));
            }
            continue;
        }
        let pipe_index = pipe_indexes
            .get(item.stream_index)
            .and_then(|value| *value)
            .ok_or_else(|| Error::live("live pipe writer is missing"))?;
        if result.files.is_empty() {
            continue;
        }
        pipe_jobs.push((pipe_index, result.files.clone()));
    }
    session
        .write_stream_files_parallel(pipe_jobs, cancellation_token)
        .await?;
    Ok(())
}

fn live_pipe_output_files(streams: &[Stream], results: &[StreamDownloadResult]) -> Vec<OutputFile> {
    streams
        .iter()
        .zip(results.iter())
        .enumerate()
        .filter_map(|(index, (stream, result))| {
            if stream.media_type == Some(MediaType::Subtitles) {
                return None;
            }
            Some(output_file_from_stream(
                index,
                stream,
                result,
                &result.output_path,
            ))
        })
        .collect()
}

fn live_pipe_names(count: usize) -> Vec<String> {
    let process = std::process::id();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    (0..count)
        .map(|index| format!("haki-dl-pipe-{process}-{stamp}-{index}"))
        .collect()
}

#[cfg(windows)]
type LiveWriter = tokio::net::windows::named_pipe::NamedPipeServer;
#[cfg(unix)]
type LiveWriter = tokio::net::unix::pipe::Sender;

#[derive(Clone)]
struct LivePipeEndpoint(Arc<tokio::sync::Mutex<LivePipeConnection>>);
struct LivePipeConnection {
    #[cfg(unix)]
    path: PathBuf,
    #[cfg(windows)]
    listener: Option<LiveWriter>,
    writer: Option<LiveWriter>,
}
impl LivePipeEndpoint {
    async fn create(name: &str, _dir: &Path) -> Result<Self> {
        #[cfg(windows)]
        let listener = tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .create(format!(r"\\.\pipe\{name}"))?;
        #[cfg(unix)]
        let path = {
            let path = _dir.join(name);
            tokio::task::spawn_blocking(move || {
                use nix::sys::stat::Mode;
                nix::unistd::mkfifo(&path, Mode::S_IRUSR | Mode::S_IWUSR)
                    .map_err(|error| Error::live(error.to_string()))?;
                Ok::<_, Error>(path)
            })
            .await
            .map_err(|_| Error::live("FIFO creation failed"))??
        };
        Ok(Self(Arc::new(tokio::sync::Mutex::new(
            LivePipeConnection {
                #[cfg(unix)]
                path,
                #[cfg(windows)]
                listener: Some(listener),
                writer: None,
            },
        ))))
    }

    async fn write(&self, files: Vec<PathBuf>) -> Result<()> {
        let mut connection = self.0.lock().await;
        if connection.writer.is_none() {
            #[cfg(windows)]
            let writer = {
                let listener = connection
                    .listener
                    .take()
                    .ok_or_else(|| Error::live("pipe closed"))?;
                listener.connect().await?;
                listener
            };
            #[cfg(unix)]
            let writer = loop {
                match tokio::net::unix::pipe::OpenOptions::new().open_sender(&connection.path) {
                    Ok(writer) => break writer,
                    Err(error) if error.raw_os_error() == Some(nix::errno::Errno::ENXIO as i32) => {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            connection.writer = Some(writer);
        }
        let writer = connection
            .writer
            .as_mut()
            .ok_or_else(|| Error::live("pipe closed"))?;
        for file in files {
            let mut input = tokio::fs::File::open(file).await?;
            tokio::io::copy(&mut input, writer).await?;
        }
        Ok(())
    }
}

async fn run_mux_after_done(
    generated_outputs: &[OutputFile],
    delays: &[(PathBuf, i64)],
    options: &DownloadOptions,
    events: &mut Vec<ProgressEvent>,
    cancellation_token: &CancellationToken,
) -> Result<()> {
    let Some(mux_options) = &options.mux_after_done else {
        return Ok(());
    };
    let mut files = output_files_with_imports(
        generated_outputs.to_vec(),
        &options.mux_imports,
        mux_options.skip_sub,
    );
    if files.is_empty() {
        return Err(Error::mux(
            "mux-after-done requires at least one output file",
        ));
    }
    if !(mux_options.muxer == MuxerKind::Mp4forge && mux_options.fallback_muxer.is_some()) {
        validate_mp4forge_mux_after_done(
            mux_options.format,
            mux_options.muxer,
            &files,
            &Mp4forgeSupportMatrix::default(),
        )?;
    }
    let output_base = mux_output_base(generated_outputs, options)?;
    push_mux_after_done_start(
        events,
        &files,
        &output_base,
        mux_options.format,
        mux_options.muxer,
    );
    let staging =
        crate::file_path::directory(output_base.parent().unwrap_or(Path::new("."))).await?;
    let staged_base = staging.path().join("output");
    let staged_path = if mux_options.muxer == MuxerKind::Mp4forge {
        let path = staged_base.with_extension("mp4");
        match run_mp4forge_mux_after_done(&files, &path).await {
            Ok(()) => path,
            Err(error) => {
                let Some(fallback) = mux_options.fallback_muxer else {
                    return Err(error);
                };
                events.push(ProgressEvent::MuxProgress {
                    message: format!(
                        "mp4forge mux-after-done failed; falling back to {}",
                        muxer_name(fallback)
                    ),
                });
                if fallback == MuxerKind::Ffmpeg {
                    probe_imports(&mut files, options, cancellation_token).await?;
                }
                let plan = mp4forge_fallback_mux_command_plan(
                    mux_options,
                    fallback,
                    options,
                    &files,
                    &staging.path().join("fallback"),
                    delays,
                )?;
                run_mux_command_plan(&plan, cancellation_token, events).await?;
                plan.output_path
            }
        }
    } else {
        if mux_options.muxer == MuxerKind::Ffmpeg {
            probe_imports(&mut files, options, cancellation_token).await?;
        }
        let plan = mux_command_plan(mux_options, options, &files, &staged_base, delays)?;
        run_mux_command_plan(&plan, cancellation_token, events).await?;
        plan.output_path
    };
    cancellation_token.check()?;
    let mut cleanup = Vec::new();
    if !mux_options.keep {
        let mut imports = HashSet::new();
        for import in &options.mux_imports {
            imports.insert(tokio::fs::canonicalize(&import.path).await?);
        }
        for file in generated_outputs {
            if mux_options.skip_sub && file.media_type == Some(MediaType::Subtitles) {
                continue;
            }
            if !imports.contains(&tokio::fs::canonicalize(&file.file_path).await?) {
                cleanup.push(file.clone());
            }
        }
    }
    let output_path = finalize_mux_output_path(staged_path, &output_base, &cleanup, events).await?;
    if !cleanup.is_empty() {
        cleanup_mux_inputs(&cleanup, &output_path, events).await?;
    }
    events.push(ProgressEvent::OutputArtifact(OutputArtifact::new(
        output_path,
    )));
    Ok(())
}

async fn probe_imports(
    files: &mut [OutputFile],
    options: &DownloadOptions,
    token: &CancellationToken,
) -> Result<()> {
    let binary = options
        .ffmpeg_binary_path
        .as_deref()
        .unwrap_or(Path::new("ffmpeg"));
    for file in files.iter_mut().filter(|f| f.media_infos.is_empty()) {
        let path = tokio::fs::canonicalize(&file.file_path).await?;
        file.media_infos = token
            .until_cancelled(probe_ffmpeg_media_infos(binary, &path))
            .await??;
    }
    Ok(())
}

fn push_mux_after_done_start(
    events: &mut Vec<ProgressEvent>,
    files: &[OutputFile],
    output_base: &Path,
    format: MuxFormat,
    muxer: MuxerKind,
) {
    for file in files {
        if let Some(name) = file.file_path.file_name().and_then(|value| value.to_str()) {
            events.push(ProgressEvent::MuxProgress {
                message: name.to_string(),
            });
        }
    }
    let target = output_base
        .file_name()
        .and_then(|value| value.to_str())
        .map(|name| format!("{name}{}", mux_extension(format)))
        .unwrap_or_else(|| format!("output{}", mux_extension(format)));
    let message = if muxer == MuxerKind::Mp4forge {
        format!("Muxing to {target} using mp4forge")
    } else {
        format!("Muxing to {target}")
    };
    events.push(ProgressEvent::MuxProgress { message });
}

fn mp4forge_fallback_mux_command_plan(
    mux_options: &MuxAfterDoneOptions,
    fallback_muxer: MuxerKind,
    options: &DownloadOptions,
    files: &[OutputFile],
    output_base: &Path,
    delays: &[(PathBuf, i64)],
) -> Result<MuxCommandPlan> {
    let fallback_options = MuxAfterDoneOptions {
        muxer: fallback_muxer,
        fallback_muxer: None,
        bin_path: None,
        ..mux_options.clone()
    };
    mux_command_plan(&fallback_options, options, files, output_base, delays)
}

fn muxer_name(muxer: MuxerKind) -> &'static str {
    match muxer {
        MuxerKind::Ffmpeg => "ffmpeg",
        MuxerKind::Mkvmerge => "mkvmerge",
        MuxerKind::Mp4forge => "mp4forge",
    }
}

fn mux_command_plan(
    mux_options: &MuxAfterDoneOptions,
    options: &DownloadOptions,
    files: &[OutputFile],
    output_base: &Path,
    delays: &[(PathBuf, i64)],
) -> Result<MuxCommandPlan> {
    match mux_options.muxer {
        MuxerKind::Ffmpeg => plan_timed_ffmpeg_mux(
            options
                .ffmpeg_binary_path
                .clone()
                .or_else(|| mux_options.bin_path.clone())
                .unwrap_or_else(|| PathBuf::from("ffmpeg")),
            files,
            output_base,
            mux_options.format,
            !options.no_date_info,
            None,
            delays,
        ),
        MuxerKind::Mkvmerge => plan_mkvmerge_mux(
            mux_options
                .bin_path
                .clone()
                .or_else(|| options.mkvmerge_binary_path.clone())
                .unwrap_or_else(|| PathBuf::from("mkvmerge")),
            files,
            output_base,
        ),
        MuxerKind::Mp4forge => Err(Error::mux(
            "mp4forge mux-after-done uses a direct backend path",
        )),
    }
}

fn manual_subtitle_mpegts_timestamp(
    stream: &Stream,
    segments: &[MediaSegment],
    index: usize,
    include_skipped_duration: bool,
) -> Option<i64> {
    let segment = segments.get(index)?;
    let skipped_duration = if include_skipped_duration {
        stream
            .skipped_duration
            .filter(|duration| duration.is_finite() && *duration > 0.0)
            .unwrap_or_default()
    } else {
        0.0
    };
    let seconds = segments
        .iter()
        .filter(|candidate| candidate.index < segment.index)
        .map(|candidate| candidate.duration.max(0.0))
        .sum::<f64>()
        + skipped_duration;
    if seconds <= 0.0 || !seconds.is_finite() {
        return None;
    }
    Some((seconds.trunc() * 90_000.0).min(i64::MAX as f64) as i64)
}

#[cfg(feature = "mp4forge")]
async fn run_mp4forge_mux_after_done(files: &[OutputFile], output_path: &Path) -> Result<()> {
    let tracks = files
        .iter()
        .map(|file| mp4forge::mux::MuxTrackSpec::path(file.file_path.clone()))
        .collect::<Vec<_>>();
    let request = mp4forge::mux::MuxRequest::new(tracks);
    let output_path = output_path.to_path_buf();
    // A large stack is required for nested mux futures. Reuse this runtime
    // and wait for the dedicated thread without occupying a blocking worker.
    let runtime = tokio::runtime::Handle::current();
    let (done, result) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("haki-dl-mp4forge-mux".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            let outcome = runtime
                .block_on(mp4forge::mux::mux_to_path_async(&request, &output_path))
                .map_err(|error| Error::mux(error.to_string()));
            let _ = done.send(outcome);
        })?;
    result
        .await
        .map_err(|_| Error::mux("mp4forge mux worker failed"))?
}

#[cfg(not(feature = "mp4forge"))]
async fn run_mp4forge_mux_after_done(_files: &[OutputFile], _output_path: &Path) -> Result<()> {
    Err(Error::mux(
        "mp4forge mux-after-done requires the mp4forge feature",
    ))
}

async fn run_mux_command_plan(
    plan: &MuxCommandPlan,
    cancellation_token: &CancellationToken,
    events: &mut Vec<ProgressEvent>,
) -> Result<()> {
    push_debug_event(
        events,
        format!("{}: {}", plan.program.display(), plan.arguments),
    );
    let mut args = split_command_arguments(&plan.arguments)?;
    let retry = plan
        .output_path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("mkv"))
        && args.first().is_some_and(|a| a == "-loglevel")
        && args
            .last()
            .is_some_and(|s| Path::new(s) == plan.output_path);
    if retry {
        args.pop();
    }
    let mut cmd = Command::new(&plan.program);
    cmd.args(args).current_dir(&plan.working_directory);
    run_media_process(
        cmd,
        retry.then_some(plan.output_path.as_path()),
        cancellation_token,
        |bytes| push_mux_stderr_warnings(bytes, events),
    )
    .await?;
    if !tokio::fs::try_exists(&plan.output_path).await? {
        return Err(Error::mux("media process did not create the output file"));
    }
    Ok(())
}

// For FFmpeg Matroska output the caller leaves the private staging path off
// the command. Only a missing packet timestamp warrants a second attempt.
pub(crate) async fn run_media_process(
    mut cmd: Command,
    staged_mkv: Option<&Path>,
    cancellation_token: &CancellationToken,
    mut diagnostics: impl FnMut(&[u8]),
) -> Result<()> {
    for attempt in 0..=1 {
        cancellation_token.check()?;
        if let Some(path) = staged_mkv {
            if attempt == 1 {
                diagnostics(b"Retrying Matroska mux with missing packet timestamps filled");
                // Keep every known PTS/DTS (including reordered frames).
                cmd.args(["-y", "-bsf:v", r"setts=pts=if(eq(PTS\,NOPTS)\,if(eq(DTS\,NOPTS)\,PREV_OUTPTS\,DTS)\,PTS):dts=if(eq(DTS\,NOPTS)\,PREV_OUTDTS\,DTS)"]);
            }
            cmd.arg(path);
        }
        // Retain the arguments, not a second output, for a possible retry.
        let mut child = cmd
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| Error::mux(error.to_string()))?;
        let stderr_handle = child.stderr.take().map(|mut stderr| {
            tokio::spawn(async move {
                let mut tail = Vec::new();
                let mut chunk = [0; 8192];
                loop {
                    let n = stderr.read(&mut chunk).await?;
                    if n == 0 {
                        return Ok(tail);
                    }
                    if tail.len() + n > 256 * 1024 {
                        tail.drain(..128 * 1024);
                    }
                    tail.extend_from_slice(&chunk[..n]);
                }
            })
        });
        let result = wait_child_with_cancellation(&mut child, cancellation_token).await;
        let bytes = collect_mux_child_stderr(stderr_handle).await?;
        let status = result?;
        if status.success() {
            diagnostics(&bytes);
            return Ok(());
        }
        if attempt != 0
            || staged_mkv.is_none()
            || !String::from_utf8_lossy(&bytes)
                .contains("Can't write packet with unknown timestamp")
        {
            diagnostics(&bytes);
            break;
        }
        let original = cmd.as_std();
        let mut next = Command::new(original.get_program());
        next.args(
            original
                .get_args()
                .take(original.get_args().len().saturating_sub(1)),
        );
        if let Some(dir) = original.get_current_dir() {
            next.current_dir(dir);
        }
        cmd = next;
    }
    Err(Error::mux("media process failed"))
}

async fn wait_child_with_cancellation(
    child: &mut TokioChild,
    cancellation_token: &CancellationToken,
) -> Result<std::process::ExitStatus> {
    tokio::select! {
        result = child.wait() => Ok(result?),
        _ = cancellation_token.cancelled() => {
            let _ = child.kill().await;
            Err(Error::UserCancelled)
        }
    }
}

fn spawn_live_pipe_mux_command_plan(plan: &MuxCommandPlan) -> Result<TokioChild> {
    let args = split_command_arguments(&plan.arguments)?;
    Command::new(&plan.program)
        .kill_on_drop(true)
        .args(args)
        .current_dir(&plan.working_directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| Error::mux(error.to_string()))
}

async fn collect_mux_child_stderr(
    handle: Option<tokio::task::JoinHandle<std::io::Result<Vec<u8>>>>,
) -> Result<Vec<u8>> {
    match handle {
        Some(handle) => match handle.await {
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(error)) => Err(Error::mux(error.to_string())),
            Err(_) => Err(Error::mux("media process stderr reader failed")),
        },
        None => Ok(Vec::new()),
    }
}

fn push_mux_stderr_warnings(stderr_bytes: &[u8], events: &mut Vec<ProgressEvent>) {
    let stderr = redact_secrets(&String::from_utf8_lossy(stderr_bytes));
    for line in stderr.lines().map(str::trim_end) {
        if line.is_empty() {
            continue;
        }
        events.push(ProgressEvent::ExternalToolOutput {
            message: line.to_string(),
        });
    }
}

fn split_command_arguments(input: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quote = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && in_quote {
            match chars.peek().copied() {
                Some('"') => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                    continue;
                }
                _ => {
                    current.push(ch);
                    continue;
                }
            }
        }
        if ch == '"' {
            in_quote = !in_quote;
            continue;
        }
        if ch.is_whitespace() && !in_quote {
            if !current.is_empty() {
                args.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push(ch);
    }
    if in_quote {
        return Err(Error::mux(
            "mux command arguments contain an unterminated quote",
        ));
    }
    if !current.is_empty() {
        args.push(current);
    }
    Ok(args)
}

fn mux_output_base(generated_outputs: &[OutputFile], options: &DownloadOptions) -> Result<PathBuf> {
    let first = generated_outputs
        .first()
        .ok_or_else(|| Error::mux("mux-after-done requires generated outputs"))?;
    let directory = first.file_path.parent().unwrap_or_else(|| Path::new(""));
    let name = match &options.save_name {
        Some(value) if !value.is_empty() => value.clone(),
        _ => first
            .file_path
            .file_stem()
            .and_then(|value| value.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| "output".to_string()),
    };
    Ok(directory.join(crate::selection::bounded_name(
        &valid_file_name(&name, "_", true),
        ".MUX",
        232,
    )))
}

fn output_file_from_stream(
    index: usize,
    stream: &Stream,
    result: &StreamDownloadResult,
    path: &Path,
) -> OutputFile {
    let mut output = OutputFile::new(i32_from_usize(index), path.to_path_buf());
    output.media_type = stream.media_type;
    output.lang_code = stream.language.clone();
    output.description = stream.name.clone();
    output.media_infos = if result.media_infos.is_empty() {
        vec![MediaInfo {
            base_info: stream.codecs.clone(),
            bitrate: stream.bandwidth.map(|value| value.to_string()),
            resolution: stream.resolution.clone(),
            media_type: stream.media_type.map(media_type_name).map(str::to_string),
            ..MediaInfo::default()
        }]
    } else {
        result.media_infos.clone()
    };
    output
}

fn realtime_decrypt_hooks(
    options: &DownloadOptions,
    cancellation_token: &CancellationToken,
) -> DownloadHooks {
    if !options.mp4_real_time_decryption {
        return DownloadHooks::default();
    }
    let options = Arc::new(options.clone());
    let cancellation_token = cancellation_token.clone();
    let mp4forge_fragment_info_paths = Arc::new(Mutex::new(BTreeMap::<
        String,
        Arc<tempfile::TempPath>,
    >::new()));

    let segment_options = Arc::clone(&options);
    let segment_cancellation = cancellation_token.clone();
    let segment_fragment_info_paths = Arc::clone(&mp4forge_fragment_info_paths);
    let segment_completed: SegmentCompletedHook = Arc::new(move |context| {
        let options = Arc::clone(&segment_options);
        let cancellation_token = segment_cancellation.clone();
        let fragment_info_paths = Arc::clone(&segment_fragment_info_paths);
        Box::pin(async move {
            let mut events = Vec::new();
            if context.is_init {
                if !matches!(
                    options.decryption_engine,
                    DecryptionEngine::Mp4decrypt | DecryptionEngine::Mp4forge
                ) || !matches!(
                    context.segment.encryption.method,
                    EncryptionMethod::Cenc | EncryptionMethod::SampleAes
                ) {
                    return Ok(events);
                }
                if options.decryption_engine == DecryptionEngine::Mp4forge {
                    let copy_path =
                        copy_mp4forge_fragment_info_init(&context.actual_file_path).await?;
                    {
                        let mut guard = fragment_info_paths.lock().map_err(|_| {
                            Error::config("realtime decrypt state lock was poisoned")
                        })?;
                        guard.insert(context.stream_id.clone(), Arc::new(copy_path));
                    }
                }
                let decrypt_result = run_external_decrypt_in_place(
                    &context.stream,
                    Some(&context.segment),
                    &context.actual_file_path,
                    None,
                    &options,
                    &mut events,
                    &cancellation_token,
                )
                .await;
                if decrypt_result.is_err()
                    && options.decryption_engine == DecryptionEngine::Mp4forge
                {
                    fragment_info_paths
                        .lock()
                        .map_err(|_| Error::config("realtime decrypt state lock was poisoned"))?
                        .remove(&context.stream_id);
                }
                decrypt_result?;
                return Ok(events);
            }

            if !matches!(
                context.segment.encryption.method,
                EncryptionMethod::Cenc | EncryptionMethod::SampleAes
            ) {
                return Ok(events);
            }
            let stored_fragment_info = if options.decryption_engine == DecryptionEngine::Mp4forge {
                let guard = fragment_info_paths
                    .lock()
                    .map_err(|_| Error::config("realtime decrypt state lock was poisoned"))?;
                guard.get(&context.stream_id).cloned()
            } else {
                None
            };
            let init_path = if options.decryption_engine == DecryptionEngine::Mp4forge {
                stored_fragment_info
                    .as_deref()
                    .map(|path| path.as_ref())
                    .or(context.init_file_path.as_deref())
            } else {
                context.init_file_path.as_deref()
            };
            run_external_decrypt_in_place(
                &context.stream,
                Some(&context.segment),
                &context.actual_file_path,
                init_path,
                &options,
                &mut events,
                &cancellation_token,
            )
            .await?;
            Ok(events)
        })
    });

    let cleanup_fragment_info_paths = Arc::clone(&mp4forge_fragment_info_paths);
    let stream_completed: StreamCompletedHook = Arc::new(move |stream_id| {
        let fragment_info_paths = Arc::clone(&cleanup_fragment_info_paths);
        Box::pin(async move {
            fragment_info_paths
                .lock()
                .map_err(|_| Error::config("realtime decrypt state lock was poisoned"))?
                .remove(&stream_id);
            Ok(Vec::new())
        })
    });

    DownloadHooks {
        segment_completed: Some(segment_completed),
        stream_completed: Some(stream_completed),
        recovery: None,
    }
}

async fn decrypt_stream_files(
    stream: &Stream,
    result: &StreamDownloadResult,
    _options: &DownloadOptions,
    _events: &mut Vec<ProgressEvent>,
    _cancellation_token: &CancellationToken,
) -> Result<()> {
    let Some(playlist) = &stream.playlist else {
        return Ok(());
    };
    let media_segments = playlist
        .media_parts
        .iter()
        .flat_map(|part| part.media_segments.iter())
        .collect::<Vec<_>>();
    let files = result.files.iter().filter(|path| {
        !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("_init"))
    });
    for (segment, path) in media_segments.iter().zip(files) {
        if matches!(
            segment.encryption.method,
            EncryptionMethod::Cenc | EncryptionMethod::SampleAes | EncryptionMethod::Unknown
        ) {
            continue;
        }
        decrypt_segment_file(segment, path).await?;
    }
    Ok(())
}

async fn copy_mp4forge_fragment_info_init(init_path: &Path) -> Result<tempfile::TempPath> {
    let parent = init_path.parent().unwrap_or_else(|| Path::new("."));
    let copy_path = tempfile::NamedTempFile::new_in(parent)?.into_temp_path();
    tokio::fs::copy(init_path, &copy_path).await?;
    Ok(copy_path)
}

async fn external_decrypt_if_needed(
    stream: Option<&Stream>,
    source_path: &Path,
    options: &DownloadOptions,
    events: &mut Vec<ProgressEvent>,
    cancellation_token: &CancellationToken,
) -> Result<PathBuf> {
    let Some(stream) = stream else {
        return Ok(source_path.to_path_buf());
    };
    if !stream_requires_external_decrypt(stream) {
        return Ok(source_path.to_path_buf());
    }
    if options.mp4_real_time_decryption {
        return Ok(source_path.to_path_buf());
    }
    run_external_decrypt_in_place(
        stream,
        None,
        source_path,
        None,
        options,
        events,
        cancellation_token,
    )
    .await?;
    Ok(source_path.to_path_buf())
}

async fn run_external_decrypt_in_place(
    stream: &Stream,
    segment: Option<&MediaSegment>,
    source_path: &Path,
    init_path: Option<&Path>,
    options: &DownloadOptions,
    events: &mut Vec<ProgressEvent>,
    cancellation_token: &CancellationToken,
) -> Result<()> {
    let file_info = read_mp4_protection_info_from_path(source_path).await?;
    let init_info =
        init_path.map(|path| async move { read_mp4_protection_info_from_path(path).await });
    let init_info = match init_info {
        Some(future) => future.await?,
        None => crate::decrypt::Mp4ProtectionInfo::default(),
    };
    let mut kid = preferred_decrypt_kid(stream, segment, &init_info, &file_info);
    let program = options
        .decryption_binary_path
        .clone()
        .unwrap_or_else(|| default_decrypt_program(options.decryption_engine));
    if kid.as_deref().unwrap_or_default().is_empty()
        && options.decryption_engine == DecryptionEngine::ShakaPackager
    {
        kid = read_shaka_missing_key_id(&program, source_path).await?;
    }
    let Some((keys, selected)) = select_supplied_decrypt_key(
        options,
        kid.as_deref(),
        init_info.is_multi_drm || file_info.is_multi_drm,
        Some(stream_identity(stream)),
        events,
    )
    .await?
    else {
        return Ok(());
    };
    let stream_id = Some(stream_identity(stream));
    push_decrypt_protection_logs(
        events,
        stream_id.clone(),
        &init_info,
        &file_info,
        kid.as_deref(),
    );
    events.push(ProgressEvent::DecryptProgress {
        stream_id: stream_id.clone(),
        message: format!(
            "Decrypting using {}...",
            decryption_engine_name(options.decryption_engine)
        ),
    });
    let staging =
        crate::file_path::directory(source_path.parent().unwrap_or(Path::new("."))).await?;
    let dest = staging
        .path()
        .join("output")
        .with_extension(source_path.extension().unwrap_or_default());
    if options.decryption_engine == DecryptionEngine::Mp4forge {
        push_debug_event(events, "FileName: mp4forge (in-process)");
        push_debug_event(
            events,
            format!(
                "Arguments: {}",
                mp4forge_decrypt_debug_arguments(keys.len(), source_path, &dest, init_path)
            ),
        );
        run_mp4forge_decrypt_in_place(source_path, &dest, init_path, &keys, &selected).await?;
        return install_processed_file(&dest, source_path).await;
    }
    let command_source = staging
        .path()
        .join("input")
        .with_extension(source_path.extension().unwrap_or_default());
    let command_init = match (options.decryption_engine, init_path) {
        (DecryptionEngine::Mp4decrypt, init) => {
            stage_input(source_path, &command_source).await?;
            if let Some(path) = init {
                let copy = staging.path().join("init.mp4");
                stage_input(path, &copy).await?;
                Some(copy)
            } else {
                None
            }
        }
        (_, Some(init)) => {
            combine_files(&[init.to_owned(), source_path.to_owned()], &command_source).await?;
            None
        }
        (_, None) => {
            stage_input(source_path, &command_source).await?;
            None
        }
    };
    let command = external_decrypt_command(
        options.decryption_engine,
        &keys,
        &selected,
        kid.as_deref(),
        &command_source,
        &dest,
        command_init.as_deref(),
    )?;
    let command_arguments = redact_secrets(&command.arguments.join(" "));
    push_debug_event(
        events,
        format!(
            "FileName: {}",
            redact_secrets(&program.display().to_string())
        ),
    );
    push_debug_event(events, format!("Arguments: {command_arguments}"));
    let mut process = Command::new(program);
    if let Some(directory) = &command.working_directory {
        process.current_dir(directory);
    }
    let mut child = process
        .args(&command.arguments)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| Error::decrypt(format!("cannot start decryption tool: {error}")))?;
    let status = wait_child_with_cancellation(&mut child, cancellation_token).await?;
    if !status.success() {
        return Err(Error::decrypt(format!(
            "decryption tool exited with {status}"
        )));
    }
    install_processed_file(&dest, source_path).await
}

async fn stage_input(source: &Path, dest: &Path) -> Result<()> {
    if tokio::fs::hard_link(source, dest).await.is_err() {
        tokio::fs::copy(source, dest).await?;
    }
    Ok(())
}

fn mp4forge_decrypt_debug_arguments(
    key_count: usize,
    source_path: &Path,
    dest: &Path,
    init_path: Option<&Path>,
) -> String {
    let mut args = Vec::new();
    for _ in 0..key_count {
        args.push("--key <redacted>".to_string());
    }
    if let Some(init_path) = init_path {
        args.push("--fragments-info".to_string());
        args.push(quoted_debug_path_arg(init_path));
    }
    args.push(quoted_debug_path_arg(source_path));
    args.push(quoted_debug_path_arg(dest));
    args.join(" ")
}

fn quoted_debug_path_arg(path: &Path) -> String {
    let value = path.to_string_lossy().replace('"', "\\\"");
    format!("\"{value}\"")
}

#[cfg(feature = "mp4forge")]
async fn run_mp4forge_decrypt_in_place(
    source_path: &Path,
    dest: &Path,
    init_path: Option<&Path>,
    keys: &[String],
    selected: &SelectedKey,
) -> Result<()> {
    let mut options = mp4forge::decrypt::DecryptOptions::new();
    for key in normalized_mp4decrypt_keys(keys, selected) {
        options
            .add_key_spec(&key)
            .map_err(|error| Error::decrypt(error.to_string()))?;
    }
    if let Some(init_path) = init_path {
        options.set_fragments_info_bytes(tokio::fs::read(init_path).await?);
    }
    mp4forge::decrypt::decrypt_file_async(source_path, dest, &options)
        .await
        .map_err(|error| Error::decrypt(error.to_string()))?;
    if !tokio::fs::try_exists(dest).await? {
        return Err(Error::decrypt(
            "mp4forge decrypt did not create the output file",
        ));
    }
    Ok(())
}

#[cfg(not(feature = "mp4forge"))]
async fn run_mp4forge_decrypt_in_place(
    _source_path: &Path,
    _dest: &Path,
    _init_path: Option<&Path>,
    _keys: &[String],
    _selected: &SelectedKey,
) -> Result<()> {
    Err(Error::decrypt(
        "mp4forge decryption requires the mp4forge feature",
    ))
}

fn stream_requires_external_decrypt(stream: &Stream) -> bool {
    stream_encryption_methods(stream)
        .into_iter()
        .any(|method| matches!(method, EncryptionMethod::Cenc | EncryptionMethod::SampleAes))
}

async fn read_mp4_protection_info_from_path(
    path: &Path,
) -> Result<crate::decrypt::Mp4ProtectionInfo> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut data = Vec::new();
    let mut limited = tokio::io::AsyncReadExt::take(&mut file, 1024 * 1024);
    limited.read_to_end(&mut data).await?;
    Ok(read_mp4_protection_info(&data))
}

async fn read_shaka_missing_key_id(program: &Path, source_path: &Path) -> Result<Option<String>> {
    let staging =
        crate::file_path::directory(source_path.parent().unwrap_or(Path::new("."))).await?;
    stage_input(source_path, &staging.path().join("input.webm")).await?;
    let key_id = "00000000000000000000000000000000";
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new(program)
            .stdin(Stdio::null())
            .arg("--quiet")
            .arg("--enable_raw_key_decryption")
            .current_dir(staging.path())
            .kill_on_drop(true)
            .arg("input=input.webm,stream=0,output=output.webm")
            .arg("--keys")
            .arg(format!("key_id={key_id}:key={key_id}"))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output(),
    )
    .await
    .map_err(|_| Error::decrypt("media probe timed out"))?
    .map_err(|error| Error::decrypt(error.to_string()))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let regex = regex::Regex::new(r"Key for key_id=([0-9a-f]+) was not found")
        .map_err(|error| Error::decrypt(error.to_string()))?;
    Ok(regex
        .captures(&stderr)
        .and_then(|captures| captures.get(1))
        .map(|capture| capture.as_str().to_string())
        .filter(|value| !value.is_empty()))
}

fn stream_encryption_methods(stream: &Stream) -> Vec<EncryptionMethod> {
    stream_encryption_segments(stream)
        .into_iter()
        .map(|segment| segment.encryption.method)
        .collect()
}

fn stream_media_segments(stream: &Stream) -> Vec<MediaSegment> {
    stream
        .playlist
        .as_ref()
        .map(|playlist| {
            playlist
                .media_parts
                .iter()
                .flat_map(|part| part.media_segments.iter().cloned())
                .collect()
        })
        .unwrap_or_default()
}

fn external_decrypt_command(
    engine: DecryptionEngine,
    keys: &[String],
    selected: &SelectedKey,
    kid: Option<&str>,
    source: &Path,
    dest: &Path,
    init: Option<&Path>,
) -> Result<ExternalDecryptCommand> {
    let key_value = selected
        .key_pair
        .split_once(':')
        .map(|(_, key)| key)
        .unwrap_or(selected.key_pair.as_str());
    let arguments = match engine {
        DecryptionEngine::Mp4forge => {
            return Err(Error::decrypt("mp4forge decryption is handled in process"));
        }
        DecryptionEngine::Mp4decrypt => {
            let mut args = Vec::new();
            for key in normalized_mp4decrypt_keys(keys, selected) {
                args.push("--key".to_string());
                args.push(match selected.track_id.as_deref() {
                    Some(track_id) => {
                        let value = key.split_once(':').map(|(_, key)| key).unwrap_or(&key);
                        format!("{track_id}:{value}")
                    }
                    None => key,
                });
            }
            if let Some(init) = init {
                args.push("--fragments-info".to_string());
                args.push(mp4decrypt_fragment_info_arg(source, init));
            }
            args.push(mp4decrypt_path_arg(source));
            args.push(mp4decrypt_path_arg(dest));
            args
        }
        DecryptionEngine::ShakaPackager => {
            let key_id = selected
                .track_id
                .as_deref()
                .map(|_| "00000000000000000000000000000000")
                .or_else(|| {
                    selected
                        .key_pair
                        .split_once(':')
                        .map(|(key_id, _)| key_id)
                        .filter(|key_id| !key_id.is_empty())
                })
                .or(kid)
                .unwrap_or_default();
            let label = selected
                .track_id
                .as_deref()
                .map(|track_id| format!("label={track_id}:"))
                .unwrap_or_default();
            vec![
                "--quiet".to_string(),
                "--enable_raw_key_decryption".to_string(),
                format!(
                    "input={},stream=0,output={}",
                    mp4decrypt_path_arg(source),
                    mp4decrypt_path_arg(dest)
                ),
                "--keys".to_string(),
                format!("{label}key_id={key_id}:key={key_value}"),
            ]
        }
        DecryptionEngine::Ffmpeg => vec![
            "-loglevel".to_string(),
            "error".to_string(),
            "-nostdin".to_string(),
            "-decryption_key".to_string(),
            key_value.to_string(),
            "-i".to_string(),
            source.to_string_lossy().to_string(),
            "-c".to_string(),
            "copy".to_string(),
            dest.to_string_lossy().to_string(),
        ],
    };
    Ok(ExternalDecryptCommand {
        arguments,
        working_directory: if matches!(
            engine,
            DecryptionEngine::Mp4decrypt | DecryptionEngine::ShakaPackager
        ) {
            source
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .map(Path::to_path_buf)
        } else {
            None
        },
    })
}

fn normalized_mp4decrypt_keys(keys: &[String], selected: &SelectedKey) -> Vec<String> {
    if keys.len() == 1 && !keys[0].contains(':') && selected.key_pair.contains(':') {
        return vec![selected.key_pair.clone()];
    }
    keys.to_vec()
}

fn mp4decrypt_path_arg(path: &Path) -> String {
    path.file_name()
        .and_then(|value| value.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| path.to_string_lossy().to_string())
}

fn mp4decrypt_fragment_info_arg(source: &Path, init: &Path) -> String {
    if source.parent() == init.parent() {
        return mp4decrypt_path_arg(init);
    }
    init.to_string_lossy().to_string()
}

fn decryption_engine_name(engine: DecryptionEngine) -> &'static str {
    match engine {
        DecryptionEngine::Mp4forge => "mp4forge",
        DecryptionEngine::Mp4decrypt => "MP4DECRYPT",
        DecryptionEngine::ShakaPackager => "SHAKA_PACKAGER",
        DecryptionEngine::Ffmpeg => "FFMPEG",
    }
}

fn default_decrypt_program(engine: DecryptionEngine) -> PathBuf {
    match engine {
        DecryptionEngine::Mp4forge => PathBuf::from("mp4forge"),
        DecryptionEngine::Mp4decrypt => PathBuf::from("mp4decrypt"),
        DecryptionEngine::ShakaPackager => PathBuf::from("shaka-packager"),
        DecryptionEngine::Ffmpeg => PathBuf::from("ffmpeg"),
    }
}

async fn decrypt_segment_file(segment: &MediaSegment, path: &Path) -> Result<()> {
    match segment.encryption.method {
        EncryptionMethod::None => Ok(()),
        EncryptionMethod::Aes128
        | EncryptionMethod::Aes128Ecb
        | EncryptionMethod::Chacha20
        | EncryptionMethod::SampleAesCtr => {
            decrypt_hls_segment_file(
                path,
                segment.encryption.method,
                segment.encryption.key.as_deref(),
                segment.encryption.iv.as_deref(),
            )
            .await
        }
        EncryptionMethod::SampleAes | EncryptionMethod::Cenc => Err(Error::decrypt(
            "encrypted stream requires an external decrypt pipeline",
        )),
        EncryptionMethod::Unknown => Ok(()),
    }
}

fn stream_is_live(stream: &Stream) -> bool {
    stream
        .playlist
        .as_ref()
        .is_some_and(|playlist| playlist.is_live)
}

fn stream_matches_id(stream: &Stream, id: &str) -> bool {
    stream.id == id
        || stream.group_id.as_deref() == Some(id)
        || stream.url == id
        || stream.name.as_deref() == Some(id)
}

fn stream_identity(stream: &Stream) -> String {
    if !stream.id.is_empty() {
        return stream.id.clone();
    }
    stream
        .group_id
        .clone()
        .unwrap_or_else(|| stream.url.clone())
}

fn media_type_name(media_type: crate::manifest::MediaType) -> &'static str {
    match media_type {
        crate::manifest::MediaType::Audio => "audio",
        crate::manifest::MediaType::Video => "video",
        crate::manifest::MediaType::Subtitles => "subtitles",
        crate::manifest::MediaType::ClosedCaptions => "closed_captions",
    }
}

fn i32_from_usize(value: usize) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}
