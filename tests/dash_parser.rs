use std::error::Error;

use haki_dl::{DashParser, EncryptionMethod, MediaType, ParserConfig, RoleType};

#[test]
fn dash_uses_specific_channel_descriptors_and_decodes_layouts() -> Result<(), Box<dyn Error>> {
    let descriptor = |scheme, value| {
        format!(r#"<AudioChannelConfiguration schemeIdUri="{scheme}" value="{value}"/>"#)
    };
    let count = "urn:mpeg:dash:23003:3:audio_channel_configuration:2011";
    let dolby = "tag:dolby.com,2014:dash:audio_channel_configuration:2011";
    for (own, expected) in [
        (descriptor(count, "6"), "6"),
        (descriptor(dolby, "f801"), "6"),
        (descriptor(dolby, "4000"), "1"),
        (
            descriptor("urn:mpeg:mpegB:cicp:ChannelConfiguration", "7"),
            "8",
        ),
        (descriptor(count, "0") + &descriptor(count, " 4 "), "4"),
        (descriptor("unsupported", "1000"), "2"),
        (descriptor(dolby, "xyz"), "2"),
        (String::new(), "2"),
    ] {
        let mpd = format!(
            r#"<MPD><Period duration="PT2S"><AdaptationSet mimeType="audio/mp4">
            {}<Representation id="a">{own}<BaseURL>a.m4a</BaseURL></Representation>
            </AdaptationSet></Period></MPD>"#,
            descriptor(count, "2")
        );
        let parsed = DashParser::new().parse(
            &mpd,
            "https://example.invalid/a.mpd",
            &ParserConfig::default(),
        )?;
        assert_eq!(
            parsed.streams[0].channels.as_deref(),
            Some(expected),
            "{own}"
        );
    }
    Ok(())
}

#[test]
fn dash_periods_retain_known_metadata_and_reject_later_conflicts() -> Result<(), Box<dyn Error>> {
    let parse = |kind, declarations: &[&str]| {
        let periods = declarations
            .iter()
            .enumerate()
            .map(|(i, attrs)| {
                format!(
                    r#"<Period duration="PT2S"><AdaptationSet mimeType="{kind}/mp4">
            <Representation id="r" bandwidth="300000" {attrs}>
            <BaseURL>{i}.mp4</BaseURL></Representation></AdaptationSet></Period>"#
                )
            })
            .collect::<String>();
        DashParser::new().parse(
            &format!("<MPD>{periods}</MPD>"),
            "https://example.invalid/m.mpd",
            &ParserConfig::default(),
        )
    };
    let known = r#"codecs="avc1.64001f" width="640" height="360" videoRange="SDR""#;
    let joined = parse("video", &["", known, "", known])?;
    assert_eq!(joined.streams.len(), 1);
    let stream = &joined.streams[0];
    assert_eq!(stream.segments_count(), 4);
    assert_eq!(stream.codecs.as_deref(), Some("avc1.64001f"));
    assert_eq!(stream.resolution.as_deref(), Some("640x360"));
    assert_eq!(stream.video_range.as_deref(), Some("SDR"));
    for conflict in [
        r#"codecs="hvc1""#,
        r#"codecs="avc1.640028""#,
        r#"width="1280" height="720""#,
        r#"videoRange="PQ""#,
    ] {
        assert_eq!(
            parse("video", &[known, "", conflict])?.streams.len(),
            2,
            "{conflict}"
        );
    }
    let audio = |value| {
        format!(
            r#"<Period duration="PT2S"><AdaptationSet mimeType="audio/mp4"><Representation id="a" codecs="mp4a.40.2">{value}<BaseURL>a.mp4</BaseURL></Representation></AdaptationSet></Period>"#
        )
    };
    let mpd = format!(
        "<MPD>{}{}{}</MPD>",
        audio(r#"<AudioChannelConfiguration value="2"/>"#),
        audio(""),
        audio(r#"<AudioChannelConfiguration value="6"/>"#)
    );
    let parsed = DashParser::new().parse(
        &mpd,
        "https://example.invalid/a.mpd",
        &ParserConfig::default(),
    )?;
    assert_eq!(parsed.streams.len(), 2);
    assert_eq!(
        parsed
            .streams
            .iter()
            .find(|s| s.segments_count() == 2)
            .and_then(|s| s.channels.as_deref()),
        Some("2")
    );
    Ok(())
}

#[test]
fn dash_chapter_labels_do_not_collapse_parallel_subtitles_or_audio_languages()
-> Result<(), Box<dyn Error>> {
    let sub = |name, id| {
        format!(
            r#"<AdaptationSet mimeType="text/vtt" lang="nl"><Label>{name}</Label><Role value="subtitle"/><Representation id="{id}"><BaseURL>{id}.vtt</BaseURL></Representation></AdaptationSet>"#
        )
    };
    let audio = |lang, role| {
        format!(
            r#"<AdaptationSet mimeType="audio/mp4" lang="{lang}"><Role value="{role}"/><Representation id="{lang}-{role}" codecs="mp4a.40.2"><BaseURL>{lang}-{role}.mp4</BaseURL></Representation></AdaptationSet>"#
        )
    };
    let parse = |first, second| {
        DashParser::new().parse(
        &format!(r#"<MPD><Period duration="PT2S">{first}</Period><Period duration="PT2S">{second}</Period></MPD>"#),
        "https://example.invalid/s.mpd", &ParserConfig::default()
    )
    };
    let french = audio("fr", "main");
    let parsed = parse(
        sub("Chapter 1", "s1") + &audio("en", "main") + &french + &audio("fr", "commentary"),
        sub("Chapter 2", "s2") + &french,
    )?;
    assert_eq!(
        parsed
            .streams
            .iter()
            .find(|s| s.media_type == Some(MediaType::Subtitles))
            .map(|s| s.segments_count()),
        Some(2)
    );
    let parts = haki_dl::vod::list_parts(&parsed.streams)?;
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].formats.len(), 4);
    assert!(parts[0].to_string().contains(" en"));
    assert!(parts[0].to_string().contains("fr Commentary"));
    assert_eq!(parts[1].formats.len(), 2);
    assert!(parts[1].to_string().contains(" fr"));
    assert!(!parts[1].to_string().contains(" en"));
    let parallel = parse(
        sub("Primary", "p") + &sub("Alternate", "a"),
        sub("Changed", "p"),
    )?;
    assert_eq!(parallel.streams.len(), 3);
    Ok(())
}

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
fn dash_quality_ladders_keep_chapter_identity_and_period_frame_rates() -> Result<(), Box<dyn Error>>
{
    let parse = |second: &str, width, extra_label: &str| {
        let mpd = format!(
            r#"<MPD><Period duration="PT2S"><AdaptationSet mimeType="video/mp4" codecs="avc1" frameRate="25/1">
        <Label>First</Label><Representation id="high" width="1280" height="720"><BaseURL>high-a.mp4</BaseURL></Representation>
        <Representation id="low" width="{width}" height="720">{extra_label}<BaseURL>low-a.mp4</BaseURL></Representation></AdaptationSet></Period>
        <Period duration="PT2S"><AdaptationSet mimeType="video/mp4" frameRate="50/1">
        <Label>Second</Label><Representation id="low-b" width="{width}" height="720"><BaseURL>low-b.mp4</BaseURL></Representation>
        <Representation id="{second}" width="1280" height="720"><BaseURL>high-b.mp4</BaseURL></Representation></AdaptationSet></Period></MPD>"#
        );
        DashParser::new().parse(
            &mpd,
            "https://example.invalid/a.mpd",
            &ParserConfig::default(),
        )
    };
    for id in ["high", "renamed"] {
        let parsed = parse(id, 960, "")?;
        assert_eq!(parsed.streams.len(), 2);
        for stream in &parsed.streams {
            let p = stream.playlist.as_ref().ok_or("missing playlist")?;
            let level = if stream.resolution.as_deref() == Some("1280x720") {
                "high"
            } else {
                "low"
            };
            assert_eq!(p.media_parts.len(), 2);
            for (part, chapter) in p.media_parts.iter().zip(["a", "b"]) {
                assert!(
                    part.media_segments[0]
                        .url
                        .ends_with(&format!("{level}-{chapter}.mp4"))
                );
            }
        }
        let parts = haki_dl::vod::list_parts(&parsed.streams)?;
        for (i, rate) in ["25 fps", "50 fps"].into_iter().enumerate() {
            assert_eq!(parts[i].formats.len(), 2);
            assert!(parts[i].formats.iter().all(|f| f.contains(rate)));
        }
    }
    assert_eq!(parse("renamed", 1280, "")?.streams.len(), 4);
    assert_eq!(parse("high", 1280, "")?.streams.len(), 3);
    assert_eq!(
        parse("high", 960, "<Label>Other camera</Label>")?
            .streams
            .len(),
        4
    );
    Ok(())
}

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
fn dash_external_defaults_use_the_first_surviving_track_on_ties() -> Result<(), Box<dyn Error>> {
    let period = |i, first, second| {
        let tracks = |lang| {
            format!(
                r#"<AdaptationSet mimeType="audio/mp4" lang="{lang}">
        <Representation id="a{i}{lang}" bandwidth="64000"><BaseURL>a{i}{lang}.m4a</BaseURL></Representation></AdaptationSet>
        <AdaptationSet mimeType="text/vtt" lang="{lang}"><Representation id="s{i}{lang}" bandwidth="1000">
        <BaseURL>s{i}{lang}.vtt</BaseURL></Representation></AdaptationSet>"#
            )
        };
        format!(
            r#"<Period duration="PT2S"><AdaptationSet mimeType="video/mp4"><Representation id="v{i}" width="640" height="360">
        <BaseURL>v{i}.mp4</BaseURL></Representation></AdaptationSet>{}{}</Period>"#,
            tracks(first),
            tracks(second)
        )
    };
    for (first, second) in [("en", "fr"), ("fr", "en")] {
        for next in [String::new(), period(1, second, first)] {
            let xml = format!("<MPD>{}{next}</MPD>", period(0, first, second));
            let parsed = DashParser::new().parse(
                &xml,
                "https://example.invalid/a.mpd",
                &ParserConfig::default(),
            )?;
            let defaults = haki_dl::interactive_default_streams(&parsed.streams);
            assert_eq!(defaults.len(), 3);
            assert_eq!(defaults[0].audio_id, Some(format!("a0{first}")));
            assert_eq!(defaults[0].subtitle_id, Some(format!("s0{first}")));
            assert!(
                defaults[1..]
                    .iter()
                    .all(|s| s.language.as_deref() == Some(first))
            );
        }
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
fn dash_content_protection_preserves_default_kid_and_widevine_pssh() -> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD xmlns:cenc="urn:mpeg:cenc:2013" mediaPresentationDuration="PT2S">
  <Period id="p0">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.640028">
      <ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc" cenc:default_KID="00112233-4455-6677-8899-aabbccddeeff"/>
      <ContentProtection schemeIdUri="urn:uuid:9a04f079-9840-4286-ab92-e65be0885f95"><cenc:pssh>PLAYREADY</cenc:pssh></ContentProtection>
      <ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"><cenc:pssh>WIDEVINE</cenc:pssh></ContentProtection>
      <Representation id="v1" bandwidth="1000">
        <SegmentList duration="2"><SegmentURL media="seg.m4s"/></SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let parsed = DashParser::new().parse(
        mpd,
        "https://cdn.example/manifest.mpd",
        &ParserConfig::default(),
    )?;
    let segment = &parsed.streams[0]
        .playlist
        .as_ref()
        .ok_or("missing playlist")?
        .media_parts[0]
        .media_segments[0];

    assert_eq!(segment.encryption.method, EncryptionMethod::Cenc);
    assert_eq!(
        segment.encryption.kid,
        Some(vec![
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ])
    );
    assert_eq!(segment.encryption.scheme.as_deref(), Some("cenc"));
    assert_eq!(
        segment.encryption.protection_data.as_deref(),
        Some(b"WIDEVINE".as_slice())
    );
    Ok(())
}

#[test]
fn dash_rejects_invalid_publish_time() {
    for value in ["not-a-date", "1997-02-31T00:00:00Z"] {
        let mpd = format!(
            r#"<MPD publishTime="{value}" mediaPresentationDuration="PT2S">
  <Period id="p0">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <SegmentList duration="2"><SegmentURL media="seg.m4s"/></SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#
        );

        let error = DashParser::new()
            .parse(
                &mpd,
                "https://cdn.example/manifest.mpd",
                &ParserConfig::default(),
            )
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();

        assert!(
            error.contains("invalid DASH publish time"),
            "{value}: {error}"
        );
    }
}

#[test]
fn dash_rejects_invalid_present_numeric_and_time_attributes() {
    let cases = [
        r#"<MPD mediaPresentationDuration="PT2S"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="bad"><SegmentList duration="2"><SegmentURL media="seg.m4s"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#,
        r#"<MPD mediaPresentationDuration="PT2S"><Period><AdaptationSet mimeType="video/mp4" frameRate="30000/bad"><Representation id="v1" bandwidth="1000"><SegmentList duration="2"><SegmentURL media="seg.m4s"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#,
        r#"<MPD mediaPresentationDuration="PT2S"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000" frameRate="30000/0"><SegmentList duration="2"><SegmentURL media="seg.m4s"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#,
        r#"<MPD mediaPresentationDuration="PT2S"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentList timescale="bad" duration="2"><SegmentURL media="seg.m4s"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#,
        r#"<MPD mediaPresentationDuration="PT2S"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentList timescale="1" duration="bad"><SegmentURL media="seg.m4s"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#,
        r#"<MPD mediaPresentationDuration="PT2S"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentList timescale="1" duration="1"><SegmentURL media="seg.m4s" mediaRange="bad"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#,
        r#"<MPD mediaPresentationDuration="PT2S"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentTemplate timescale="bad" duration="1" media="seg-$Number$.m4s"/></Representation></AdaptationSet></Period></MPD>"#,
        r#"<MPD mediaPresentationDuration="PT2S"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentTemplate timescale="1" duration="bad" media="seg-$Number$.m4s"/></Representation></AdaptationSet></Period></MPD>"#,
        r#"<MPD mediaPresentationDuration="PT2S"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentTemplate timescale="1" duration="1" startNumber="bad" media="seg-$Number$.m4s"/></Representation></AdaptationSet></Period></MPD>"#,
        r#"<MPD type="dynamic" availabilityStartTime="1997-01-01T00:00:00Z" timeShiftBufferDepth="PT2S"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentTemplate timescale="1" duration="1" presentationTimeOffset="bad" media="seg-$Number$.m4s"/></Representation></AdaptationSet></Period></MPD>"#,
        r#"<MPD type="dynamic" availabilityStartTime="1997-02-31T00:00:00Z" timeShiftBufferDepth="PT2S"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentTemplate timescale="1" duration="1" media="seg-$Number$.m4s"/></Representation></AdaptationSet></Period></MPD>"#,
        r#"<MPD mediaPresentationDuration="PT2S"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentTemplate timescale="1" media="seg-$Time$.m4s"><SegmentTimeline><S t="bad" d="1"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#,
        r#"<MPD mediaPresentationDuration="PT2S"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentTemplate timescale="1" media="seg-$Time$.m4s"><SegmentTimeline><S t="0" d="bad"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#,
        r#"<MPD mediaPresentationDuration="PT2S"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentTemplate timescale="1" media="seg-$Time$.m4s"><SegmentTimeline><S t="0" d="1" r="bad"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#,
        r#"<MPD timeShiftBufferDepth="not-duration"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentList duration="1"><SegmentURL media="seg.m4s"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#,
        r#"<MPD mediaPresentationDuration="not-duration"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentList duration="1"><SegmentURL media="seg.m4s"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#,
    ];

    for mpd in cases {
        assert!(
            DashParser::new()
                .parse(
                    mpd,
                    "https://cdn.example/manifest.mpd",
                    &ParserConfig::default()
                )
                .is_err(),
            "{mpd}"
        );
    }
}

#[test]
fn dash_preserves_absent_defaults_and_plain_frame_rate_behavior() -> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD>
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v1" frameRate="25">
        <SegmentList>
          <SegmentURL media="seg.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let parsed = DashParser::new().parse(
        mpd,
        "https://cdn.example/manifest.mpd",
        &ParserConfig::default(),
    )?;
    let stream = &parsed.streams[0];
    let segment = &stream
        .playlist
        .as_ref()
        .ok_or("missing playlist")?
        .media_parts[0]
        .media_segments[0];

    assert_eq!(stream.bandwidth, Some(0));
    assert_eq!(stream.frame_rate, Some(25.));
    assert_eq!(segment.duration, 0.0);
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
fn dash_representation_media_type_carries_within_adaptation_set() -> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD mediaPresentationDuration="PT2S">
  <Period id="p0" duration="PT2S">
    <AdaptationSet>
      <Representation id="a1" contentType="audio" mimeType="audio/mp4" bandwidth="128000">
        <SegmentList timescale="1" duration="1"><SegmentURL media="a1.m4s"/></SegmentList>
      </Representation>
      <Representation id="a2" bandwidth="64000">
        <SegmentList timescale="1" duration="1"><SegmentURL media="a2.m4s"/></SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let parsed = DashParser::new().parse(
        mpd,
        "http://cdn.example/path/manifest.mpd",
        &ParserConfig::default(),
    )?;

    assert_eq!(parsed.streams[0].media_type, Some(MediaType::Audio));
    assert_eq!(parsed.streams[1].media_type, Some(MediaType::Audio));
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
fn dash_segment_base_roles_and_subtitle_extension() -> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD mediaPresentationDuration="PT10S">
  <Period id="p0">
    <AdaptationSet mimeType="application/ttml+xml" lang="en">
      <Role value="forced-subtitle"/>
      <Representation id="s1">
        <BaseURL>captions.mp4</BaseURL>
        <SegmentBase>
          <Initialization sourceURL="sub.mp4" range="0-10"/>
        </SegmentBase>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let parsed = DashParser::new().parse(
        mpd,
        "http://cdn.example/subs/manifest.mpd",
        &ParserConfig::default(),
    )?;
    let stream = &parsed.streams[0];
    let playlist = stream.playlist.as_ref().ok_or("missing playlist")?;

    assert_eq!(stream.media_type, Some(MediaType::Subtitles));
    assert_eq!(stream.role, Some(RoleType::ForcedSubtitle));
    assert_eq!(stream.extension.as_deref(), Some("ttml"));
    assert_eq!(
        playlist
            .media_init
            .as_ref()
            .and_then(|segment| segment.stop_range()),
        Some(10)
    );
    assert_eq!(playlist.segments_count(), 1);
    assert_eq!(playlist.media_parts[0].media_segments[0].duration, 10.0);
    assert_eq!(
        playlist.media_parts[0].media_segments[0].url,
        "http://cdn.example/subs/captions.mp4"
    );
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

#[test]
fn dash_frame_rate_uses_adaptation_value_before_representation() -> Result<(), Box<dyn Error>> {
    let both_slash = r#"<MPD mediaPresentationDuration="PT1S">
  <Period id="p0" duration="PT1S">
    <AdaptationSet mimeType="video/mp4" frameRate="24000/1001">
      <Representation id="v1" bandwidth="1000" frameRate="30000/1001">
        <SegmentTemplate timescale="1" duration="1" media="seg-$Number$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let parsed = DashParser::new().parse(
        both_slash,
        "http://cdn.example/v/manifest.mpd",
        &ParserConfig::default(),
    )?;
    assert_eq!(parsed.streams[0].frame_rate, Some(23.976));

    let adaptation_plain = r#"<MPD mediaPresentationDuration="PT1S">
  <Period id="p0" duration="PT1S">
    <AdaptationSet mimeType="video/mp4" frameRate="25">
      <Representation id="v1" bandwidth="1000" frameRate="30000/1001">
        <SegmentTemplate timescale="1" duration="1" media="seg-$Number$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let parsed = DashParser::new().parse(
        adaptation_plain,
        "http://cdn.example/v/manifest.mpd",
        &ParserConfig::default(),
    )?;
    assert_eq!(parsed.streams[0].frame_rate, Some(29.97));

    let invalid_adaptation = r#"<MPD mediaPresentationDuration="PT1S">
  <Period id="p0" duration="PT1S">
    <AdaptationSet mimeType="video/mp4" frameRate="24000/bad">
      <Representation id="v1" bandwidth="1000" frameRate="30000/1001">
        <SegmentTemplate timescale="1" duration="1" media="seg-$Number$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
    assert!(
        DashParser::new()
            .parse(
                invalid_adaptation,
                "http://cdn.example/v/manifest.mpd",
                &ParserConfig::default()
            )
            .is_err()
    );
    Ok(())
}

