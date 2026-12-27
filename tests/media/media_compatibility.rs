use haki_dl::{MediaInfo, MuxFormat, OutputFile, plan_ffmpeg_mux};
use std::error::Error;

#[test]
fn hevc_and_dolby_tags_use_the_video_index_and_profile() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let mut file = OutputFile::new(0, temp.path().join("test.mkv"));
    for (codec, profile, expected) in [
        ("hevc (hev1)", None, "hvc1"),
        ("hevc (hev1)", Some(5), "dvh1"),
        ("hevc (dvh1)", Some(8), "hvc1"),
        ("hevc (dvhe)", Some(7), "dvh1"),
        ("hevc (hev1)", Some(7), "hvc1"),
    ] {
        file.media_infos = vec![
            MediaInfo {
                media_type: Some("Audio".into()),
                ..Default::default()
            },
            MediaInfo {
                media_type: Some("Video".into()),
                base_info: Some("h264".into()),
                ..Default::default()
            },
            MediaInfo {
                media_type: Some("Video".into()),
                base_info: Some(codec.into()),
                dolby_vision: profile.is_some(),
                text: profile.map(|p| format!("DOVI profile: {p}")),
                ..Default::default()
            },
        ];
        let plan = |format| {
            plan_ffmpeg_mux(
                "ffmpeg",
                std::slice::from_ref(&file),
                &temp.path().join("movie"),
                format,
                false,
                None,
            )
        };
        let mp4 = plan(MuxFormat::Mp4)?.arguments;
        assert!(mp4.contains("-map 0:v? -map 0:a? -map 0:s?"));
        assert!(mp4.contains("-metadata:s:2 language="));
        assert!(mp4.contains(&format!("-tag:v:1 {expected}")));
        assert!(!mp4.contains("-tag:v:0"));
        assert_eq!(
            plan(MuxFormat::Mkv)?.arguments.contains("-tag:v:1 hvc1"),
            profile.is_some()
        );
        assert!(!plan(MuxFormat::Ts)?.arguments.contains("-tag:v"));
    }
    Ok(())
}

#[test]
fn single_file_ranges_cover_the_object_once() -> Result<(), Box<dyn Error>> {
    let size = 10 * 1024 * 1024i64;
    for length in [1, size - 1, size, size + 1, 2 * size, 2 * size + 1] {
        let chunks =
            haki_dl::download::split_large_single_file_by_size(&Default::default(), length)
                .ok_or("chunks")?;
        let mut cursor = 0;
        for chunk in chunks {
            assert_eq!(chunk.start_range, Some(cursor));
            assert!(chunk.expected_length.is_some_and(|n| n > 0 && n <= size));
            cursor = chunk.stop_range().ok_or("missing stop")? + 1;
        }
        assert_eq!(cursor, length);
    }
    Ok(())
}
