use super::*;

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
