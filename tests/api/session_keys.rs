use haki_dl::{
    CustomKey, DownloadOptions, EncryptionInfo, Error, KeySource, MediaSegment, Mp4ProtectionInfo,
    Playlist, ProgressEvent, Result, Stream, custom_keys_to_pairs,
};

// Exercise the private selection logic without exposing it through the public API.
#[path = "../../src/session/key_resolution.rs"]
mod key_resolution;
use key_resolution::{preferred_decrypt_kid, select_supplied_decrypt_key};

const KID: &str = "000102030405060708090a0b0c0d0e0f";
const OTHER: &str = "101112131415161718191a1b1c1d1e1f";
const KEY: &str = "11111111111111111111111111111111";
const FILE_KEY: &str = "22222222222222222222222222222222";

#[test]
fn delivery_hint_is_secondary_to_mp4_and_does_not_bleed_into_opaque_segments() {
    let mut segment = MediaSegment {
        encryption: EncryptionInfo {
            source: KeySource::Uri,
            kid: Some((0..16).collect()),
            ..EncryptionInfo::default()
        },
        ..MediaSegment::default()
    };
    let stream = Stream {
        playlist: Some(Playlist {
            media_init: Some(segment.clone()),
            ..Playlist::default()
        }),
        ..Stream::default()
    };
    let empty = Mp4ProtectionInfo::default();
    let mp4 = |kid: &str| Mp4ProtectionInfo {
        kid: Some(kid.to_string()),
        ..Mp4ProtectionInfo::default()
    };
    assert_eq!(
        preferred_decrypt_kid(&stream, None, &empty, &empty).as_deref(),
        Some(KID)
    );
    for id in [KID, OTHER] {
        assert_eq!(
            preferred_decrypt_kid(&stream, Some(&segment), &mp4(id), &empty).as_deref(),
            Some(id)
        );
        assert_eq!(
            preferred_decrypt_kid(&stream, None, &empty, &mp4(id)).as_deref(),
            Some(id)
        );
    }
    segment.encryption.source = KeySource::Inline;
    assert_eq!(
        preferred_decrypt_kid(&stream, Some(&segment), &mp4(OTHER), &empty).as_deref(),
        Some(KID)
    );
    segment.encryption.source = KeySource::Uri;
    segment.encryption.kid = None;
    assert!(preferred_decrypt_kid(&stream, Some(&segment), &empty, &empty).is_none());
    assert_eq!(
        preferred_decrypt_kid(&stream, Some(&segment), &mp4(OTHER), &empty).as_deref(),
        Some(OTHER)
    );
}

#[tokio::test]
async fn explicit_keys_take_precedence_and_progress_omits_material() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("keys.txt");
    std::fs::write(&path, format!("{}:{FILE_KEY}", KID.to_ascii_uppercase()))?;
    let mut options = DownloadOptions {
        keys: [KID, OTHER]
            .iter()
            .map(|id| CustomKey::Kid {
                kid_hex: id.to_ascii_uppercase(),
                key_hex: KEY.to_string(),
            })
            .collect(),
        key_text_file: Some(path),
        ..DownloadOptions::default()
    };
    let mut events = Vec::new();
    let (keys, selected) =
        select_supplied_decrypt_key(&options, Some(KID), false, None, &mut events)
            .await?
            .ok_or_else(|| Error::decrypt("expected CLI match"))?;
    assert_eq!(
        selected.key_pair,
        format!("{}:{KEY}", KID.to_ascii_uppercase())
    );
    assert_eq!(keys, custom_keys_to_pairs(&options.keys));
    assert!(events.is_empty());
    options.keys.clear();
    let (_, selected) = select_supplied_decrypt_key(&options, Some(KID), false, None, &mut events)
        .await?
        .ok_or_else(|| Error::decrypt("expected file match"))?;
    assert!(selected.key_pair.ends_with(FILE_KEY));
    assert!(events.iter().all(|event| matches!(event,
        ProgressEvent::DecryptProgress { message, .. } if !message.contains(FILE_KEY))));
    assert!(
        matches!(events.last(), Some(ProgressEvent::DecryptProgress { message, .. }) if message.starts_with("OK "))
    );
    let signed = "media.ts?seg=1&token=example&hmac=sample";
    let masked = "media.ts?seg=1&token=<redacted>&hmac=<redacted>";
    for event in [
        ProgressEvent::StreamSelected {
            stream_id: signed.into(),
        },
        ProgressEvent::StreamTaskCreated {
            stream_id: signed.into(),
            label: signed.into(),
        },
        ProgressEvent::ExtraLog {
            message: format!("After: {signed} end"),
        },
    ] {
        let safe = haki_dl::redact_progress_event(event);
        let text = format!("{safe:?}");
        assert!(text.contains(masked));
        assert!(!text.contains("example") && !text.contains("sample"));
        assert_eq!(haki_dl::redact_progress_event(safe.clone()), safe);
    }
    for (kid, detail) in [(Some(OTHER), OTHER), (None, "no KID")] {
        events.clear();
        assert!(
            select_supplied_decrypt_key(&options, kid, false, None, &mut events)
                .await?
                .is_none()
        );
        assert!(
            matches!(events.last(), Some(ProgressEvent::Warning { message }) if message.contains(detail))
        );
    }
    Ok(())
}
