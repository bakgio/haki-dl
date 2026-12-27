use super::*;

#[test]
fn dash_resolves_each_initialization_url_once_per_playlist() -> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD type="static" mediaPresentationDuration="PT1S">
  <Period id="p0">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v" bandwidth="1000">
        <SegmentList timescale="1" duration="1">
          <Initialization sourceURL="init.mp4" range="0-99"/>
          <SegmentURL media="a.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let config = ParserConfig {
        url: "https://example.invalid/manifest.mpd?version=1".into(),
        append_url_params: true,
        ..ParserConfig::default()
    };
    let parser = DashParser::new();
    let mut manifest = parser.parse(mpd, &config.url, &config)?;
    let playlist = manifest.streams[0].playlist.as_mut().ok_or("no playlist")?;
    let mut later = playlist.section(0).ok_or("no section")?.clone();
    later.init.as_mut().ok_or("no init")?.url = "https://example.invalid/other.mp4".into();
    playlist.sections.insert(1, later);
    // Count processor calls deterministically, without relying on the clock.
    parser.process_stream_urls(&mut manifest.streams, &config)?;
    let playlist = manifest.streams[0].playlist.as_ref().ok_or("no playlist")?;
    let init = playlist.media_init.as_ref().ok_or("no init")?;
    assert_eq!(init.url, "https://example.invalid/init.mp4?version=1");
    assert_eq!(init.stop_range(), Some(99));
    assert_eq!(
        playlist.section(0).and_then(|s| s.init.as_ref()),
        Some(init)
    );
    assert_eq!(
        playlist
            .section(1)
            .and_then(|s| s.init.as_ref())
            .map(|s| s.url.as_str()),
        Some("https://example.invalid/other.mp4?version=1")
    );
    assert_eq!(
        config
            .drain_diagnostics()
            .iter()
            .filter(|d| d.message == "Before: https://example.invalid/init.mp4")
            .count(),
        1
    );
    Ok(())
}

#[test]
fn segment_list_inherits_timing_and_preserves_ranges_and_source_positions()
-> Result<(), Box<dyn Error>> {
    let parse = |timing: &str| {
        let period = format!(
            r#"<Period duration="PT4S"><AdaptationSet mimeType="video/mp4">
            <SegmentList timescale="2" presentationTimeOffset="20"><Initialization range="0-9"/>{timing}</SegmentList>
            <Representation id="v"><BaseURL>view.mp4</BaseURL><SegmentList>
                <SegmentURL mediaRange="10-29"/><SegmentURL mediaRange="30-69"/>
            </SegmentList></Representation></AdaptationSet></Period>"#
        );
        DashParser::new().parse(
            &format!("<MPD>{period}{period}</MPD>"),
            "https://example.invalid/a.mpd",
            &ParserConfig::default(),
        )
    };
    let parsed = parse(r#"<SegmentTimeline><S t="20" d="2"/><S d="6"/></SegmentTimeline>"#)?;
    let p = parsed.streams[0].playlist.as_ref().ok_or("missing list")?;
    assert_eq!(p.sections[&2].segment_times, [(0., 4.), (1., 5.)]);
    assert_eq!(
        p.media_init.as_ref().and_then(|s| s.expected_length),
        Some(10)
    );
    let segments = &p.media_parts[1].media_segments;
    assert_eq!((segments[0].duration, segments[1].duration), (1., 3.));
    assert_eq!(
        (segments[1].start_range, segments[1].expected_length),
        (Some(30), Some(40))
    );
    for timing in [
        r#"<SegmentTimeline><S t="20" d="4" r="-1"/></SegmentTimeline>"#,
        "",
    ] {
        let parsed = parse(timing)?;
        let parts = haki_dl::vod::list_parts(&parsed.streams)?;
        assert_eq!(parts.len(), 2);
        assert!(parts.iter().all(|p| p.seconds == 4.));
    }
    for item in [
        r#"<S d="2"/>"#,
        r#"<S d="2" r="2"/>"#,
        r#"<S d="0" r="1"/>"#,
    ] {
        assert!(parse(&format!("<SegmentTimeline>{item}</SegmentTimeline>")).is_err());
    }
    Ok(())
}

#[test]
fn dash_segment_template_timeline_expands_segments() -> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD type="static" mediaPresentationDuration="PT6S" minimumUpdatePeriod="PT5S" publishTime="1997-01-01T10:00:00Z">
  <BaseURL>http://cdn.example/base/</BaseURL>
  <Period id="p0" duration="PT5S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.640028" frameRate="30000/1001" videoRange="PQ">
      <Representation id="v1" bandwidth="1000" width="1920" height="1080">
        <SegmentTemplate timescale="1000" initialization="init-$RepresentationID$.mp4" media="chunk-$Time$.m4s">
          <SegmentTimeline>
            <S t="0" d="2000" r="1"/>
            <S d="1000"/>
          </SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let parsed = DashParser::new().parse(
        mpd,
        "http://origin.example/manifest.mpd",
        &ParserConfig::default(),
    )?;
    let stream = &parsed.streams[0];
    let playlist = stream.playlist.as_ref().ok_or("missing playlist")?;

    assert_eq!(parsed.minimum_update_period, Some(5.0));
    assert_eq!(parsed.publish_time.as_deref(), Some("1997-01-01T10:00:00Z"));
    assert_eq!(stream.group_id.as_deref(), Some("v1"));
    assert_eq!(stream.resolution.as_deref(), Some("1920x1080"));
    assert_eq!(stream.frame_rate, Some(29.97));
    assert_eq!(stream.video_range.as_deref(), Some("PQ"));
    assert_eq!(
        playlist
            .media_init
            .as_ref()
            .map(|segment| segment.url.as_str()),
        Some("http://cdn.example/base/init-v1.mp4")
    );
    assert_eq!(playlist.segments_count(), 3);
    assert_eq!(
        playlist.media_parts[0].media_segments[0]
            .name_from_var
            .as_deref(),
        Some("0")
    );
    assert_eq!(
        playlist.media_parts[0].media_segments[1]
            .name_from_var
            .as_deref(),
        Some("2000")
    );
    assert_eq!(playlist.media_parts[0].media_segments[2].duration, 1.0);
    Ok(())
}

