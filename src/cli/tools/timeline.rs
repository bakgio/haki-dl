//! Normalize local recording clocks only when all media inputs overlap.
use super::{Command, Path, PathBuf, Result, Stdio, inputs::extension};
use crate::subtitle::{parse_timestamp_ms, repair_mapped_timing};
use std::time::Duration;

async fn probe(binary: &Path, path: &Path) -> Option<(i64, i64)> {
    let path = tokio::fs::canonicalize(path).await.ok()?;
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        Command::new(binary)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .args(["-hide_banner", "-nostdin", "-i"])
            .arg(path)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    let text = String::from_utf8_lossy(&out.stderr);
    let line = text
        .lines()
        .find_map(|s| s.trim().strip_prefix("Duration: "))?;
    let (length, rest) = line.split_once(", start: ")?;
    let start = crate::media_info::parse_seconds_to_millis(rest.split(',').next()?)?;
    let duration = parse_timestamp_ms(length).ok()?;
    (duration > 0).then_some((start, start.checked_add(duration)?))
}

pub(super) async fn prepare(
    paths: &mut [PathBuf],
    staging: &Path,
    binary: &Path,
    plan: &super::inputs::Plan,
) -> Result<Vec<i64>> {
    let subtitle = |p: &Path| matches!(extension(p).as_str(), "srt" | "vtt");
    if !plan.recording && !paths.iter().any(|p| subtitle(p)) {
        return Ok(Vec::new());
    }
    let mut media = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        if subtitle(p) || matches!(extension(p).as_str(), "ass" | "ssa" | "sup" | "sub" | "idx") {
            continue;
        }
        let Some((start, end)) = probe(binary, p).await else {
            eprintln!("Media clock unavailable. Keeping original timestamps.");
            return Ok(Vec::new());
        };
        media.push((i, start, end));
    }
    let Some(origin) = media.iter().map(|t| t.1).min() else {
        return Ok(Vec::new());
    };
    let latest = media.iter().map(|t| t.1).max().unwrap_or(origin);
    if media.iter().any(|t| t.2 <= latest) {
        eprintln!("Media clocks do not overlap. Keeping original timestamps.");
        return Ok(Vec::new());
    }
    let duration = media
        .iter()
        .map(|t| t.2)
        .max()
        .unwrap_or(origin)
        .saturating_sub(origin);
    for (i, p) in paths.iter_mut().enumerate().filter(|(_, p)| subtitle(p)) {
        if tokio::fs::metadata(&p).await?.len() > 16 * 1024 * 1024 {
            continue;
        }
        let Ok(raw) = tokio::fs::read_to_string(&p).await else {
            continue;
        };
        let map = plan.groups[i].track.as_ref().and_then(|t| t.map.as_deref());
        if let Some(text) = repair_mapped_timing(&raw, origin, duration, map) {
            let dir = staging.join("subtitles");
            tokio::fs::create_dir_all(&dir).await?;
            let copy = dir.join(format!("{i}.{}", extension(p)));
            tokio::fs::write(&copy, text).await?;
            *p = copy;
        }
    }
    let mut delays = vec![0; paths.len()];
    if plan.recording {
        for (i, start, _) in media {
            delays[i] = start.saturating_sub(origin);
        }
    }
    Ok(delays)
}