#[test]
fn dash_zero_duration_template_is_rejected() {
    let mpd = r#"<MPD mediaPresentationDuration="PT1S">
  <Period id="p0" duration="PT1S">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <SegmentTemplate timescale="1" duration="0" media="bad-$Number$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    assert!(
        DashParser::new()
            .parse(
                mpd,
                "http://cdn.example/v/manifest.mpd",
                &ParserConfig::default()
            )
            .is_err()
    );
}

#[test]
fn dash_template_without_media_is_rejected() -> Result<(), Box<dyn Error>> {
    let missing_media = r#"<MPD mediaPresentationDuration="PT1S">
  <Period id="p0" duration="PT1S">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <SegmentTemplate timescale="1" duration="1" initialization="init.mp4"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    assert!(
        DashParser::new()
            .parse(
                missing_media,
                "http://cdn.example/v/manifest.mpd",
                &ParserConfig::default()
            )
            .is_err()
    );

    let inherited_media = r#"<MPD mediaPresentationDuration="PT1S">
  <Period id="p0" duration="PT1S">
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate timescale="1" duration="1" media="outer-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let parsed = DashParser::new().parse(
        inherited_media,
        "http://cdn.example/v/manifest.mpd",
        &ParserConfig::default(),
    )?;
    let segment = &parsed.streams[0]
        .playlist
        .as_ref()
        .ok_or("missing playlist")?
        .media_parts[0]
        .media_segments[0];
    assert_eq!(segment.url, "http://cdn.example/v/outer-1.m4s");
    Ok(())
}

