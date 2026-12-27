use super::*;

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
