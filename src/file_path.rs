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
