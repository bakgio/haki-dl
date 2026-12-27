use haki_dl::{
    DashParser, Error, HlsParser, ParserConfig, Result, Stream, StreamFilter, filter_drop,
    filter_keep, live::apply_catchup, parse_webvtt, vod,
};

#[tokio::test]
async fn scoped_overrides_apply_only_to_the_chosen_rendition() -> Result<()> {
    use haki_dl::{CustomHlsScope, EncryptionMethod, MediaType};
    let root = tempfile::tempdir()?;
    let path = root.path().join("media.m3u8");
    std::fs::write(&path, "#EXTM3U\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n")?;
    let mut tracks =
        [None, Some(MediaType::Audio), Some(MediaType::Subtitles)].map(|media_type| Stream {
            media_type,
            url: path.to_string_lossy().to_string(),
            ..Default::default()
        });
    let mut config = ParserConfig {
        custom_hls_scope: CustomHlsScope::Audio,
        custom_method: Some(EncryptionMethod::Unknown),
        ..Default::default()
    };
    HlsParser::new()
        .fetch_playlists(&mut tracks, &mut config)
        .await?;
    for track in tracks {
        let p = track
            .playlist
            .ok_or_else(|| Error::config("playlist missing"))?;
        let method = p.media_parts[0].media_segments[0].encryption.method;
        assert_eq!(
            method == EncryptionMethod::Unknown,
            track.media_type == Some(MediaType::Audio)
        );
    }
    Ok(())
}

#[test]
fn period_continuity_preserves_ranges_and_uses_the_current_live_ladder() -> Result<()> {
    use haki_dl::live::compute_live_wait_seconds;
    let url = "https://example.test/manifest.mpd";
    let config = ParserConfig::default();
    let xml = r#"<MPD type="dynamic" minimumUpdatePeriod="PT2.2S">
    <Period id="first" duration="PT2S"><AdaptationSet mimeType="video/mp4">
    <Representation id="old" bandwidth="1000"><SegmentList duration="2"><SegmentURL media="clip.mp4" mediaRange="10-19"/></SegmentList></Representation>
    <Representation id="gone" bandwidth="4000"><SegmentList duration="2"><SegmentURL media="other.mp4"/></SegmentList></Representation>
    </AdaptationSet></Period>
    <Period id="second" duration="PT4S"><AdaptationSet mimeType="video/mp4">
    <Representation id="new" bandwidth="1000"><SegmentList duration="2"><SegmentURL media="clip.mp4" mediaRange="10-19"/><SegmentURL media="clip.mp4" mediaRange="20-29"/><SegmentURL media="clip.mp4" mediaRange="20-29"/></SegmentList></Representation>
    </AdaptationSet></Period></MPD>"#;
    let parser = DashParser::new();
    let mut tracks = parser.parse(xml, url, &config)?.streams;
    assert_eq!(tracks.len(), 1);
    let list = tracks[0]
        .playlist
        .as_ref()
        .ok_or_else(|| Error::config("playlist"))?;
    assert_eq!(
        list.media_parts
            .iter()
            .flat_map(|p| &p.media_segments)
            .map(|s| s.start_range)
            .collect::<Vec<_>>(),
        [Some(10), Some(20)]
    );
    assert_eq!(compute_live_wait_seconds(&tracks, None), 3);
    assert_eq!(compute_live_wait_seconds(&tracks, Some(28)), 28);
    parser.refresh_streams(&mut tracks, &xml.replace("dynamic", "static"), url, &config)?;
    assert!(tracks[0].playlist.as_ref().is_some_and(|p| !p.is_live));
    Ok(())
}

