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
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(tempfile::Builder::new()
            .prefix("haki-dl-")
            .tempdir_in(parent)?
            .keep()),
        Err(e) => Err(e.into()),
    }
}

#[derive(Default)]
pub(super) struct OwnedFiles {
    pub sidecars: Vec<PathBuf>,
    media: HashSet<PathBuf>,
    dirs: HashSet<PathBuf>,
}

impl OwnedFiles {
    pub fn track(&mut self, result: &StreamDownloadResult) {
        self.media.extend(result.files.iter().cloned());
        self.dirs.insert(result.temp_dir.clone());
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
        for file in self.media.into_iter().chain(self.sidecars) {
            if file.starts_with(root) {
                match fs::remove_file(&file).await {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        for path in self.dirs.into_iter().chain([root.to_owned()]) {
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
