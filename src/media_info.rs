//! ffmpeg media-info probing shared by download and session logic.

use std::path::Path;
use std::process::Stdio;

use crate::error::{Error, Result};
use crate::mux::MediaInfo;

pub(crate) fn media_info_console_label(info: &MediaInfo) -> String {
    let id = info.id.as_deref().unwrap_or("NaN");
    let fields = [
        info.media_type.as_deref(),
        info.base_info.as_deref(),
        info.resolution.as_deref(),
        info.fps.as_deref(),
        info.bitrate.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|value| !value.is_empty())
    .collect::<Vec<_>>();
    let mut label = format!("{id}: {}", fields.join(", "));
    if info.hdr && !info.dolby_vision {
        label.push_str(" [HDR]");
    }
    if info.dolby_vision {
        label.push_str(" [DOVI]");
    }
    label
}

pub(crate) async fn probe_ffmpeg_media_infos(binary: &Path, file: &Path) -> Result<Vec<MediaInfo>> {
    if file.as_os_str().is_empty() || tokio::fs::metadata(file).await.is_err() {
        return Ok(Vec::new());
    }
    probe_input(binary, file).await
}

pub(crate) async fn probe_input(binary: &Path, file: &Path) -> Result<Vec<MediaInfo>> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::process::Command::new(binary)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .arg("-hide_banner")
            .arg("-i")
            .arg(file)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output(),
    )
    .await
    .map_err(|_| Error::compatibility("media probe timed out"))?
    .map_err(|error| Error::compatibility(error.to_string()))?;
    parse_ffmpeg_media_infos(&String::from_utf8_lossy(&output.stderr))
}

pub(crate) async fn supports_dolby_vision(binary: &Path) -> bool {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::process::Command::new(binary)
            .arg("-version")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .output(),
    )
    .await;
    let Ok(Ok(output)) = output else {
        return false;
    };
    output.status.success()
        && String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|s| s.trim().strip_prefix("libavformat"))
            .filter_map(|s| s.trim().split('.').next()?.parse::<u32>().ok())
            .any(|v| v >= 63)
}

fn parse_ffmpeg_media_infos(output: &str) -> Result<Vec<MediaInfo>> {
    macro_rules! pattern {
        ($text:literal) => {{
            static RE: std::sync::LazyLock<std::result::Result<regex::Regex, regex::Error>> =
                std::sync::LazyLock::new(|| regex::Regex::new($text));
            RE.as_ref()
                .map_err(|e| Error::compatibility(e.to_string()))?
        }};
    }
    let stream_re = pattern!(r"^\s*Stream #.*");
    let id_re = pattern!(r"#0:\d+(\[0x\w+?\])");
    let type_re = pattern!(r": (\w+): (.*)");
    let base_re = pattern!(r"(.*?)(,|$)");
    let replace_re = pattern!(r" / 0x\w+");
    let resolution_re = pattern!(r"\d{2,}x\d+");
    let bitrate_re = pattern!(r"\d+ kb/s");
    let fps_re = pattern!(r"(\d+(\.\d+)?) fps");
    let dovi_re = pattern!(r"DOVI configuration record.*?profile:\s*(\d+)");
    let start_re = pattern!(r"Duration.*?start: (-?\d+(?:\.\d+)?)");
    let start_time_millis = start_re
        .captures(output)
        .and_then(|captures| captures.get(1))
        .and_then(|capture| parse_seconds_to_millis(capture.as_str()));

    let mut infos = Vec::new();
    let mut lines = output.lines().peekable();
    while let Some(line) = lines.next() {
        if !stream_re.is_match(line) {
            continue;
        }
        let mut profile = None;
        while let Some(extra) = lines.next_if(|next| !stream_re.is_match(next)) {
            if let Some(value) = dovi_re.captures(extra).and_then(|c| c.get(1)) {
                profile = Some(value.as_str());
            }
        }
        let captures = type_re.captures(line);
        let media_type = captures
            .as_ref()
            .and_then(|captures| captures.get(1))
            .map(|capture| capture.as_str().to_string());
        let text = captures
            .as_ref()
            .and_then(|captures| captures.get(2))
            .map(|capture| capture.as_str().trim_end().to_string());
        let base_info = text.as_deref().and_then(|text| {
            base_re
                .captures(text)
                .and_then(|captures| captures.get(1))
                .map(|capture| replace_re.replace_all(capture.as_str(), "").to_string())
        });
        let dolby_vision = base_info.as_deref().is_some_and(|base| {
            base.contains("dvhe") || base.contains("dvh1") || base.contains("DOVI")
        }) || media_type
            .as_deref()
            .is_some_and(|value| value.contains("dvvideo"))
            || (profile.is_some() && media_type.as_deref() == Some("Video"));
        let hdr = text
            .as_deref()
            .is_some_and(|value| value.contains("/bt2020/"));
        infos.push(MediaInfo {
            id: id_re
                .captures(line)
                .and_then(|captures| captures.get(1))
                .map(|capture| capture.as_str().to_string()),
            text: text.as_ref().map(|value| match profile {
                Some(p) => format!("{value}, DOVI profile: {p}"),
                None => value.clone(),
            }),
            base_info,
            bitrate: text.as_deref().and_then(|text| {
                bitrate_re
                    .find(text)
                    .map(|matched| matched.as_str().to_string())
            }),
            resolution: text.as_deref().and_then(|text| {
                resolution_re
                    .find(text)
                    .map(|matched| matched.as_str().to_string())
            }),
            fps: text.as_deref().and_then(|text| {
                fps_re
                    .find(text)
                    .map(|matched| matched.as_str().to_string())
            }),
            media_type,
            start_time_millis,
            dolby_vision,
            hdr,
        });
    }

    if infos.is_empty() {
        infos.push(MediaInfo {
            media_type: Some("Unknown".to_string()),
            ..MediaInfo::default()
        });
    }
    Ok(infos)
}

pub(crate) fn parse_seconds_to_millis(value: &str) -> Option<i64> {
    let ms = value.trim().parse::<f64>().ok()? * 1000.0;
    (ms.is_finite() && ms >= i64::MIN as f64 && ms < i64::MAX as f64).then(|| ms.round() as i64)
}
