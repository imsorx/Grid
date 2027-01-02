pub mod media;

use crate::error::ServerError;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

pub const UPLOADS_SUBDIR: &str = "uploads";
pub const CHUNKS_SUBDIR: &str = "chunks";

/// Generates a new UUID-based storage key formatted as `<aa>/<bb>/<uuid>`,
/// where `<aa>` and `<bb>` are the first 4 lowercase hex characters of the UUID.
pub fn new_storage_key() -> String {
    let id = Uuid::now_v7();
    let simple = id.simple().to_string();
    format!("{}/{}/{}", &simple[0..2], &simple[2..4], id)
}

/// Validates that `storage_key` strictly matches `<aa>/<bb>/<uuid>` with lowercase
/// hex prefix segments matching the UUID's first 4 hex digits and zero traversal segments.
pub fn validate_storage_key(storage_key: &str) -> Result<(), ServerError> {
    if storage_key.is_empty()
        || storage_key.starts_with('/')
        || storage_key.contains('\\')
        || storage_key.contains("..")
        || storage_key.contains('\0')
    {
        return Err(ServerError::Validation("invalid storage key".to_string()));
    }

    let mut parts = storage_key.split('/');
    let (Some(aa), Some(bb), Some(file_part), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ServerError::Validation("invalid storage key".to_string()));
    };

    if aa.len() != 2
        || bb.len() != 2
        || !aa.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !bb.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(ServerError::Validation("invalid storage key".to_string()));
    }

    let parsed = Uuid::parse_str(file_part)
        .map_err(|_| ServerError::Validation("invalid storage key".to_string()))?;
    if parsed.to_string() != file_part {
        return Err(ServerError::Validation("invalid storage key".to_string()));
    }

    let simple = parsed.simple().to_string();
    if &simple[0..2] != aa || &simple[2..4] != bb {
        return Err(ServerError::Validation("invalid storage key".to_string()));
    }

    Ok(())
}

/// Resolves a validated `<aa>/<bb>/<uuid>` storage key strictly under `<data_dir>/uploads`.
pub fn attachment_path(data_dir: &Path, storage_key: &str) -> Result<PathBuf, ServerError> {
    validate_storage_key(storage_key)?;
    Ok(data_dir.join(UPLOADS_SUBDIR).join(storage_key))
}

/// Returns the temporary chunk directory for an upload session.
pub fn chunk_dir_path(data_dir: &Path, session_id: Uuid) -> PathBuf {
    data_dir
        .join(UPLOADS_SUBDIR)
        .join(CHUNKS_SUBDIR)
        .join(session_id.to_string())
}

/// Returns the relative `chunk_dir` stored in `upload_sessions.chunk_dir`.
pub fn relative_chunk_dir(session_id: Uuid) -> String {
    format!("{UPLOADS_SUBDIR}/{CHUNKS_SUBDIR}/{session_id}")
}

/// Returns the on-disk path for a single uploaded chunk index.
pub fn chunk_file_path(data_dir: &Path, session_id: Uuid, chunk_index: u32) -> PathBuf {
    chunk_dir_path(data_dir, session_id).join(format!("{chunk_index:08}"))
}

/// Returns a unique temporary assembly path inside the session's chunk directory.
pub fn temp_assemble_path(data_dir: &Path, session_id: Uuid) -> PathBuf {
    chunk_dir_path(data_dir, session_id).join(format!("assembled.{}.tmp", Uuid::now_v7().simple()))
}

/// Strips directory components, null bytes, and control characters from a user-supplied filename.
/// This sanitized value is stored strictly for display and `Content-Disposition`; it is never used
/// to construct disk paths.
pub fn sanitize_filename(raw: &str) -> Result<String, ServerError> {
    let without_ctrl: String = raw
        .chars()
        .filter(|c| *c != '\0' && !c.is_control())
        .collect();
    let base = without_ctrl
        .rsplit(['/', '\\'])
        .find(|seg| !seg.trim().is_empty())
        .unwrap_or("")
        .trim();

    if base.is_empty() || base == "." || base == ".." {
        return Err(ServerError::Validation("invalid filename".to_string()));
    }
    if base.chars().count() > 255 {
        return Err(ServerError::Validation(
            "filename must be at most 255 characters".to_string(),
        ));
    }
    Ok(base.to_string())
}

