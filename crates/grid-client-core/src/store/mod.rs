pub mod profiles;
pub mod secrets;

use crate::error::{ClientError, Result};
use directories::ProjectDirs;
use std::io::Write;
use std::path::Path;
use tempfile::NamedTempFile;

pub(crate) fn project_dirs() -> Result<ProjectDirs> {
    ProjectDirs::from("dev", "grid", "grid-desktop")
        .ok_or_else(|| ClientError::Storage("unable to resolve platform app directories".into()))
}

/// Atomically writes `bytes` to `path` with private (`0600` on Unix) permissions.
pub(crate) fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    std::fs::create_dir_all(parent)
        .map_err(|e| ClientError::Storage(format!("create dir {}: {e}", parent.display())))?;

    let mut tmp = NamedTempFile::new_in(parent)
        .map_err(|e| ClientError::Storage(format!("create temp file in {}: {e}", parent.display())))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        tmp.as_file()
            .set_permissions(perms)
            .map_err(|e| ClientError::Storage(format!("set 0600 permissions: {e}")))?;
    }

    tmp.write_all(bytes)
        .map_err(|e| ClientError::Storage(format!("write temp file: {e}")))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| ClientError::Storage(format!("sync temp file: {e}")))?;

    tmp.persist(path)
        .map_err(|e| ClientError::Storage(format!("persist {}: {}", path.display(), e.error)))?;

    Ok(())
}