#[test]
fn dash_segment_list_ranges_channels_and_protection() -> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD xmlns:cenc="urn:mpeg:cenc:2013" mediaPresentationDuration="PT4S">
  <Period id="p0">
    <AdaptationSet mimeType="audio/mp4" lang="en">
      <AudioChannelConfiguration value="2"/>
      <Representation id="a1" bandwidth="128000" codecs="mp4a.40.2">
        <ContentProtection><cenc:pssh>AAAA</cenc:pssh></ContentProtection>
        <SegmentList timescale="48000" duration="96000">
          <Initialization sourceURL="init.mp4" range="0-99"/>
          <SegmentURL media="a1-1.m4s" mediaRange="100-199"/>
          <SegmentURL media="a1-2.m4s" mediaRange="200-299"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let parsed = DashParser::new().parse(
        mpd,
        "http://cdn.example/audio/manifest.mpd",
        &ParserConfig::default(),
    )?;
    let stream = &parsed.streams[0];
    let playlist = stream.playlist.as_ref().ok_or("missing playlist")?;

    assert_eq!(stream.media_type, Some(MediaType::Audio));
    assert_eq!(stream.language.as_deref(), Some("en"));
    assert_eq!(stream.channels.as_deref(), Some("2"));
    assert_eq!(
        playlist
            .media_init
            .as_ref()
            .and_then(|segment| segment.stop_range()),
        Some(99)
    );
    assert_eq!(playlist.segments_count(), 2);
    assert_eq!(playlist.media_parts[0].media_segments[0].duration, 2.0);
    assert_eq!(
        playlist.media_parts[0].media_segments[0].stop_range(),
        Some(199)
    );
    assert_eq!(
        playlist.media_parts[0].media_segments[0].encryption.method,
        EncryptionMethod::Cenc
    );
    assert_eq!(
        playlist.media_parts[0].media_segments[0]
            .encryption
            .protection_data,
        Some(b"AAAA".to_vec())
    );
    Ok(())
}

#[test]
fn dash_segment_list_uses_base_url_for_ranged_init_and_media_without_urls()
-> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD mediaPresentationDuration="PT20S">
  <Period id="p0">
    <AdaptationSet mimeType="audio/mp4">
      <Representation id="a1" bandwidth="325257" codecs="opus" audioSamplingRate="48000">
        <BaseURL>https://cdn.example/audio.opus.mp4?token=fixture</BaseURL>
        <SegmentList timescale="48000" duration="480000">
          <Initialization range="0-1019"/>
          <SegmentURL mediaRange="1352-402287"/>
          <SegmentURL mediaRange="402288-802423"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let parsed = DashParser::new().parse(
        mpd,
        "https://origin.example/path/manifest.mpd",
        &ParserConfig::default(),
    )?;
    let playlist = parsed.streams[0]
        .playlist
        .as_ref()
        .ok_or("missing playlist")?;
    let init = playlist.media_init.as_ref().ok_or("missing init")?;
    let first = &playlist.media_parts[0].media_segments[0];
    let second = &playlist.media_parts[0].media_segments[1];

    assert_eq!(playlist.segments_count(), 2);
    assert_eq!(init.url, "https://cdn.example/audio.opus.mp4?token=fixture");
    assert_eq!(init.start_range, Some(0));
    assert_eq!(init.stop_range(), Some(1019));
    assert_eq!(first.url, init.url);
    assert_eq!(first.start_range, Some(1352));
    assert_eq!(first.stop_range(), Some(402287));
    assert_eq!(first.duration, 10.0);
    assert_eq!(second.url, init.url);
    assert_eq!(second.start_range, Some(402288));
    assert_eq!(second.stop_range(), Some(802423));
    Ok(())
}

