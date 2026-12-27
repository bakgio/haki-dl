//! Recover recorded tracks without changing the saved fragments.
use super::{Error, Path, PathBuf, Result, inputs::extension};
use crate::subtitle::{self, WebVttSubtitle};
use tokio::io::AsyncReadExt;

#[derive(Clone, Copy)]
enum Caption {
    Srt,
    Vtt,
    Ttml,
    Wvtt(u32),
    Stpp,
}

#[derive(Default)]
pub(super) struct Track {
    pub(super) language: Option<String>,
    format: Option<Caption>,
    pub(super) map: Option<String>,
}

const LIMIT: usize = 16 * 1024 * 1024;

async fn read(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    tokio::fs::File::open(path)
        .await?
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > LIMIT {
        return Err(Error::config(
            "recording metadata or caption fragment exceeds 16 MiB",
        ));
    }
    Ok(bytes)
}

impl Track {
    pub(super) async fn inspect(files: &[PathBuf]) -> Result<Self> {
        let mut track = Self::default();
        let Some(first) = files.first() else {
            return Ok(track);
        };
        let Some(last) = files.last() else {
            return Ok(track);
        };
        track.format = match extension(last).as_str() {
            "srt" => Some(Caption::Srt),
            "vtt" => Some(Caption::Vtt),
            "ttml" => Some(Caption::Ttml),
            "m4s" => {
                let init = read(first).await?;
                track.language = subtitle::track_language(&init).filter(|s| s != "und");
                let (handler, entry, scale) =
                    crate::fragment::recording_track(&init).ok_or_else(|| {
                        Error::config("expected a single initialized recording track")
                    })?;
                match (&handler, &entry) {
                    (_, b"encv" | b"enca" | b"encs" | b"enct") => {
                        return Err(Error::config(
                            "protected recording needs a clear track for merge or mux",
                        ));
                    }
                    (b"vide" | b"soun", _) => None,
                    (_, b"stpp") => Some(Caption::Stpp),
                    (_, b"wvtt") => Some(Caption::Wvtt(scale)),
                    _ => return Err(Error::config("unsupported recording track type")),
                }
            }
            _ => None,
        };
        if track.language.is_none()
            && let Some(dir) = first
                .parent()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
            && let Some((number, rest)) = dir.split_once('_')
            && number.parse::<u32>().is_ok()
            && let Some(label) = rest.rsplit('_').next()
        {
            let code = crate::mux::convert_language_code(label);
            if code != "und" {
                track.language = Some(code);
            }
        }
        Ok(track)
    }

    pub(super) fn is_caption(&self) -> bool {
        self.format.is_some()
    }

    pub(super) async fn captions(
        &mut self,
        files: &[PathBuf],
        output: PathBuf,
    ) -> Result<Option<PathBuf>> {
        let format = self
            .format
            .ok_or_else(|| Error::subtitle("missing recording caption format"))?;
        if matches!(format, Caption::Srt) {
            let bytes = read(&files[0]).await?;
            let text = String::from_utf8_lossy(&bytes);
            let payload = regex::Regex::new(
                r"(?m)^[ \t]*\d+:\d{2}:\d{2}[.,]\d{1,3}[ \t]+-->[^\r\n]*\r?\n[ \t]*[^ \t\r\n]",
            )
            .map_err(|e| Error::subtitle(e.to_string()))?;
            return Ok(payload.is_match(&text).then(|| files[0].clone()));
        }
        let mut merged = WebVttSubtitle::default();
        let mut size = 0usize;
        let mut origin = None;
        let skip = usize::from(matches!(format, Caption::Wvtt(_) | Caption::Stpp));
        for (i, path) in files.iter().skip(skip).enumerate() {
            let bytes = read(path).await?;
            let part = match format {
                Caption::Wvtt(timescale) => {
                    subtitle::extract_wvtt_from_segments(&[bytes], timescale)?
                }
                Caption::Stpp => subtitle::extract_stpp_from_segments(&[bytes], 0, 0)?,
                Caption::Ttml => subtitle::extract_ttml_documents(
                    &[String::from_utf8_lossy(&bytes).into_owned()],
                    0,
                )?,
                Caption::Vtt => {
                    let text = String::from_utf8_lossy(&bytes);
                    let mut part = subtitle::parse_webvtt(&text, 0)?;
                    let header = text
                        .lines()
                        .take_while(|line| !line.trim().is_empty())
                        .map(str::trim)
                        .find(|line| line.starts_with("X-TIMESTAMP-MAP"));
                    if i == 0 {
                        self.map = header.map(str::to_owned);
                        if let Some(line) = header {
                            let (local, ticks) = subtitle::timestamp_map(line)?;
                            origin = Some((ticks as f64 / 90.0 - local).round() as i64);
                        }
                    } else if header.is_some() != self.map.is_some() {
                        return Err(Error::subtitle(
                            "inconsistent timestamp maps in recorded WebVTT",
                        ));
                    }
                    // Normalize each segment against the first map. The last cue
                    // only disambiguates wraparound, never the offset itself.
                    if let (Some(base), Some(line)) = (origin, header) {
                        let position = merged.cues.last().map_or(0, |cue| cue.end_ms);
                        part.align_hls(line, Some(base), 0, position, 0)?;
                    }
                    part
                }
                Caption::Srt => return Err(Error::subtitle("unexpected SRT fragment")),
            };
            for cue in &part.cues {
                if cue.payload.starts_with("Base64::") {
                    return Err(Error::subtitle("cannot mux image captions as text"));
                }
                size = size.saturating_add(cue.payload.len() + cue.settings.len() + 64);
                if size > LIMIT {
                    return Err(Error::subtitle("recorded captions exceed 16 MiB"));
                }
            }
            merged.add_cues_from_one(part);
        }
        if merged.cues.iter().all(|c| c.payload.trim().is_empty()) {
            return Ok(None);
        }
        tokio::fs::write(&output, merged.to_srt()).await?;
        Ok(Some(output))
    }
}