#[test]
fn dash_static_periods_with_same_stream_merge_into_parts() -> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD mediaPresentationDuration="PT4S">
  <Period id="p0" duration="PT2S">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000" width="640" height="360">
        <SegmentTemplate timescale="1" duration="1" startNumber="1" media="p0-$Number$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
  <Period id="p1" duration="PT2S">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000" width="640" height="360">
        <SegmentTemplate timescale="1" duration="1" startNumber="1" media="p1-$Number$.m4s"/>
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

    assert_eq!(parsed.streams.len(), 1);
    assert_eq!(playlist.media_parts.len(), 2);
    assert_eq!(playlist.segments_count(), 4);
    assert_eq!(playlist.media_parts[1].media_segments[0].index, 2);
    assert!(
        playlist.media_parts[1].media_segments[0]
            .url
            .contains("p1-1.m4s")
    );
    Ok(())
}

#[test]
fn dash_static_periods_with_same_resource_remain_independently_selectable()
-> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD mediaPresentationDuration="PT4S">
  <Period id="p0" duration="PT2S">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000" width="640" height="360">
        <SegmentTemplate timescale="1" duration="2" startNumber="1" media="same.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
  <Period id="p1" duration="PT2S">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000" width="640" height="360">
        <SegmentTemplate timescale="1" duration="2" startNumber="1" media="same.m4s"/>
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

    assert_eq!(parsed.streams.len(), 1);
    assert_eq!(playlist.media_parts.len(), 2);
    assert_eq!(playlist.segments_count(), 2);
    for id in [0, 1] {
        let mut tracks = parsed.streams.clone();
        haki_dl::vod::drop_parts(&mut tracks, &[id])?;
        assert_eq!(tracks[0].total_duration(), Some(2.));
        assert_eq!(haki_dl::vod::list_parts(&tracks)?[0].id, 1 - id);
    }
    Ok(())
}

