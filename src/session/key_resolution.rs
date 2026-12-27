use crate::config::DownloadOptions;
use crate::decrypt::{SelectedKey, custom_keys_to_pairs, search_key_text_file, select_key_pair};
use crate::error::Result;
use crate::event::ProgressEvent;
use crate::manifest::{MediaSegment, Stream};

pub(super) fn preferred_decrypt_kid(
    stream: &Stream,
    segment: Option<&MediaSegment>,
    init_info: &crate::decrypt::Mp4ProtectionInfo,
    file_info: &crate::decrypt::Mp4ProtectionInfo,
) -> Option<String> {
    let metadata_kid = init_info.kid.as_ref().or(file_info.kid.as_ref());
    let encryption = segment
        .map(|segment| &segment.encryption)
        .filter(|info| info.kid.is_some() || info.source == crate::manifest::KeySource::Uri)
        .or_else(|| {
            stream_encryption_segments(stream)
                .into_iter()
                .map(|segment| &segment.encryption)
                .find(|info| info.kid.is_some())
        });
    // Preserve explicit track metadata. An HLS delivery hint cannot override an MP4 KID.
    if let Some(info) = encryption
        && let Some(kid) = &info.kid
        && (metadata_kid.is_none()
            || !matches!(
                info.source,
                crate::manifest::KeySource::Uri | crate::manifest::KeySource::Custom
            ))
    {
        return Some(bytes_to_hex(kid));
    }
    metadata_kid.cloned()
}

pub(super) async fn select_supplied_decrypt_key(
    options: &DownloadOptions,
    kid: Option<&str>,
    is_multi_drm: bool,
    stream_id: Option<String>,
    events: &mut Vec<ProgressEvent>,
) -> Result<Option<(Vec<String>, SelectedKey)>> {
    let mut keys = custom_keys_to_pairs(&options.keys);
    if let Some(selected) = select_key_pair(&keys, kid, is_multi_drm) {
        return Ok(Some((keys, selected)));
    }
    if options.key_text_file.is_some() && kid.is_some_and(|id| !id.is_empty()) {
        events.push(ProgressEvent::DecryptProgress {
            stream_id: stream_id.clone(),
            message: "Trying to search for KEY from text file...".to_string(),
        });
    }
    if let Some(found) = search_key_text_file(options.key_text_file.as_deref(), kid).await? {
        events.push(ProgressEvent::DecryptProgress {
            stream_id,
            message: "OK matching key found".to_string(),
        });
        keys.push(found);
    }
    let Some(selected) = select_key_pair(&keys, kid, is_multi_drm) else {
        let detail = match kid.filter(|value| !value.is_empty()) {
            Some(kid) => format!("no supplied --key or key-file entry matches KID {kid}"),
            None => "no KID in manifest or MP4 tenc/sinf and no bare --key".to_string(),
        };
        events.push(ProgressEvent::Warning {
            message: format!("external decrypt key unresolved: {detail}"),
        });
        return Ok(None);
    };
    Ok(Some((keys, selected)))
}

pub(super) fn stream_encryption_segments(stream: &Stream) -> Vec<&MediaSegment> {
    let mut segments = Vec::new();
    if let Some(playlist) = &stream.playlist {
        if let Some(init) = &playlist.media_init {
            segments.push(init);
        }
        segments.extend(
            playlist
                .media_parts
                .iter()
                .flat_map(|part| part.media_segments.iter()),
        );
    }
    segments
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}