/// Writes `bytes` to a sibling temp file and atomically renames it into `target`.
pub async fn write_file_atomic(target: &Path, bytes: &[u8]) -> Result<(), ServerError> {
    let parent = target
        .parent()
        .ok_or_else(|| ServerError::Internal("target path has no parent directory".to_string()))?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|err| ServerError::Internal(format!("failed to create upload dir: {err}")))?;

    let tmp_name = format!(".tmp.{}", Uuid::now_v7().simple());
    let tmp_path = parent.join(tmp_name);
    if let Err(err) = write_sync_file(&tmp_path, bytes).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(err);
    }

    if let Err(err) = tokio::fs::rename(&tmp_path, target).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(ServerError::Internal(format!(
            "failed to move upload into place: {err}"
        )));
    }
    Ok(())
}

/// Creates a sibling temp file containing `bytes` and returns its path so the caller can
/// commit it with `rename` after DB checks succeed.
pub async fn write_temp_sibling(target: &Path, bytes: &[u8]) -> Result<PathBuf, ServerError> {
    let parent = target
        .parent()
        .ok_or_else(|| ServerError::Internal("target path has no parent directory".to_string()))?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|err| ServerError::Internal(format!("failed to create upload dir: {err}")))?;

    let tmp_path = parent.join(format!(".tmp.{}", Uuid::now_v7().simple()));
    if let Err(err) = write_sync_file(&tmp_path, bytes).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(err);
    }
    Ok(tmp_path)
}

async fn write_sync_file(path: &Path, bytes: &[u8]) -> Result<(), ServerError> {
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|err| ServerError::Internal(format!("failed to create temp file: {err}")))?;
    file.write_all(bytes)
        .await
        .map_err(|err| ServerError::Internal(format!("failed to write temp file: {err}")))?;
    file.sync_data()
        .await
        .map_err(|err| ServerError::Internal(format!("failed to sync temp file: {err}")))?;
    Ok(())
}

/// Best-effort removal of a file if it exists.
pub async fn remove_file_quietly(path: &Path) {
    if let Err(err) = tokio::fs::remove_file(path).await {
        if err.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(path = %path.display(), error = %err, "failed to remove temp file");
        }
    }
}

/// Best-effort removal of a directory tree if it exists.
pub async fn remove_dir_quietly(path: &Path) {
    if let Err(err) = tokio::fs::remove_dir_all(path).await {
        if err.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(path = %path.display(), error = %err, "failed to remove chunk dir");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_key_validation_accepts_uuid_layout_and_rejects_traversal() {
        let key = new_storage_key();
        let base = Path::new("/tmp/grid-data");
        assert_eq!(attachment_path(base, &key).unwrap(), base.join("uploads").join(&key));

        for bad in [
            "",
            "../secret",
            "/etc/passwd",
            "ab/cd/../../etc/passwd",
            "ab\\cd\\00000000-0000-0000-0000-000000000000",
            "AB/CD/abcd0000-0000-0000-0000-000000000000",
            "ff/ff/00000000-0000-0000-0000-000000000000",
            "00/00/00000000000000000000000000000000",
            "00/00/not-a-uuid",
            "00/00/00000000-0000-0000-0000-000000000000/extra",
        ] {
            assert!(
                attachment_path(base, bad).is_err(),
                "expected storage key rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn sanitize_filename_strips_paths_and_controls() {
        assert_eq!(sanitize_filename("../../evil.svg").unwrap(), "evil.svg");
        assert_eq!(sanitize_filename(r"C:\fakepath\report.pdf").unwrap(), "report.pdf");
        assert_eq!(sanitize_filename("a\0b\r\nc.png").unwrap(), "abc.png");
        assert!(sanitize_filename("..").is_err());
        assert!(sanitize_filename("/").is_err());
        assert!(sanitize_filename("   \0\n ").is_err());
    }
}