#[test]
fn template_inherits_timing_and_distinguishes_description_tracks() -> Result<()> {
    let xml = r#"<MPD type="static" mediaPresentationDuration="PT6S">
    <Period id="one" duration="PT3S"><AdaptationSet mimeType="audio/mp4" lang="en">
    <SegmentTemplate startNumber="10" media="a-$Number%08x$.m4s"><SegmentTimeline><S d="1" r="2"/></SegmentTimeline><Initialization sourceURL="init.mp4" range="0-99"/></SegmentTemplate>
    <Representation id="a" bandwidth="128"><SegmentTemplate timescale="1"/></Representation></AdaptationSet></Period>
    <Period id="two" duration="PT3S"><AdaptationSet mimeType="audio/mp4" lang="en">
    <Representation id="b" bandwidth="128"><SegmentTemplate startNumber="10" media="b-$Number%02X$.m4s" duration="1"/></Representation></AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" lang="en"><Accessibility schemeIdUri="urn:tva:metadata:cs:AudioPurposeCS:2007" value="1"/>
    <Representation id="ad" bandwidth="128"><SegmentTemplate media="description-$Number$.m4s" duration="1"/></Representation>
    </AdaptationSet></Period></MPD>"#;
    let tracks = DashParser::new()
        .parse(
            xml,
            "https://example.test/list.mpd",
            &ParserConfig::default(),
        )?
        .streams;
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].segments_count(), 6);
    let list = tracks[0]
        .playlist
        .as_ref()
        .ok_or_else(|| Error::config("playlist"))?;
    assert!(
        list.media_init
            .as_ref()
            .is_some_and(|s| s.url.ends_with("/init.mp4") && s.stop_range() == Some(99))
    );
    assert!(
        list.media_parts[0].media_segments[0]
            .url
            .ends_with("/a-0000000a.m4s")
    );
    assert!(
        list.media_parts[1].media_segments[0]
            .url
            .ends_with("/b-0A.m4s")
    );
    assert!(tracks[1].roles.contains(&haki_dl::RoleType::Description));
    Ok(())
}

#[tokio::test]
async fn hls_repairs_only_invalid_durations_and_catchup_requires_an_anchor() -> Result<()> {
    let config = ParserConfig::default();
    let raw = "#EXTM3U\n#EXT-X-TARGETDURATION:5\n#EXTINF:-1,\na.ts\n#EXTINF:0,\nb.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:bad,\nc.ts\n#EXTINF:2,\nd.ts\n";
    let mut tracks = HlsParser::new()
        .parse(raw, "https://example.test/live.m3u8", &config)
        .await?
        .streams;
    assert_eq!(tracks[0].total_duration(), Some(12.));
    assert!(
        config
            .drain_diagnostics()
            .iter()
            .any(|d| d.message.contains("estimated"))
    );
    assert!(apply_catchup(&mut tracks, "00:00:02".parse()?).is_err());
    let raw = raw.replace("#EXT-X-TARGETDURATION:5\n", "");
    let tracks = HlsParser::new()
        .parse(&raw, "https://example.test/live.m3u8", &config)
        .await?
        .streams;
    assert_eq!(tracks[0].total_duration(), Some(6.));
    Ok(())
}

#[tokio::test]
async fn hls_discontinuity_sequence_and_initialization_survive_cuts() -> Result<()> {
    let config = ParserConfig {
        custom_parser_args: [("AllowHlsMultiExtMap".to_owned(), "true".to_owned())].into(),
        ..Default::default()
    };
    let raw = "#EXTM3U\n#EXT-X-DISCONTINUITY-SEQUENCE:7\n#EXT-X-MAP:URI=\"one.mp4\"\n#EXTINF:2,\na.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"two.mp4\"\n#EXTINF:4,\nb.m4s\n#EXT-X-ENDLIST\n";
    let mut tracks = HlsParser::new()
        .parse(raw, "https://example.test/a.m3u8", &config)
        .await?
        .streams;
    let parts = vod::list_parts(&tracks)?;
    assert_eq!(parts.iter().map(|p| p.id).collect::<Vec<_>>(), [7, 8]);
    assert!(vod::drop_parts(&mut tracks, &[7, 8]).is_err());
    assert!(vod::drop_parts(&mut tracks, &[1]).is_err());
    vod::drop_parts(&mut tracks, &[7])?;
    assert_eq!(tracks[0].total_duration(), Some(4.0));
    assert!(
        tracks[0]
            .playlist
            .as_ref()
            .and_then(|p| p.media_init.as_ref())
            .is_some_and(|s| s.url.ends_with("/two.mp4"))
    );
    assert_eq!(vod::parse_part_ids("1,3-5,4")?, [1, 3, 4, 5]);
    assert!(vod::parse_part_ids("0-999999999").is_err());
    Ok(())
}