#[test]
fn dash_applies_track_defaults_language_filter_and_extension_normalization()
-> Result<(), Box<dyn Error>> {
    let mpd = r#"<MPD mediaPresentationDuration="PT2S">
  <Period id="p0" duration="PT2S">
    <AdaptationSet mimeType="audio/mp4" lang="en@bad">
      <Representation id="a-low" bandwidth="64000"><SegmentTemplate timescale="1" duration="2" media="a-low-$Number$.m4s"/></Representation>
      <Representation id="a-high" bandwidth="128000" volumeAdjust="plus"><SegmentTemplate timescale="1" duration="2" media="a-high-$Number$.m4s"/></Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="application/mp4" codecs="wvtt">
      <Role value="subtitle"/>
      <Representation id="s1" bandwidth="100"><SegmentTemplate timescale="1" duration="2" media="s-$Number$.m4s"/></Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000" width="640" height="360"><SegmentTemplate timescale="1" duration="1" media="v-$Number$.m4s"/></Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let parsed = DashParser::new().parse(
        mpd,
        "http://cdn.example/path/manifest.mpd",
        &ParserConfig::default(),
    )?;
    let video = parsed
        .streams
        .iter()
        .find(|stream| stream.media_type.is_none())
        .ok_or("missing video")?;
    let high_audio = parsed
        .streams
        .iter()
        .find(|stream| stream.group_id.as_deref() == Some("a-high-plus"))
        .ok_or("missing adjusted audio")?;
    let subtitle = parsed
        .streams
        .iter()
        .find(|stream| stream.media_type == Some(MediaType::Subtitles))
        .ok_or("missing subtitle")?;

    assert_eq!(high_audio.language.as_deref(), Some("und"));
    assert_eq!(video.audio_id.as_deref(), Some("a-high-plus"));
    assert_eq!(video.subtitle_id.as_deref(), Some("s1"));
    assert_eq!(video.extension.as_deref(), Some("m4s"));
    assert_eq!(subtitle.extension.as_deref(), Some("m4s"));
    Ok(())
}

#[test]
fn dash_numeric_rates_are_positive_and_finite() -> Result<(), Box<dyn Error>> {
    let parse = |rate: &str| {
        DashParser::new().parse(
        &format!(r#"<MPD mediaPresentationDuration="PT2S"><Period><AdaptationSet mimeType="video/mp4" frameRate="{rate}"><Representation id="v" bandwidth="1"><SegmentList duration="2"><SegmentURL media="a"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#),
        "https://example.test/a.mpd", &ParserConfig::default())
    };
    assert_eq!(parse("23.976")?.streams[0].frame_rate, Some(23.976));
    for rate in ["-1", "0", "NaN", "inf", "0/0", "-1/-2", "1/0"] {
        assert!(parse(rate).is_err(), "{rate}");
    }
    Ok(())
}
