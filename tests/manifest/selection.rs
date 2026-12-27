use std::error::Error;

use haki_dl::{
    CustomRange, ExtractorType, HlsParser, MediaPart, MediaSegment, MediaType, ParserConfig,
    Playlist, RoleType, Stream, StreamFilter, apply_custom_range, apply_stream_filters,
    auto_select_for_extractor, clean_ad_segments, filter_drop, filter_keep,
};

#[tokio::test]
async fn audio_rendition_extensions_support_existing_selection_filters()
-> Result<(), Box<dyn Error>> {
    let text = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",LANGUAGE="en",NAME="Surround",CODECS="ec-3",BANDWIDTH=256000,URI="surround.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="b",LANGUAGE="en",NAME="Stereo",CODECS="mp4a.40.2",BANDWIDTH=256000,URI="stereo.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="b",LANGUAGE="fr",NAME="Other",BANDWIDTH=oops,URI="other.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1500000,AUDIO="b",CODECS="avc1.640028,mp4a.40.2"
video.m3u8"#;
    let streams = HlsParser::new()
        .parse(
            text,
            "https://example.test/master.m3u8",
            &ParserConfig::default(),
        )
        .await?
        .streams;
    let audio = &streams[..3];
    assert_eq!(
        (audio[2].bandwidth, audio[2].codecs.as_deref()),
        (None, None)
    );
    let filter = StreamFilter {
        codecs: Some("^ec-3$".into()),
        bandwidth_min: Some(129000),
        bandwidth_max: Some(256000),
        ..StreamFilter::all()
    };
    let selected = filter_keep(audio, Some(&filter))?;
    assert_eq!(selected, &audio[..1]);
    let automatic = auto_select_for_extractor(&streams, Some(ExtractorType::Hls));
    assert!(automatic.contains(&audio[1]) && !automatic.contains(&audio[0]));
    Ok(())
}

#[tokio::test]
async fn linked_audio_only_breaks_hls_bitrate_ties() -> Result<(), Box<dyn Error>> {
    let text = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="surround",LANGUAGE="en",NAME="Main",CHANNELS="6",URI="six.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="stereo",LANGUAGE="en",NAME="Main",CHANNELS="2",URI="two.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="other",LANGUAGE="fr",NAME="Other",URI="fr.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=200,AUDIO="surround"
low.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=400,AUDIO="stereo"
high.m3u8
"#;
    let mut streams = HlsParser::new()
        .parse(
            text,
            "https://example.invalid/master.m3u8",
            &ParserConfig::default(),
        )
        .await?
        .streams;
    let chosen = |streams: &[Stream], kind| {
        let selected = auto_select_for_extractor(streams, Some(kind));
        assert_eq!(selected.len(), 3);
        assert!(selected[0].url.ends_with("/high.m3u8"));
        assert!(selected.iter().any(|s| s.language.as_deref() == Some("fr")));
        selected
            .into_iter()
            .find(|s| s.language.as_deref() == Some("en"))
            .and_then(|s| s.group_id)
    };
    assert_eq!(
        chosen(&streams, ExtractorType::Hls).as_deref(),
        Some("stereo")
    );
    for kind in [ExtractorType::MpegDash, ExtractorType::Mss] {
        assert_eq!(chosen(&streams, kind).as_deref(), Some("surround"));
    }
    for audio in streams
        .iter_mut()
        .filter(|s| s.group_id.as_deref() == Some("surround"))
    {
        audio.bandwidth = Some(128_000);
    }
    assert_eq!(
        chosen(&streams, ExtractorType::Hls).as_deref(),
        Some("surround")
    );
    Ok(())
}