#[tokio::test]
async fn live_selection_uses_advertised_timestamps_and_keeps_overlapping_segments() -> Result<()> {
    let raw = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PROGRAM-DATE-TIME:2025-01-01T00:00:00Z\n#EXTINF:2,\na.ts\n#EXTINF:2,\nb.ts\n#EXTINF:2,\nc.ts\n";
    let mut tracks = HlsParser::new()
        .parse(
            raw,
            "https://example.test/live.m3u8",
            &ParserConfig::default(),
        )
        .await?
        .streams;
    assert!(vod::list_parts(&tracks).is_err());
    assert!(apply_catchup(&mut tracks, "00:00:09".parse()?).is_err());
    let mut absolute = tracks.clone();
    apply_catchup(&mut tracks, "00:00:03".parse()?)?;
    apply_catchup(&mut absolute, "2025-01-01T00:00:03Z".parse()?)?;
    assert_eq!(absolute, tracks);
    assert_eq!(tracks[0].skipped_duration, Some(2.0));
    assert_eq!(tracks[0].segments_count(), 2);
    Ok(())
}

#[test]
fn dash_period_filters_preserve_unmatched_sections() -> Result<()> {
    let xml = r#"<MPD type="static" mediaPresentationDuration="PT6S">
        <Period id="intro" start="PT0S"><AdaptationSet mimeType="video/mp4"><Representation id="1" bandwidth="1000"><SegmentTemplate duration="2" media="a-$Number$.m4s"/></Representation></AdaptationSet></Period>
        <Period id="main" start="PT2S"><AdaptationSet mimeType="video/mp4"><Representation id="1" bandwidth="1000"><SegmentTemplate duration="2" media="b-$Number$.m4s"/></Representation></AdaptationSet></Period></MPD>"#;
    let parse = |s: &str| {
        DashParser::new().parse(
            s,
            "https://example.test/video.mpd",
            &ParserConfig::default(),
        )
    };
    let streams = parse(xml)?.streams;
    assert_eq!(streams.len(), 1);
    let periods = vod::list_parts(&streams)?;
    assert_eq!(
        periods.iter().map(|p| p.seconds).collect::<Vec<_>>(),
        [2.0, 4.0]
    );
    let filter = StreamFilter {
        period: Some("^main$".into()),
        segment_count_min: Some(2),
        playlist_duration_max: Some(4.0),
        ..Default::default()
    };
    let keep = filter_keep(&streams, Some(&filter))?;
    assert_eq!(keep[0].period_id.as_deref(), Some("main"));
    assert_eq!(keep[0].segments_count(), 2);
    let dropped = filter_drop(&streams, Some(&filter))?;
    assert_eq!(dropped[0].segments_count(), 1);
    let unlabelled = parse(&xml.replace("id=\"intro\"", "").replace("id=\"main\"", ""))?;
    assert_eq!(unlabelled.streams.len(), 1);
    assert_eq!(vod::list_parts(&unlabelled.streams)?.len(), 2);
    Ok(())
}

#[test]
fn open_repeats_end_at_next_timestamp_and_respect_presentation_offset() -> Result<()> {
    let xml = r#"<MPD type="static" mediaPresentationDuration="PT6S"><Period duration="PT6S"><AdaptationSet mimeType="video/mp4"><Representation id="1" bandwidth="1000"><SegmentTemplate timescale="10" presentationTimeOffset="100" media="$Time$.m4s"><SegmentTimeline><S t="100" d="10" r="-1"/><S t="120" d="20" r="-1"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#;
    let parse = |s: &str| {
        DashParser::new().parse(
            s,
            "https://example.test/manifest.mpd",
            &ParserConfig::default(),
        )
    };
    let manifest = parse(xml)?;
    let p = manifest.streams[0]
        .playlist
        .as_ref()
        .ok_or_else(|| Error::config("playlist missing"))?;
    let times = p.media_parts[0]
        .media_segments
        .iter()
        .filter_map(|s| s.name_from_var.as_deref())
        .collect::<Vec<_>>();
    assert_eq!(times, ["100", "110", "120", "140"]);
    assert!(parse(&xml.replace("d=\"10\"", "d=\"0\"")).is_err());
    Ok(())
}