#[test]
fn dash_negative_timeline_repeat_expands_to_period_duration() -> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD mediaPresentationDuration="PT5S">
  <Period id="p0" duration="PT5S">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <SegmentTemplate timescale="1000" media="t-$Time$.m4s">
          <SegmentTimeline><S t="0" d="1000" r="-1"/></SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let parsed = DashParser::new().parse(
        mpd,
        "http://cdn.example/v/manifest.mpd",
        &ParserConfig::default(),
    )?;
    let playlist = parsed.streams[0]
        .playlist
        .as_ref()
        .ok_or("missing playlist")?;

    assert_eq!(playlist.segments_count(), 5);
    assert_eq!(
        playlist.media_parts[0].media_segments[4]
            .name_from_var
            .as_deref(),
        Some("4000")
    );
    Ok(())
}

#[test]
fn dash_segment_template_replaces_number_bandwidth_and_representation_tokens()
-> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD mediaPresentationDuration="PT2S">
  <Period id="p0" duration="PT2S">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v-main" bandwidth="2500000">
        <SegmentTemplate timescale="1" duration="1" startNumber="5" initialization="$RepresentationID$-$Bandwidth$-init.mp4" media="$RepresentationID$-$Bandwidth$-$Number%05d$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let parsed = DashParser::new().parse(
        mpd,
        "http://cdn.example/path/manifest.mpd",
        &ParserConfig::default(),
    )?;
    let playlist = parsed.streams[0]
        .playlist
        .as_ref()
        .ok_or("missing playlist")?;

    assert_eq!(
        playlist
            .media_init
            .as_ref()
            .map(|segment| segment.url.as_str()),
        Some("http://cdn.example/path/v-main-2500000-init.mp4")
    );
    assert_eq!(
        playlist.media_parts[0].media_segments[0].url,
        "http://cdn.example/path/v-main-2500000-00005.m4s"
    );
    assert_eq!(
        playlist.media_parts[0].media_segments[1].url,
        "http://cdn.example/path/v-main-2500000-00006.m4s"
    );
    Ok(())
}

#[test]
fn dash_segment_template_uses_closest_timeline_only() -> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD mediaPresentationDuration="PT2S">
  <Period id="p0" duration="PT2S">
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate timescale="1" duration="1" media="outer-$Time$.m4s">
        <SegmentTimeline><S t="0" d="1" r="4"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v-main" bandwidth="2500000">
        <SegmentTemplate startNumber="7" media="inner-$Number$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let parsed = DashParser::new().parse(
        mpd,
        "http://cdn.example/path/manifest.mpd",
        &ParserConfig::default(),
    )?;
    let playlist = parsed.streams[0]
        .playlist
        .as_ref()
        .ok_or("missing playlist")?;

    assert_eq!(playlist.segments_count(), 2);
    assert_eq!(
        playlist.media_parts[0].media_segments[0].url,
        "http://cdn.example/path/inner-7.m4s"
    );
    assert_eq!(
        playlist.media_parts[0].media_segments[1].url,
        "http://cdn.example/path/inner-8.m4s"
    );
    Ok(())
}

#[test]
fn dash_short_inherited_list_is_used_only_without_a_complete_file() -> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD type="static"><Period duration="PT2S"><AdaptationSet mimeType="video/mp4">
        <SegmentList duration="1"><Initialization sourceURL="header.mp4"/><SegmentURL media="piece.m4s"/></SegmentList>
        <Representation id="inherited"/>
        <Representation id="file"><BaseURL>whole.mp4</BaseURL></Representation>
    </AdaptationSet></Period></MPD>"#;
    let manifest = DashParser::new().parse(
        mpd,
        "https://example.test/manifest.mpd",
        &ParserConfig::default(),
    )?;
    assert_eq!(manifest.streams.len(), 2);
    for stream in manifest.streams {
        let playlist = stream.playlist.ok_or("missing playlist")?;
        let media = &playlist.media_parts[0].media_segments;
        assert_eq!(media.len(), 1);
        if stream.id == "inherited" {
            assert_eq!(
                playlist.media_init.ok_or("missing initialization")?.url,
                "https://example.test/header.mp4"
            );
            assert_eq!(media[0].url, "https://example.test/piece.m4s");
            assert_eq!(media[0].duration, 1.0);
        } else {
            assert_eq!(stream.id, "file");
            assert!(playlist.media_init.is_none());
            assert_eq!(media[0].url, "https://example.test/whole.mp4");
            assert_eq!(media[0].duration, 2.0);
        }
    }
    Ok(())
}