#[test]
fn role_and_video_range_filters_are_applied() -> Result<(), Box<dyn Error>> {
    let streams = vec![
        Stream {
            group_id: Some("main".to_string()),
            video_range: Some("PQ".to_string()),
            media_type: Some(MediaType::Video),
            role: Some(RoleType::Main),
            ..Stream::default()
        },
        Stream {
            group_id: Some("commentary".to_string()),
            video_range: Some("SDR".to_string()),
            media_type: Some(MediaType::Video),
            role: Some(RoleType::Commentary),
            ..Stream::default()
        },
        Stream {
            group_id: Some("forced".to_string()),
            video_range: Some("PQ".to_string()),
            media_type: Some(MediaType::Video),
            role: Some(RoleType::ForcedSubtitle),
            ..Stream::default()
        },
        Stream {
            group_id: Some("numeric".to_string()),
            video_range: Some("PQ".to_string()),
            media_type: Some(MediaType::Video),
            role: Some(RoleType::Numeric(10)),
            ..Stream::default()
        },
    ];
    let filter = StreamFilter {
        for_choice: "all".to_string(),
        range: Some("P.".to_string()),
        role: Some(RoleType::Main),
        ..StreamFilter::default()
    };
    let kept = filter_keep(&streams, Some(&filter))?;

    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].group_id.as_deref(), Some("main"));

    let forced = filter_keep(
        &streams,
        Some(&StreamFilter {
            for_choice: "all".to_string(),
            role: Some(RoleType::ForcedSubtitle),
            ..StreamFilter::default()
        }),
    )?;
    assert_eq!(forced.len(), 1);
    assert_eq!(forced[0].group_id.as_deref(), Some("forced"));

    let numeric = filter_keep(
        &streams,
        Some(&StreamFilter {
            for_choice: "all".to_string(),
            role: Some(RoleType::Numeric(10)),
            ..StreamFilter::default()
        }),
    )?;
    assert_eq!(numeric.len(), 1);
    assert_eq!(numeric[0].group_id.as_deref(), Some("numeric"));

    let no_role = filter_keep(
        &streams,
        Some(&StreamFilter {
            for_choice: "all".to_string(),
            ..StreamFilter::default()
        }),
    )?;
    assert_eq!(no_role.len(), streams.len());
    Ok(())
}

#[test]
fn linked_hls_defaults_choose_one_survivor_per_group() {
    let video = Stream {
        media_type: Some(MediaType::Video),
        audio_id: Some("linked".into()),
        subtitle_id: Some("missing".into()),
        ..Stream::default()
    };
    let track = |kind, id: &str| Stream {
        media_type: Some(kind),
        group_id: Some(id.into()),
        ..Stream::default()
    };
    let other = track(MediaType::Audio, "other");
    let linked = track(MediaType::Audio, "linked");
    let captions = track(MediaType::Subtitles, "cc");
    let mut streams = vec![
        video.clone(),
        other.clone(),
        linked.clone(),
        captions.clone(),
    ];
    assert_eq!(
        haki_dl::interactive_default_streams(&streams),
        [video.clone(), linked, captions.clone()]
    );
    streams.remove(2);
    assert_eq!(
        haki_dl::interactive_default_streams(&streams),
        [video, other, captions]
    );
}

#[test]
fn distinct_subtitle_urls_and_roles_survive_overlapping_filters() -> Result<(), Box<dyn Error>> {
    let first = Stream {
        id: "s".into(),
        media_type: Some(MediaType::Subtitles),
        role: Some(RoleType::Subtitle),
        roles: vec![RoleType::Subtitle],
        url: "a.m3u8".into(),
        ..Stream::default()
    };
    let mut second = first.clone();
    second.url = "b.m3u8".into();
    let mut third = first.clone();
    third.roles.push(RoleType::Commentary);
    let streams = vec![first, second, third];
    assert_eq!(
        auto_select_for_extractor(&streams, Some(ExtractorType::Hls)),
        streams
    );
    let filters = [StreamFilter::all(), StreamFilter::all()];
    assert_eq!(
        apply_stream_filters(&streams, &[], &[], &filters, &[], &[], &[])?,
        streams
    );
    Ok(())
}

#[test]
fn drop_filter_distinguishes_streams_by_display_metadata() -> Result<(), Box<dyn Error>> {
    let streams = vec![
        Stream {
            media_type: Some(MediaType::Video),
            group_id: Some("same".to_string()),
            resolution: Some("1920x1080".to_string()),
            bandwidth: Some(1_000_000),
            video_range: Some("SDR".to_string()),
            ..Stream::default()
        },
        Stream {
            media_type: Some(MediaType::Video),
            group_id: Some("same".to_string()),
            resolution: Some("1920x1080".to_string()),
            bandwidth: Some(2_000_000),
            video_range: Some("PQ".to_string()),
            ..Stream::default()
        },
    ];
    let remaining = filter_drop(
        &streams,
        Some(&StreamFilter {
            for_choice: "all".to_string(),
            bandwidth_max: Some(1_500_000),
            ..StreamFilter::default()
        }),
    )?;

    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].bandwidth, Some(2_000_000));
    assert_eq!(remaining[0].video_range.as_deref(), Some("PQ"));
    Ok(())
}

