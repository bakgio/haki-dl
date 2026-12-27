//! A job owns only its recorded paths. Other writers can add files even
//! after we reserve a private directory, so never remove a tree recursively.
use super::{HashSet, Path, PathBuf, ProgressEvent, Result, StreamDownloadResult};
use std::io::ErrorKind;
use tokio::fs;

pub(super) async fn reserve(preferred: &Path) -> Result<PathBuf> {
    let parent = preferred
        .parent()
        .ok_or_else(|| crate::Error::config("invalid temporary directory"))?;
    fs::create_dir_all(parent).await?;
    match fs::create_dir(preferred).await {
        Ok(()) => Ok(preferred.to_owned()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            Ok(crate::file_path::new_directory(parent).await?.keep())
        }
        Err(e) => Err(e.into()),
    }
}

#[derive(Default)]
pub(super) struct OwnedFiles {
    pub sidecars: Vec<PathBuf>,
    // Store the directory once even for multi-hour recordings.
    media: std::collections::BTreeMap<PathBuf, HashSet<std::ffi::OsString>>,
}

impl OwnedFiles {
    pub fn track(&mut self, result: &StreamDownloadResult) {
        for path in &result.files {
            if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
                self.media
                    .entry(dir.to_owned())
                    .or_default()
                    .insert(name.to_owned());
            }
        }
    }

    pub async fn finish(self, root: &Path, events: &mut Vec<ProgressEvent>) -> Result<()> {
        // A failed/empty publication must leave recoverable input media.
        let mut published = false;
        for event in events.iter().rev() {
            if let ProgressEvent::OutputArtifact(artifact) = event
                && !artifact.path.starts_with(root)
                && fs::symlink_metadata(&artifact.path)
                    .await
                    .is_ok_and(|m| m.is_file() && m.len() > 0)
            {
                published = true;
                break;
            }
        }
        if !published {
            return Ok(());
        }
        let mut dirs = Vec::new();
        let keep_images = std::env::var(super::KEEP_IMAGE_SEGMENTS_ENV)
            .ok()
            .as_deref()
            == Some("1");
        for (dir, names) in self.media {
            if !dir.starts_with(root) || (keep_images && fs::try_exists(dir.join("0.png")).await?) {
                continue;
            }
            for name in names {
                match fs::remove_file(dir.join(name)).await {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
            dirs.push(dir);
        }
        for file in self.sidecars {
            if file.starts_with(root) {
                match fs::remove_file(&file).await {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        for path in dirs.into_iter().chain([root.to_owned()]) {
            if !path.starts_with(root) {
                continue;
            }
            match fs::remove_dir(&path).await {
                Ok(()) => events.push(ProgressEvent::Cleanup { path }),
                Err(e)
                    if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}