#[test]
fn live_templates_skip_expired_fragments_and_wait_for_complete_media() -> Result<()> {
    use std::time::{Duration, UNIX_EPOCH};

    let parser = DashParser::new();
    let config = ParserConfig::default();
    let origin = UNIX_EPOCH + Duration::from_secs(946_684_800);
    let at = |xml: &str, seconds| {
        parser.parse_at(
            xml,
            "https://example.test/live.mpd",
            &config,
            origin + Duration::from_secs(seconds),
        )
    };
    for (fields, expected) in [
        (
            r#"duration="2000" media="$Number$.m4s"/>"#,
            ["103", "104", "105"],
        ),
        (
            r#"media="$Time$.m4s"><SegmentTimeline><S t="8000" d="2000" r="-1"/></SegmentTimeline></SegmentTemplate>"#,
            ["14000", "16000", "18000"],
        ),
    ] {
        let xml = format!(
            r#"<MPD type="dynamic" availabilityStartTime="2000-01-01T00:00:00Z" timeShiftBufferDepth="PT6S">
          <Period start="PT8S"><AdaptationSet mimeType="video/mp4"><Representation id="v">
          <SegmentTemplate startNumber="100" timescale="1000" presentationTimeOffset="8000" {fields}
          </Representation></AdaptationSet></Period></MPD>"#
        );
        assert_eq!(at(&xml, 9)?.streams[0].segments_count(), 0);
        let mut manifest = at(&xml, 21)?;
        let p = manifest.streams[0]
            .playlist
            .as_ref()
            .ok_or_else(|| Error::config("playlist missing"))?;
        let segments = &p.media_parts[0].media_segments;
        assert_eq!(segments.len(), 3);
        assert!(p.sections.contains_key(&0));
        assert_eq!(p.segment_time(segments[0].index), Some((6., 14.)));
        for (i, (segment, id)) in segments.iter().zip(expected).enumerate() {
            assert_eq!(segment.url, format!("https://example.test/{id}.m4s"));
            assert_eq!(
                segment.program_date_time.as_deref(),
                Some(format!("2000-01-01T00:00:{}.0000000+00:00", 14 + 2 * i).as_str())
            );
        }
        haki_dl::sync_live_startup_windows(&mut manifest.streams, 2);
        let p = manifest.streams[0]
            .playlist
            .as_ref()
            .ok_or_else(|| Error::config("playlist missing"))?;
        assert_eq!(p.segments_count(), 2);
        assert_eq!(
            p.segment_time(p.media_parts[0].media_segments[0].index),
            Some((8., 16.))
        );
    }
    Ok(())
}

#[test]
fn ranked_filters_use_bandwidth_per_base_language() -> Result<()> {
    let s = |lang: &str, rate| Stream {
        language: Some(lang.into()),
        bandwidth: Some(rate),
        ..Default::default()
    };
    let streams = [s("en-US", 50), s("fr", 80), s("EN_GB", 90)];
    for (choice, expected) in [("best", [90, 80]), ("worst", [50, 80])] {
        let selected = filter_keep(
            &streams,
            Some(&StreamFilter {
                for_choice: choice.into(),
                ..Default::default()
            }),
        )?;
        assert_eq!(
            selected
                .iter()
                .filter_map(|s| s.bandwidth)
                .collect::<Vec<_>>(),
            expected
        );
    }
    Ok(())
}