#[test]
fn drop_filter_preserves_other_languages_with_identical_display_labels()
-> Result<(), Box<dyn Error>> {
    let streams = vec![
        Stream {
            media_type: Some(MediaType::Video),
            group_id: Some("same".to_string()),
            language: Some("eng".to_string()),
            resolution: Some("1920x1080".to_string()),
            bandwidth: Some(2_000_000),
            ..Stream::default()
        },
        Stream {
            media_type: Some(MediaType::Video),
            group_id: Some("same".to_string()),
            language: Some("fra".to_string()),
            resolution: Some("1920x1080".to_string()),
            bandwidth: Some(2_000_000),
            ..Stream::default()
        },
    ];
    let remaining = filter_drop(
        &streams,
        Some(&StreamFilter {
            for_choice: "all".to_string(),
            language: Some("eng".to_string()),
            ..StreamFilter::default()
        }),
    )?;

    assert_eq!(remaining, streams[1..]);
    Ok(())
}

#[test]
fn drop_filters_are_applied_before_keep_filters() -> Result<(), Box<dyn Error>> {
    let streams = vec![
        video("v-high", 3_000_000, "1920x1080"),
        video("v-low", 1_000_000, "1280x720"),
    ];
    let selected = apply_stream_filters(
        &streams,
        &[StreamFilter {
            for_choice: "best".to_string(),
            ..StreamFilter::default()
        }],
        &[],
        &[],
        &[StreamFilter {
            for_choice: "all".to_string(),
            id: Some("v-high".to_string()),
            ..StreamFilter::default()
        }],
        &[],
        &[],
    )?;

    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].group_id.as_deref(), Some("v-low"));
    Ok(())
}

#[test]
fn custom_ranges_and_ad_cleanup_mutate_playlists() -> Result<(), Box<dyn Error>> {
    let mut by_segment = vec![video_with_urls(
        "v",
        &["seg0.ts", "seg1.ts", "seg2.ts", "seg3.ts"],
    )];
    apply_custom_range(
        &mut by_segment,
        Some(&CustomRange::Segment {
            input: "1-2".to_string(),
            start_index: 1,
            end_index: 2,
        }),
    );
    let playlist = by_segment[0].playlist.as_ref().ok_or("missing playlist")?;
    assert_eq!(playlist.segments_count(), 2);
    assert_eq!(by_segment[0].skipped_duration, Some(2.0));

    let mut by_time = vec![video_with_urls(
        "v",
        &["seg0.ts", "seg1.ts", "seg2.ts", "seg3.ts"],
    )];
    apply_custom_range(
        &mut by_time,
        Some(&CustomRange::Time {
            input: "2-4".to_string(),
            start_seconds: 2.0,
            end_seconds: 4.0,
        }),
    );
    let playlist = by_time[0].playlist.as_ref().ok_or("missing playlist")?;
    assert_eq!(playlist.segments_count(), 2);
    assert_eq!(
        playlist.media_parts[0].media_segments[0].url.as_str(),
        "seg1.ts"
    );

    let high_index = i64::from(i32::MAX) + 1;
    let mut high_indexes = vec![Stream {
        media_type: Some(MediaType::Video),
        group_id: Some("high-index".to_string()),
        playlist: Some(Playlist {
            media_parts: vec![MediaPart {
                media_segments: vec![
                    segment(high_index - 1, "before.ts"),
                    segment(high_index, "inside-a.ts"),
                    segment(high_index + 1, "inside-b.ts"),
                ],
            }],
            ..Playlist::default()
        }),
        ..Stream::default()
    }];
    apply_custom_range(
        &mut high_indexes,
        Some(&CustomRange::Segment {
            input: format!("{high_index}-"),
            start_index: high_index,
            end_index: i64::MAX,
        }),
    );
    let playlist = high_indexes[0]
        .playlist
        .as_ref()
        .ok_or("missing playlist")?;
    assert_eq!(playlist.segments_count(), 2);
    assert_eq!(
        playlist.media_parts[0]
            .media_segments
            .iter()
            .map(|segment| segment.url.as_str())
            .collect::<Vec<_>>(),
        vec!["inside-a.ts", "inside-b.ts"]
    );

    let mut with_ads = vec![Stream {
        group_id: Some("ad-test".to_string()),
        playlist: Some(Playlist {
            media_parts: vec![
                MediaPart {
                    media_segments: vec![segment(0, "media/ad/seg0.ts")],
                },
                MediaPart {
                    media_segments: vec![segment(1, "media/main/seg1.ts")],
                },
            ],
            ..Playlist::default()
        }),
        ..Stream::default()
    }];
    clean_ad_segments(&mut with_ads, &["/ad/".to_string()])?;
    let playlist = with_ads[0].playlist.as_ref().ok_or("missing playlist")?;

    assert_eq!(playlist.media_parts.len(), 1);
    assert_eq!(playlist.segments_count(), 1);
    assert_eq!(
        playlist.media_parts[0].media_segments[0].url.as_str(),
        "media/main/seg1.ts"
    );
    Ok(())
}

