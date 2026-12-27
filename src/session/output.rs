//! Install successful media outputs before removing disposable inputs.
use crate::error::{Error, Result};
use crate::event::ProgressEvent;
use crate::mux::OutputFile;
use std::path::{Path, PathBuf};

pub(super) async fn publish_subtitle(path: &Path, bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() {
        return Err(Error::subtitle("empty subtitle output"));
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    tokio::fs::create_dir_all(parent).await?;
    let staging = crate::file_path::staging(parent).await?;
    tokio::fs::write(&staging, bytes).await?;
    crate::file_path::publish(staging, path).await?;
    Ok(())
}

pub(super) async fn finalize_mux_output_path(
    staged: PathBuf,
    base: &Path,
    cleanup: &[OutputFile],
    events: &mut Vec<ProgressEvent>,
) -> Result<PathBuf> {
    let meta = tokio::fs::symlink_metadata(&staged).await?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(Error::mux("muxer produced no media"));
    }
    let ext = staged
        .extension()
        .map(|s| s.to_owned())
        .ok_or_else(|| Error::mux("missing output extension"))?;
    let preferred = base.with_extension(&ext);
    // Only the generated input being retired may be replaced atomically.
    if cleanup.iter().any(|file| file.file_path == preferred) {
        tokio::fs::rename(&staged, &preferred).await?;
        return Ok(preferred);
    }
    let mut path = preferred;
    let base = base.to_owned();
    let path = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        let mut temp =
            tempfile::TempPath::try_from_path(crate::file_path::for_persistence(&staged)?)?;
        for index in 0..1000 {
            match temp.persist_noclobber(crate::file_path::for_persistence(&path)?) {
                Ok(()) => {
                    return Ok(path);
                }
                Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    temp = error.path;
                    let mut next = base.as_os_str().to_owned();
                    if index > 0 {
                        next.push(format!(".{index}"));
                    }
                    next.push(".");
                    next.push(&ext);
                    path = PathBuf::from(next);
                }
                Err(error) => return Err(Error::Io(error.error)),
            }
        }
        Err(Error::mux("no available output name"))
    })
    .await
    .map_err(|_| Error::mux("output publication task failed"))??;
    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
        events.push(ProgressEvent::MuxProgress {
            message: format!("Rename to {name}"),
        });
    }
    Ok(path)
}

pub(super) async fn install_processed_file(dest: &Path, source: &Path) -> Result<()> {
    if !tokio::fs::symlink_metadata(dest)
        .await
        .is_ok_and(|m| m.is_file() && m.len() > 0)
    {
        return Err(Error::decrypt("decryption tool produced no media"));
    }
    tokio::fs::rename(dest, source).await?;
    Ok(())
}

pub(super) async fn cleanup_mux_inputs(
    generated_outputs: &[OutputFile],
    mux_output: &Path,
    events: &mut Vec<ProgressEvent>,
) -> Result<()> {
    events.push(ProgressEvent::MuxProgress {
        message: "Cleaning files...".to_string(),
    });
    for output in generated_outputs {
        if output.file_path != mux_output && tokio::fs::try_exists(&output.file_path).await? {
            tokio::fs::remove_file(&output.file_path).await?;
            events.push(ProgressEvent::Cleanup {
                path: output.file_path.clone(),
            });
        }
    }
    Ok(())
}