#[tokio::test]
async fn hls_caption_selection_uses_time_overlap_instead_of_matching_segment_indices() -> Result<()>
{
    use haki_dl::{MediaType, vod::align_hls_subtitles};
    let raw = "#EXTM3U\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXT-X-ENDLIST\n";
    let mut streams = HlsParser::new()
        .parse(raw, "https://example.test/a.m3u8", &ParserConfig::default())
        .await?
        .streams;
    let mut sub = streams[0].clone();
    sub.media_type = Some(MediaType::Subtitles);
    for stream in [&mut sub, &mut streams[0]] {
        if let Some(p) = &mut stream.playlist {
            p.capture_vod_timeline();
            assert_eq!(p.segment_time(1), Some((4.0, 4.0)));
        }
    }
    if let Some(p) = &mut streams[0].playlist {
        p.media_parts[0].media_segments.truncate(1);
    }
    streams.push(sub);
    align_hls_subtitles(&mut streams);
    assert_eq!(streams[1].segments_count(), 1);
    Ok(())
}

#[test]
fn hls_caption_clock_keeps_the_start_of_a_cue_crossing_the_final_cut() -> Result<()> {
    for (local, ticks) in [(0, 0), (10, 180000)] {
        let text = format!(
            "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:{local:02}.000,MPEGTS:{ticks}\n\n00:00:{local:02}.250 --> 00:00:{:02}.000\nend\n\n",
            local + 4
        );
        let mut vtt = parse_webvtt(&text, 0)?;
        vtt.align_hls(&text, None, 2000, 0, 2000)?;
        assert_eq!(vtt.cues.len(), 1);
        assert_eq!((vtt.cues[0].start_ms, vtt.cues[0].end_ms), (250, 4000));
    }
    Ok(())
}

#[test]
fn hls_caption_alignment_clips_negative_cues_and_resolves_wrapped_clock() -> Result<()> {
    let text = "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:01.000,MPEGTS:9000\n\n00:00:01.000 --> 00:00:01.500\npast\n\n00:00:01.500 --> 00:00:02.000\nstart\n\n";
    let mut vtt = parse_webvtt(text, 0)?;
    vtt.align_hls(text, Some(1000), 0, 0, 2000)?;
    assert_eq!(vtt.cues.len(), 1);
    assert_eq!((vtt.cues[0].start_ms, vtt.cues[0].end_ms), (0, 100));
    let mut wrapped = parse_webvtt(text, 0)?;
    wrapped.align_hls(text, Some(95_443_718), 0, 0, 2000)?;
    let first = wrapped
        .cues
        .first()
        .ok_or_else(|| Error::subtitle("missing cue"))?;
    assert_eq!(first.start_ms, 100);
    assert!(
        wrapped
            .align_hls("X-TIMESTAMP-MAP=MPEGTS:12", None, 0, 0, 1)
            .is_err()
    );
    Ok(())
}

#[test]
fn padded_time_and_bandwidth_keep_every_dash_fragment() -> Result<()> {
    let xml = r#"<MPD type="static" mediaPresentationDuration="PT6S"><Period duration="PT6S"><AdaptationSet mimeType="audio/mp4"><Representation id="a" bandwidth="128000"><SegmentTemplate initialization="init-$Bandwidth%08d$.mp4" media="a-$Time%05d$-$Bandwidth%08d$-$Time%02X$.m4s"><SegmentTimeline><S t="0" d="2" r="2"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#;
    let tracks = DashParser::new()
        .parse(xml, "https://example.test/a.mpd", &ParserConfig::default())?
        .streams;
    let p = tracks[0]
        .playlist
        .as_ref()
        .ok_or_else(|| Error::config("playlist"))?;
    assert!(
        p.media_init
            .as_ref()
            .is_some_and(|s| s.url.ends_with("/init-00128000.mp4"))
    );
    assert_eq!(p.segments_count(), 3);
    for (segment, time) in p.media_parts[0].media_segments.iter().zip([0, 2, 4]) {
        assert!(
            segment
                .url
                .ends_with(&format!("/a-{time:05}-00128000-{time:02X}.m4s"))
        );
    }
    Ok(())
}