fn video(group_id: &str, bandwidth: i64, resolution: &str) -> Stream {
    Stream {
        media_type: Some(MediaType::Video),
        group_id: Some(group_id.to_string()),
        bandwidth: Some(bandwidth),
        resolution: Some(resolution.to_string()),
        ..Stream::default()
    }
}

fn video_with_urls(group_id: &str, urls: &[&str]) -> Stream {
    Stream {
        media_type: Some(MediaType::Video),
        group_id: Some(group_id.to_string()),
        playlist: Some(Playlist {
            media_parts: vec![MediaPart {
                media_segments: urls
                    .iter()
                    .enumerate()
                    .map(|(index, url)| MediaSegment {
                        index: index as i64,
                        duration: 2.0,
                        url: (*url).to_string(),
                        ..MediaSegment::default()
                    })
                    .collect(),
            }],
            ..Playlist::default()
        }),
        ..Stream::default()
    }
}

fn segment(index: i64, url: &str) -> MediaSegment {
    MediaSegment {
        index,
        duration: 2.0,
        url: url.to_string(),
        ..MediaSegment::default()
    }
}

#[test]
fn long_file_names_preserve_suffixes_and_distinguish_collisions() -> Result<(), Box<dyn Error>> {
    use haki_dl::{
        DownloadOptions, handle_file_collision_with_reserved, planned_output_path,
        save_name_from_input_with_suffix, stream_temp_dir,
    };
    use std::collections::HashSet;
    let root = tempfile::tempdir()?;
    let title = "\u{1f3a5}\u{4e16}\u{754c}".repeat(50);
    let dated = save_name_from_input_with_suffix(
        &format!("https://example.test/{title}.mpd"),
        "date".into(),
        true,
    );
    assert!(dated.len() <= 200 && dated.ends_with("_date"));
    assert_eq!(
        save_name_from_input_with_suffix("part#1%20a.mpd", String::new(), false),
        "part#1%20a_"
    );
    let mut reserved = HashSet::new();
    for lang in ["fr", "en"] {
        let stream = Stream {
            group_id: Some(title.clone()),
            media_type: Some(MediaType::Subtitles),
            language: Some(lang.into()),
            ..Default::default()
        };
        assert!(
            stream_temp_dir(root.path(), 0, &stream)
                .file_name()
                .is_some_and(|s| s.len() <= 200)
        );
        for tail in ["a", "b"] {
            let options = DownloadOptions {
                save_name: Some(format!("{title}{tail}")),
                ..Default::default()
            };
            let output = planned_output_path(root.path(), &stream, 0, &options);
            assert_eq!(
                output,
                planned_output_path(root.path(), &stream, 0, &options)
            );
            let name = output.file_name().and_then(|s| s.to_str()).ok_or("file")?;
            assert!(
                name.len() <= 240 && name.ends_with(&format!(".{lang}.srt")),
                "{name}"
            );
            assert!(reserved.insert(output.clone()));
            for _ in 0..3 {
                let next = handle_file_collision_with_reserved(&output, &stream, &reserved);
                assert!(next.file_name().is_some_and(|s| s.len() <= 240));
                assert_eq!(next.extension().and_then(|s| s.to_str()), Some("srt"));
                assert!(reserved.insert(next));
            }
        }
    }
    Ok(())
}

#[test]
fn repeated_collisions_keep_the_original_copy_suffix() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("captions.srt");
    let reserved = [path.clone(), dir.path().join("captions.copy.srt")]
        .into_iter()
        .collect();
    assert_eq!(
        haki_dl::handle_file_collision_with_reserved(&path, &Stream::default(), &reserved),
        dir.path().join("captions.copy.copy.srt")
    );
    Ok(())
}
