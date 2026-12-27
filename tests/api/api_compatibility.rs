use haki_dl::{DownloadOptions, EncryptionInfo, EncryptionMethod, Playlist, Stream, StreamFilter};

#[test]
fn constructors_keep_defaults_without_requiring_exhaustive_literals() {
    let mut s = Stream::new("v", "movie.mpd");
    s.playlist = Some(Playlist::new(&s.url));
    assert_eq!(s.url, s.original_url);
    assert_eq!(s.segments_count(), 0);
    assert!(s.roles.is_empty());
    assert_eq!(StreamFilter::best().for_choice, "best");
    assert_eq!(StreamFilter::all().for_choice, "all");
    let info = EncryptionInfo::new(EncryptionMethod::None);
    assert_eq!(info, EncryptionInfo::default());
    let settings = DownloadOptions {
        auto_select: true,
        ..Default::default()
    };
    assert!(settings.vod_drop_parts.is_empty());
}

#[cfg(all(feature = "rpc", feature = "serde"))]
#[test]
fn old_manifest_fields_deserialize_without_new_optional_metadata()
-> Result<(), Box<dyn std::error::Error>> {
    let mut s = Stream::new("a", "audio.m3u8");
    s.playlist = Some(Playlist::new(&s.url));
    let mut old = serde_json::to_value(&s)?;
    old.as_object_mut().ok_or("stream missing")?.remove("roles");
    old["playlist"]
        .as_object_mut()
        .ok_or("playlist missing")?
        .remove("sections");
    let restored: Stream = serde_json::from_value(old)?;
    assert_eq!(s, restored);
    let mut info = serde_json::to_value(EncryptionInfo::default())?;
    for key in ["key_format", "key_format_versions"] {
        info.as_object_mut()
            .ok_or("encryption info missing")?
            .remove(key);
    }
    assert_eq!(
        serde_json::from_value::<EncryptionInfo>(info)?,
        EncryptionInfo::default()
    );
    Ok(())
}
#[test]
fn existing_source_kinds_keep_their_numeric_values() {
    use haki_dl::LoadedSourceKind::*;
    assert_eq!(
        [Hls, Dash, Mss, HttpLiveTs, BinaryData].map(|kind| kind as usize),
        [0, 1, 2, 3, 4]
    );
}
