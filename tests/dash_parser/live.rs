use super::*;

#[test]
fn live_audio_refresh_distinguishes_new_labels_from_track_switches() -> Result<(), Box<dyn Error>> {
    let config = ParserConfig::default();
    let parser = DashParser::new();
    let url = "https://example.invalid/audio.mpd";
    for init in ["", "shared", "separate"] {
        let manifest = |chapter, suffix: &str, name: &str| {
            let track = |id, label: &str| {
                let resource = if init == "separate" { id } else { init };
                let start = if init.is_empty() {
                    String::new()
                } else {
                    format!(r#"<Initialization sourceURL="{resource}.mp4"/>"#)
                };
                format!(
                    r#"<Representation id="{id}{suffix}" bandwidth="64000">{label}<SegmentList duration="2">{start}
                    <SegmentURL media="{id}-{chapter}.m4s"/></SegmentList></Representation>"#
                )
            };
            format!(
                r#"<MPD type="dynamic"><Period><AdaptationSet mimeType="audio/mp4" lang="en" codecs="mp4a.40.2">{}{}</AdaptationSet></Period></MPD>"#,
                track("normal", ""),
                track("boost", name)
            )
        };
        let mut streams = parser.parse(&manifest(0, "", ""), url, &config)?.streams;
        streams.retain(|s| s.group_id.as_deref() == Some("boost"));
        assert_eq!(streams.len(), 1);
        let label = "<Label>Boost High</Label>";
        let mut changed = streams.clone();
        parser.refresh_streams(&mut changed, &manifest(1, "-new", label), url, &config)?;
        assert_eq!(changed[0].segments_count(), usize::from(init == "separate"));
        for (n, name) in [(1, label), (2, "")] {
            parser.refresh_streams(&mut streams, &manifest(n, "", name), url, &config)?;
            let p = streams[0].playlist.as_ref().ok_or("missing audio")?;
            assert!(
                p.media_parts[0].media_segments[0]
                    .url
                    .ends_with(&format!("boost-{n}.m4s"))
            );
            assert_eq!(streams[0].name.as_deref(), Some("Boost High"));
        }
        if !init.is_empty() {
            let mut changed = streams.clone();
            parser.refresh_streams(&mut changed, &manifest(3, "-new", label), url, &config)?;
            assert_eq!(changed[0].group_id.as_deref(), Some("boost-new"));
        }
        parser.refresh_streams(
            &mut streams,
            &manifest(4, "", "<Label>Boost Medium</Label>"),
            url,
            &config,
        )?;
        assert_eq!(streams[0].segments_count(), 0);
        assert_eq!(streams[0].name.as_deref(), Some("Boost High"));
    }
    Ok(())
}

#[test]
fn live_segment_list_open_repeat_ends_at_last_published_url() -> Result<(), Box<dyn Error>> {
    let manifest = r#"<MPD type="dynamic"><Period><AdaptationSet mimeType="video/mp4">
        <Representation id="v"><SegmentList timescale="2">
        <SegmentTimeline><S t="0" d="2" r="-1"/><S t="4" d="3" r="-1"/></SegmentTimeline>
        <SegmentURL media="a"/><SegmentURL media="b"/><SegmentURL media="c"/><SegmentURL media="d"/>
        </SegmentList></Representation></AdaptationSet></Period></MPD>"#;
    let parsed = DashParser::new().parse(
        manifest,
        "https://example.invalid/a.mpd",
        &ParserConfig::default(),
    )?;
    let p = parsed.streams[0]
        .playlist
        .as_ref()
        .ok_or("missing live playlist")?;
    assert_eq!(
        p.sections[&0].segment_times,
        [(0., 0.), (1., 1.), (2., 2.), (3.5, 3.5)]
    );
    assert_eq!(p.media_parts[0].total_duration(), 5.);
    Ok(())
}

#[test]
fn dash_refresh_updates_selected_stream_playlist_by_identity() -> Result<(), Box<dyn Error>> {
    let first = r#"<MPD mediaPresentationDuration="PT1S">
  <Period id="p0" duration="PT1S"><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000" width="640" height="360"><SegmentTemplate timescale="1" duration="1" initialization="old-init.mp4" media="old-$Number$.m4s"/></Representation></AdaptationSet></Period>
</MPD>"#;
    let second = r#"<MPD mediaPresentationDuration="PT1S" publishTime="1997-01-01T10:00:00Z">
  <Period id="p1" duration="PT1S"><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000" width="640" height="360"><SegmentTemplate timescale="1" duration="1" initialization="new-init.mp4" media="new-$Number$.m4s"/></Representation></AdaptationSet></Period>
</MPD>"#;
    let parser = DashParser::new();
    let mut streams = parser
        .parse(
            first,
            "http://cdn.example/v/manifest.mpd",
            &ParserConfig::default(),
        )?
        .streams;

    parser.refresh_streams(
        &mut streams,
        second,
        "http://cdn.example/v/manifest.mpd",
        &ParserConfig::default(),
    )?;
    let playlist = streams[0].playlist.as_ref().ok_or("missing playlist")?;

    assert!(
        playlist.media_parts[0].media_segments[0]
            .url
            .contains("new-1.m4s")
    );
    assert_eq!(
        playlist
            .media_init
            .as_ref()
            .map(|segment| segment.url.as_str()),
        Some("http://cdn.example/v/old-init.mp4")
    );
    assert_eq!(streams[0].publish_time, None);
    Ok(())
}

#[test]
fn dash_skips_missing_media_before_ranking_but_keeps_live_windows_and_file_bases()
-> Result<(), Box<dyn Error>> {
    let parse = |kind, body: &str| {
        DashParser::new().parse(
        &format!(r#"<MPD type="{kind}"><Period duration="PT2S"><AdaptationSet mimeType="video/mp4">{body}</AdaptationSet></Period></MPD>"#),
        "https://example.test/manifest.mpd", &ParserConfig::default())
    };
    for body in [
        "",
        "<BaseURL>directory/</BaseURL>",
        "<BaseURL>manifest.mpd</BaseURL>",
        r#"<SegmentList duration="2"/>"#,
        r#"<SegmentBase><Initialization range="0-9"/></SegmentBase>"#,
        r#"<SegmentList><SegmentURL mediaRange="2-5"/></SegmentList>"#,
        r#"<SegmentTemplate media="$Time$.m4s"><SegmentTimeline/></SegmentTemplate>"#,
    ] {
        let bad = format!(r#"<Representation id="bad" bandwidth="999">{body}</Representation>"#);
        assert!(
            matches!(parse("static", &bad), Err(haki_dl::Error::Protocol { .. })),
            "{body}"
        );
        let mixed = bad
            + r#"<Representation id="good" bandwidth="10"><BaseURL>file</BaseURL></Representation>"#;
        let manifest = parse("static", &mixed)?;
        assert_eq!(manifest.streams.len(), 1);
        assert_eq!(manifest.streams[0].id, "good");
    }
    let inherited = parse(
        "static",
        r#"<BaseURL>movie</BaseURL><Representation id="single"><SegmentBase indexRange="1-9"/></Representation>"#,
    )?;
    assert_eq!(inherited.streams[0].segments_count(), 1);
    for body in [
        r#"<SegmentList duration="1"/>"#,
        r#"<SegmentTemplate media="$Time$.m4s"><SegmentTimeline/></SegmentTemplate>"#,
    ] {
        let live = parse(
            "dynamic",
            &format!("<Representation>{body}</Representation>"),
        )?;
        assert_eq!(live.streams[0].segments_count(), 0);
    }
    Ok(())
}

#[test]
fn dash_dynamic_mpd_sets_live_refresh_metadata() -> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD type="dynamic" timeShiftBufferDepth="PT30S" availabilityStartTime="1997-01-01T10:00:00Z">
  <Period id="p0" duration="PT2S">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <SegmentTemplate timescale="1" duration="1" startNumber="10" media="live-$Number$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let parsed = DashParser::new().parse(
        mpd,
        "http://cdn.example/live/manifest.mpd",
        &ParserConfig::default(),
    )?;
    let playlist = parsed.streams[0]
        .playlist
        .as_ref()
        .ok_or("missing playlist")?;

    assert!(parsed.is_dynamic);
    assert!(playlist.is_live);
    assert_eq!(playlist.refresh_interval_ms, 15_000.0);
    assert_eq!(playlist.media_parts[0].media_segments[0].index, 10);
    Ok(())
}
