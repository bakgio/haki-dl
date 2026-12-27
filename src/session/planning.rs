//! Resolve source filters and DASH periods before requesting selected playlists.
use super::*;

pub(super) struct Selection {
    pub streams: Vec<Stream>,
    pub prompt_parts: bool,
    pub dash_vod: bool,
    pub dash_range: bool,
    pub coverage: Option<crate::dash::TrackContext>,
}

pub(super) async fn resolve(
    kind: LoadedSourceKind,
    manifest: &mut Manifest,
    request: &mut DownloadRequest,
    transport: &DefaultHttpClient,
    config: &mut ParserConfig,
    events: &mut Vec<ProgressEvent>,
    log_plan: &LogFilePlan,
) -> Result<Selection> {
    // Resolve exclusions against the whole presentation, including periods
    // whose codecs prevent them from sharing a track with the main program.
    let dash_vod = kind == LoadedSourceKind::Dash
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
                        request,
                        transport,
                        config,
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
                events,
                log_plan,
                request.options.log_level,
            )
            .await?;
            manifest.streams.retain(|s| s.segments_count() > 0);
        }
        manifest.streams = exclude_dash_tracks(std::mem::take(&mut manifest.streams), request)?;
        if prompt_parts {
            let drop = crate::vod::prompt(&manifest.streams, request, transport, config).await?;
            crate::vod::drop_parts(&mut manifest.streams, &drop)?;
            request.options.vod_drop_parts.extend(drop);
        }
        let range = request.options.custom_range.as_ref().filter(|_| dash_range);
        manifest.streams = plan_dash_vod(
            std::mem::take(&mut manifest.streams),
            request,
            &labels,
            range,
        )?;
        if request.stream_selector == StreamSelector::Auto {
            crate::vod::prefer_complete_tracks(&mut manifest.streams, &labels);
        }
    }
    // Static DASH lists the whole presentation. HLS must resolve selection
    // first so an excluded rendition never triggers a playlist request.
    let mut selected =
        if request.options.vod_list_parts && kind == LoadedSourceKind::Dash && !manifest.is_live {
            std::mem::take(&mut manifest.streams)
        } else {
            select_streams(manifest, request).await?
        };
    if kind == LoadedSourceKind::Hls {
        // Several selected variants can refer to the same media playlist.
        let mut urls = std::collections::BTreeSet::new();
        selected.retain(|stream| urls.insert(stream.url.clone()));
    }
    if request.options.vod_list_parts && selected.is_empty() {
        return Err(Error::compatibility("no streams were selected"));
    }
    if selected_requires_playlist_fetch(kind, &selected) {
        push_session_log(
            events,
            log_plan,
            request.options.log_level,
            LogLevel::Info,
            "Parsing streams...",
        )
        .await;
        match kind {
            LoadedSourceKind::Hls => {
                request
                    .cancellation_token
                    .until_cancelled(
                        hls_parser_for_transport(transport).fetch_playlists(&mut selected, config),
                    )
                    .await??;
            }
            LoadedSourceKind::Dash => {
                DashParser::new().process_stream_urls(&mut selected, config)?;
            }
            LoadedSourceKind::Mss => {
                MssParser::new().process_stream_urls(&mut selected, config)?;
            }
            LoadedSourceKind::BinaryData => {}
            _ => {}
        }
        push_parser_diagnostics(events, log_plan, request.options.log_level, config).await;
    }
    if kind == LoadedSourceKind::Dash
        && !preindex
        && !request.options.vod_list_parts
        && request.options.custom_range.is_some()
    {
        request
            .cancellation_token
            .until_cancelled(DashParser::new().resolve_segment_indexes(
                &mut selected,
                transport,
                config,
            ))
            .await??;
        push_parser_diagnostics(events, log_plan, request.options.log_level, config).await;
    }
    Ok(Selection {
        streams: selected,
        prompt_parts,
        dash_vod,
        dash_range,
        coverage: (dash_vod && !explicit_filters).then_some(labels),
    })
}