#[test]
fn compatible_periods_allow_sparse_labels_role_order_and_changed_bitrates() -> Result<()> {
    let role = |r: &str| format!(r#"<Role schemeIdUri="urn:mpeg:dash:role:2011" value="{r}"/>"#);
    let period = |i: u32, metadata: String| {
        format!(
            r#"<Period duration="PT4S"><AdaptationSet mimeType="audio/mp4" lang="en">{metadata}<Representation id="a{i}" codecs="mp4a.40.2" bandwidth="{}"><SegmentTemplate duration="2" media="a{i}-$Number$.m4s"/></Representation></AdaptationSet></Period>"#,
            128000 + i * 1000
        )
    };
    for (left, right, expected) in [
        (role("main"), String::new(), 1),
        ("<Label>English</Label>".into(), String::new(), 1),
        (
            role("alternate") + &role("commentary"),
            role("commentary") + &role("alternate"),
            1,
        ),
        (role("main"), role("commentary"), 2),
        (
            "<Label>English</Label>".into(),
            "<Label>Director</Label>".into(),
            2,
        ),
    ] {
        let xml = format!(
            r#"<MPD type="static" mediaPresentationDuration="PT8S">{}{}</MPD>"#,
            period(0, left),
            period(1, right)
        );
        let tracks = DashParser::new()
            .parse(&xml, "https://example.test/a.mpd", &ParserConfig::default())?
            .streams;
        assert_eq!(tracks.len(), expected, "{xml}");
        assert_eq!(tracks.iter().map(Stream::segments_count).sum::<usize>(), 4);
    }
    Ok(())
}

#[test]
fn dash_explicit_timeline_survives_recapture_and_uses_media_time() -> Result<()> {
    use haki_dl::{CustomRange, apply_custom_range};
    let xml = r#"<MPD type="static" mediaPresentationDuration="PT6S"><Period duration="PT6S">
        <AdaptationSet mimeType="video/mp4"><Representation id="v">
        <SegmentTemplate timescale="1000" presentationTimeOffset="10000" media="$Number$.m4s">
        <SegmentTimeline><S t="10000" d="2000"/><S t="14000" d="2000"/></SegmentTimeline>
        </SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#;
    let mut tracks = DashParser::new()
        .parse(xml, "https://example.test/t.mpd", &ParserConfig::default())?
        .streams;
    let p = tracks[0]
        .playlist
        .as_mut()
        .ok_or_else(|| Error::config("playlist"))?;
    p.capture_vod_timeline();
    assert_eq!(p.segment_time(1), Some((4., 4.)));
    for (start, expected) in [(2., 0), (4., 1)] {
        let mut cut = tracks.clone();
        apply_custom_range(
            &mut cut,
            Some(&CustomRange::Time {
                input: String::new(),
                start_seconds: start,
                end_seconds: start + 1.,
            }),
        );
        assert_eq!(cut[0].segments_count(), expected);
    }
    Ok(())
}

#[test]
fn dash_live_window_uses_fractional_overlap_and_skips_stale_periods() -> Result<()> {
    use haki_dl::sync_live_startup_windows;
    let xml = r#"<MPD type="dynamic">
        <Period start="PT0S" duration="PT8S"><AdaptationSet mimeType="video/mp4"><Representation id="v">
        <SegmentTemplate media="old-$Time$.m4s" initialization="old.mp4"><SegmentTimeline><S t="0" d="2" r="3"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period>
        <Period start="PT100S" duration="PT8S">
        <AdaptationSet mimeType="video/mp4"><Representation id="v">
        <SegmentTemplate presentationTimeOffset="8" media="v-$Time$.m4s" initialization="new.mp4"><SegmentTimeline><S t="8" d="2" r="3"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet>
        <AdaptationSet mimeType="audio/mp4"><Representation id="a">
        <SegmentTemplate timescale="1000" presentationTimeOffset="8000" media="a-$Time$.m4s"><SegmentTimeline><S t="12032" d="1000" r="3"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet>
        </Period></MPD>"#;
    let mut tracks = DashParser::new()
        .parse(xml, "https://example.test/t.mpd", &ParserConfig::default())?
        .streams;
    let mut video = tracks[..1].to_vec();
    for (take, count) in [(16, 4), (3, 3), (0, 1)] {
        video.clone_from_slice(&tracks[..1]);
        sync_live_startup_windows(&mut video, take);
        assert_eq!(video[0].segments_count(), count);
    }
    sync_live_startup_windows(&mut tracks, 3);
    assert_eq!(tracks[0].segments_count(), 2);
    assert_eq!(tracks[1].segments_count(), 3);
    let p = tracks[0]
        .playlist
        .as_ref()
        .ok_or_else(|| Error::config("playlist"))?;
    assert!(p.media_parts[0].media_segments[0].url.ends_with("v-12.m4s"));
    assert!(
        p.media_init
            .as_ref()
            .is_some_and(|s| s.url.ends_with("new.mp4"))
    );
    Ok(())
}

#[tokio::test]
async fn hls_audio_scope_recognizes_only_unambiguous_variants() -> Result<()> {
    use haki_dl::{CustomHlsScope, EncryptionMethod};
    let root = tempfile::tempdir()?;
    let media = root.path().join("media.m3u8");
    std::fs::write(&media, "#EXTM3U\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n")?;
    for scope in [CustomHlsScope::Audio, CustomHlsScope::Video] {
        let mut config = ParserConfig {
            custom_hls_scope: scope,
            custom_method: Some(EncryptionMethod::Unknown),
            ..Default::default()
        };
        let mut variants = [
            "mp4a.40.2",
            "EC-3",
            "opus,flac",
            "mp4a.40.2,avc1.4d",
            "unknown",
            "mp4a.40.2",
            "",
        ]
        .map(|value| Stream {
            url: media.to_string_lossy().to_string(),
            codecs: Some(value.into()),
            ..Default::default()
        });
        variants[5].resolution = Some("1280x720".into());
        HlsParser::new()
            .fetch_playlists(&mut variants, &mut config)
            .await?;
        for (i, s) in variants.iter().enumerate() {
            let p = s
                .playlist
                .as_ref()
                .ok_or_else(|| Error::config("playlist"))?;
            assert_eq!(
                p.media_parts[0].media_segments[0].encryption.method == EncryptionMethod::Unknown,
                (i < 3) == (scope == CustomHlsScope::Audio)
            );
        }
    }
    Ok(())
}

#[test]
fn dash_profiled_subtitle_codec_respects_explicit_media_types() -> Result<()> {
    use haki_dl::MediaType;
    for (content, expected) in [
        ("", Some(MediaType::Subtitles)),
        ("audio", Some(MediaType::Audio)),
        ("video", None),
    ] {
        let xml = format!(
            r#"<MPD mediaPresentationDuration="PT4S"><Period duration="PT4S"><AdaptationSet mimeType="application/mp4" contentType="{content}" codecs="stpp.ttml.im1t"><Representation id="s"><BaseURL>sub.mp4</BaseURL></Representation></AdaptationSet></Period></MPD>"#
        );
        let xml = xml.replace(" contentType=\"\"", "");
        let tracks = DashParser::new()
            .parse(&xml, "https://example.test/m.mpd", &ParserConfig::default())?
            .streams;
        assert_eq!(tracks[0].media_type, expected);
    }
    Ok(())
}

#[tokio::test]
async fn dash_sidecars_expose_source_times_only_after_selection() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let xml = r#"<MPD type="static" mediaPresentationDuration="PT6S"><Period duration="PT6S"><AdaptationSet mimeType="video/mp4">
        <Representation id="v"><SegmentTemplate timescale="1000" presentationTimeOffset="10000" media="$Time$.m4s">
        <SegmentTimeline><S t="10000" d="2000"/><S t="14000" d="2000"/></SegmentTimeline>
        </SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#;
    let streams = DashParser::new()
        .parse(xml, "https://example.test/t.mpd", &ParserConfig::default())?
        .streams;
    haki_dl::write_metadata_jsons(dir.path(), &streams, &streams).await?;
    let raw = std::fs::read_to_string(dir.path().join("meta.json"))?;
    let selected = std::fs::read_to_string(dir.path().join("meta_selected.json"))?;
    assert!(!raw.contains("SourceTime"));
    assert!(raw.contains("\"PresentationTime\": 14"));
    assert!(selected.contains("\"SourceTime\": 4"));
    Ok(())
}
