//! Paths passed to native file publication APIs.
use std::io;
use std::path::{Path, PathBuf};

// On Windows the native move operation used by tempfile needs a verbatim
// path for long names. Resolve the parent only. The destination may be new
// and an existing symlink at the final component must never be followed.
pub(crate) fn for_persistence(path: &Path) -> io::Result<PathBuf> {
    #[cfg(windows)]
    {
        let absolute = std::path::absolute(path)?;
        if let (Some(dir), Some(name)) = (absolute.parent(), absolute.file_name()) {
            return Ok(dir.canonicalize()?.join(name));
        }
    }
    Ok(path.to_owned())
}

/// Native path resolution can touch remote volumes on Windows.
pub(crate) async fn absolute(path: &Path) -> io::Result<PathBuf> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || for_persistence(&path)).await?
}

pub(crate) async fn staging(dir: &Path) -> io::Result<tempfile::TempPath> {
    let dir = dir.to_owned();
    tokio::task::spawn_blocking(move || {
        tempfile::NamedTempFile::new_in(dir).map(|f| f.into_temp_path())
    })
    .await?
}

// Private tool directories can contain many fragments. Move their recursive
// cleanup off the executor, retaining tempfile's ownership on cancellation.
pub(crate) struct Directory {
    path: PathBuf,
    owner: Option<tempfile::TempDir>,
}

impl Directory {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current()
            && let Some(owner) = self.owner.take()
        {
            runtime.spawn_blocking(move || drop(owner));
        }
    }
}

pub(crate) async fn directory(dir: &Path) -> io::Result<Directory> {
    let owner = new_directory(dir).await?;
    Ok(Directory {
        path: owner.path().to_owned(),
        owner: Some(owner),
    })
}

pub(crate) async fn new_directory(dir: &Path) -> io::Result<tempfile::TempDir> {
    let dir = dir.to_owned();
    tokio::task::spawn_blocking(move || tempfile::tempdir_in(dir)).await?
}

pub(crate) async fn publish(file: tempfile::TempPath, dest: &Path) -> io::Result<()> {
    let dest = dest.to_owned();
    tokio::task::spawn_blocking(move || {
        file.persist_noclobber(for_persistence(&dest)?)
            .map_err(|e| e.error)
    })
    .await?
}
