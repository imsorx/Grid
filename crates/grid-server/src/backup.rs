use crate::error::ServerError;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use tar::{Archive, Builder, EntryType, Header};
use time::OffsetDateTime;
use uuid::Uuid;

pub const BACKUP_MANIFEST_VERSION: u32 = 1;
pub const MANIFEST_FILE_NAME: &str = "manifest.json";
pub const DB_DUMP_ARCHIVE_PATH: &str = "db/grid.dump";

const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;
const IO_BUF_LEN: usize = 64 * 1024;
const UPLOADS_DIR_NAME: &str = "uploads";
const TLS_DIR_NAME: &str = "tls";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupFileEntry {
    pub path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupManifest {
    pub version: u32,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub files: Vec<BackupFileEntry>,
}

/// Creates a verified gzipped tarball backup containing a PostgreSQL custom-format dump
/// (`db/grid.dump`), `uploads/` (if present), `tls/` (if present), and `manifest.json`.
pub fn create_backup(
    database_url: &str,
    data_dir: &Path,
    archive_path: &Path,
) -> Result<BackupManifest, ServerError> {
    let stage = tempfile::Builder::new()
        .prefix("grid-backup-")
        .tempdir()
        .map_err(|err| ServerError::Internal(format!("failed to create backup staging dir: {err}")))?;

    let db_dir = stage.path().join("db");
    fs::create_dir_all(&db_dir)
        .map_err(|err| ServerError::Internal(format!("failed to create backup db dir: {err}")))?;
    let dump_path = db_dir.join("grid.dump");

    run_pg_dump(database_url, &dump_path)?;

    let src_uploads = data_dir.join(UPLOADS_DIR_NAME);
    if src_uploads.exists() {
        let meta = fs::symlink_metadata(&src_uploads).map_err(|err| {
            ServerError::Internal(format!("failed to inspect uploads directory: {err}"))
        })?;
        if !meta.is_dir() {
            return Err(ServerError::Validation(
                "data_dir/uploads must be a directory".to_string(),
            ));
        }
        copy_tree_regular_only(&src_uploads, &stage.path().join(UPLOADS_DIR_NAME), false)?;
    }

    let src_tls = data_dir.join(TLS_DIR_NAME);
    if src_tls.exists() {
        let meta = fs::symlink_metadata(&src_tls).map_err(|err| {
            ServerError::Internal(format!("failed to inspect tls directory: {err}"))
        })?;
        if !meta.is_dir() {
            return Err(ServerError::Validation(
                "data_dir/tls must be a directory".to_string(),
            ));
        }
        copy_tree_regular_only(&src_tls, &stage.path().join(TLS_DIR_NAME), true)?;
    }

    pack_directory_archive(stage.path(), archive_path)
}

/// Verifies archive safety and SHA-256 checksums, restores the PostgreSQL dump via
/// `pg_restore --clean --if-exists --no-owner --no-privileges`, and atomically swaps
/// `uploads/` (and `tls/` if present in the archive).
pub fn restore_backup(
    database_url: &str,
    data_dir: &Path,
    archive_path: &Path,
) -> Result<BackupManifest, ServerError> {
    restore_backup_with_options(database_url, data_dir, archive_path, true)
}

/// Same as [`restore_backup`], but refuses to overwrite non-empty `uploads/` or `tls/`
/// directories when `force` is `false`.
pub fn restore_backup_with_options(
    database_url: &str,
    data_dir: &Path,
    archive_path: &Path,
    force: bool,
) -> Result<BackupManifest, ServerError> {
    if !force
        && (dir_is_non_empty(&data_dir.join(UPLOADS_DIR_NAME))?
            || dir_is_non_empty(&data_dir.join(TLS_DIR_NAME))?)
    {
        return Err(ServerError::Conflict(
            "destination uploads/ or tls/ directory is not empty; re-run with --force to overwrite"
                .to_string(),
        ));
    }

    let stage = tempfile::Builder::new()
        .prefix("grid-restore-")
        .tempdir()
        .map_err(|err| {
            ServerError::Internal(format!("failed to create restore staging dir: {err}"))
        })?;

    let manifest = unpack_and_verify_archive(archive_path, stage.path())?;

    if !manifest.files.iter().any(|f| f.path == DB_DUMP_ARCHIVE_PATH) {
        return Err(ServerError::Validation(format!(
            "backup archive is missing required {DB_DUMP_ARCHIVE_PATH}"
        )));
    }
    let staged_dump = stage.path().join(DB_DUMP_ARCHIVE_PATH);
    let dump_meta = fs::symlink_metadata(&staged_dump).map_err(|err| {
        ServerError::Validation(format!("missing staged database dump: {err}"))
    })?;
    if !dump_meta.is_file() {
        return Err(ServerError::Validation(
            "staged database dump is not a regular file".to_string(),
        ));
    }

    // Only restore database and swap data directories after full archive & checksum verification.
    run_pg_restore(database_url, &staged_dump)?;

    fs::create_dir_all(data_dir)
        .map_err(|err| ServerError::Internal(format!("failed to create data_dir: {err}")))?;

    let has_tls = manifest
        .files
        .iter()
        .any(|f| f.path.starts_with("tls/"));
    let staged_uploads = stage.path().join(UPLOADS_DIR_NAME);
    let uploads_source = if staged_uploads.is_dir() {
        staged_uploads
    } else {
        let empty = stage.path().join(".empty_uploads");
        fs::create_dir_all(&empty).map_err(|err| {
            ServerError::Internal(format!("failed to prepare empty uploads dir: {err}"))
        })?;
        empty
    };

    let swap_id = Uuid::now_v7().simple().to_string();
    let uploads_new = data_dir.join(format!(".{UPLOADS_DIR_NAME}.new.{swap_id}"));
    let uploads_old = data_dir.join(format!(".{UPLOADS_DIR_NAME}.old.{swap_id}"));
    let uploads_target = data_dir.join(UPLOADS_DIR_NAME);

    copy_tree_regular_only(&uploads_source, &uploads_new, false).inspect_err(|_| {
        let _ = fs::remove_dir_all(&uploads_new);
    })?;

    let tls_pair = if has_tls {
        let tls_new = data_dir.join(format!(".{TLS_DIR_NAME}.new.{swap_id}"));
        let tls_old = data_dir.join(format!(".{TLS_DIR_NAME}.old.{swap_id}"));
        let tls_target = data_dir.join(TLS_DIR_NAME);
        if let Err(err) = copy_tree_regular_only(&stage.path().join(TLS_DIR_NAME), &tls_new, true) {
            let _ = fs::remove_dir_all(&uploads_new);
            let _ = fs::remove_dir_all(&tls_new);
            return Err(err);
        }
        Some((tls_new, tls_old, tls_target))
    } else {
        None
    };

    let had_uploads = swap_dir_in(&uploads_new, &uploads_target, &uploads_old).inspect_err(|_| {
        let _ = fs::remove_dir_all(&uploads_new);
        if let Some((ref tls_new, _, _)) = tls_pair {
            let _ = fs::remove_dir_all(tls_new);
        }
    })?;

    let had_tls = if let Some((ref tls_new, ref tls_old, ref tls_target)) = tls_pair {
        match swap_dir_in(tls_new, tls_target, tls_old) {
            Ok(had) => had,
            Err(err) => {
                rollback_dir_swap(&uploads_target, &uploads_old, had_uploads);
                let _ = fs::remove_dir_all(tls_new);
                return Err(err);
            }
        }
    } else {
        false
    };

    if had_uploads {
        let _ = fs::remove_dir_all(&uploads_old);
    }
    if had_tls {
        if let Some((_, ref tls_old, _)) = tls_pair {
            let _ = fs::remove_dir_all(tls_old);
        }
    }

    Ok(manifest)
}

/// Packs all regular files under `source_dir` into a gzipped tarball at `archive_path`
/// with a deterministic SHA-256 `manifest.json`, written atomically via `<archive_path>.tmp`.
pub fn pack_directory_archive(
    source_dir: &Path,
    archive_path: &Path,
) -> Result<BackupManifest, ServerError> {
    let mut rel_paths = Vec::new();
    collect_regular_files(source_dir, source_dir, &mut rel_paths)?;
    rel_paths.sort();

    let mut files = Vec::with_capacity(rel_paths.len());
    let mut seen = HashSet::with_capacity(rel_paths.len());
    for rel in &rel_paths {
        if !seen.insert(rel.clone()) {
            return Err(ServerError::Validation(format!(
                "duplicate archive path '{rel}'"
            )));
        }
        let full_path = source_dir.join(rel);
        let (size_bytes, sha256) = hash_file(&full_path)?;
        files.push(BackupFileEntry {
            path: rel.clone(),
            size_bytes,
            sha256,
        });
    }

    let manifest = BackupManifest {
        version: BACKUP_MANIFEST_VERSION,
        created_at: OffsetDateTime::now_utc(),
        files,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|err| ServerError::Internal(format!("failed to serialize backup manifest: {err}")))?;

    if let Some(parent) = archive_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| {
                ServerError::Internal(format!("failed to create backup destination dir: {err}"))
            })?;
        }
    }

    let tmp_path = temp_archive_path(archive_path);
    let write_res = (|| -> Result<(), ServerError> {
        let file = open_new_archive_file(&tmp_path)?;
        let encoder = GzEncoder::new(file, Compression::default());
        let mut builder = Builder::new(encoder);

        append_bytes_entry(&mut builder, MANIFEST_FILE_NAME, &manifest_bytes, 0o644)?;

        for entry in &manifest.files {
            let full_path = source_dir.join(&entry.path);
            let mode = if is_private_key_path(&entry.path) {
                0o600
            } else {
                0o644
            };
            let mut src = File::open(&full_path).map_err(|err| {
                ServerError::Internal(format!("failed to read '{}' for backup: {err}", entry.path))
            })?;
            let meta = src.metadata().map_err(|err| {
                ServerError::Internal(format!("failed to stat '{}' for backup: {err}", entry.path))
            })?;
            if meta.len() != entry.size_bytes {
                return Err(ServerError::Conflict(format!(
                    "file '{}' changed during backup packaging",
                    entry.path
                )));
            }
            let mut header = Header::new_gnu();
            header.set_entry_type(EntryType::Regular);
            header.set_size(entry.size_bytes);
            header.set_mode(mode);
            header.set_cksum();
            builder
                .append_data(&mut header, &entry.path, &mut src)
                .map_err(|err| {
                    ServerError::Internal(format!("failed to write '{}' to archive: {err}", entry.path))
                })?;
        }

        let encoder = builder
            .into_inner()
            .map_err(|err| ServerError::Internal(format!("failed to finalize tar archive: {err}")))?;
        let file = encoder
            .finish()
            .map_err(|err| ServerError::Internal(format!("failed to finalize gzip archive: {err}")))?;
        file.sync_all()
            .map_err(|err| ServerError::Internal(format!("failed to sync backup archive: {err}")))?;
        drop(file);

        fs::rename(&tmp_path, archive_path).map_err(|err| {
            ServerError::Internal(format!("failed to move backup archive into place: {err}"))
        })?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res?;
    Ok(manifest)
}

/// Extracts a gzipped tarball into an empty `staging_dir` while strictly enforcing
/// path-traversal, symlink/hardlink/device, duplicate, manifest, size, SHA-256, and
/// unexpected-file verification.
pub fn unpack_and_verify_archive(
    archive_path: &Path,
    staging_dir: &Path,
) -> Result<BackupManifest, ServerError> {
    fs::create_dir_all(staging_dir).map_err(|err| {
        ServerError::Internal(format!("failed to create staging directory: {err}"))
    })?;
    if dir_is_non_empty(staging_dir)? {
        return Err(ServerError::Validation(
            "restore staging directory must be empty".to_string(),
        ));
    }

    let archive_file = File::open(archive_path)
        .map_err(|err| ServerError::Validation(format!("failed to open backup archive: {err}")))?;
    let decoder = GzDecoder::new(archive_file);
    let mut archive = Archive::new(decoder);

    let mut seen_files: HashMap<String, (u64, String)> = HashMap::new();
    let mut seen_dirs: HashSet<String> = HashSet::new();

    let entries = archive
        .entries()
        .map_err(|err| ServerError::Validation(format!("invalid tar archive: {err}")))?;

    for entry_res in entries {
        let mut entry = entry_res
            .map_err(|err| ServerError::Validation(format!("invalid tar entry: {err}")))?;

        let entry_type = entry.header().entry_type();
        if entry_type != EntryType::Regular && entry_type != EntryType::Directory {
            return Err(ServerError::Validation(format!(
                "backup archive contains disallowed entry type: {entry_type:?}"
            )));
        }
        if matches!(entry.header().link_name_bytes(), Some(bytes) if !bytes.is_empty()) {
            return Err(ServerError::Validation(
                "backup archive entry must not contain a link target".to_string(),
            ));
        }

        let raw_path_bytes = entry.path_bytes();
        let is_dir = entry_type == EntryType::Directory;
        let Some(rel_path) = validate_archive_path(raw_path_bytes.as_ref(), is_dir)? else {
            continue;
        };

        if is_dir {
            if seen_files.contains_key(&rel_path) {
                return Err(ServerError::Validation(format!(
                    "archive path collision between file and directory '{rel_path}'"
                )));
            }
            if seen_dirs.insert(rel_path.clone()) {
                let dest = staging_dir.join(&rel_path);
                fs::create_dir_all(&dest).map_err(|err| {
                    ServerError::Internal(format!("failed to create staged dir '{rel_path}': {err}"))
                })?;
            }
            continue;
        }

        if seen_dirs.contains(&rel_path) {
            return Err(ServerError::Validation(format!(
                "archive path collision between directory and file '{rel_path}'"
            )));
        }
        if seen_files.contains_key(&rel_path) {
            return Err(ServerError::Validation(format!(
                "backup archive contains duplicate entry '{rel_path}'"
            )));
        }

        let dest = staging_dir.join(&rel_path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                ServerError::Internal(format!("failed to create parent dir for '{rel_path}': {err}"))
            })?;
        }

        let is_secret = is_private_key_path(&rel_path);
        let mut out = open_new_regular_file(&dest, is_secret)?;
        let (written, sha256) = copy_and_hash(&mut entry, &mut out).map_err(|err| {
            ServerError::Validation(format!("failed to extract '{rel_path}': {err}"))
        })?;
        out.sync_all().map_err(|err| {
            ServerError::Internal(format!("failed to sync staged file '{rel_path}': {err}"))
        })?;
        drop(out);

        #[cfg(unix)]
        if is_secret {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o600)).map_err(|err| {
                ServerError::Internal(format!("failed to chmod 0600 on '{rel_path}': {err}"))
            })?;
        }

        let expected_size = entry.header().size().map_err(|err| {
            ServerError::Validation(format!("invalid tar size header for '{rel_path}': {err}"))
        })?;
        if written != expected_size {
            return Err(ServerError::Validation(format!(
                "size mismatch while extracting '{rel_path}'"
            )));
        }

        seen_files.insert(rel_path, (written, sha256));
    }

    let Some((manifest_size, _)) = seen_files.get(MANIFEST_FILE_NAME) else {
        return Err(ServerError::Validation(format!(
            "backup archive is missing {MANIFEST_FILE_NAME}"
        )));
    };
    if *manifest_size > MAX_MANIFEST_BYTES {
        return Err(ServerError::Validation(
            "backup manifest exceeds maximum allowed size".to_string(),
        ));
    }

    let manifest_bytes = fs::read(staging_dir.join(MANIFEST_FILE_NAME)).map_err(|err| {
        ServerError::Validation(format!("failed to read backup manifest: {err}"))
    })?;
    let manifest: BackupManifest = serde_json::from_slice(&manifest_bytes).map_err(|err| {
        ServerError::Validation(format!("failed to parse backup manifest: {err}"))
    })?;

    if manifest.version != BACKUP_MANIFEST_VERSION {
        return Err(ServerError::Validation(format!(
            "unsupported backup manifest version {}",
            manifest.version
        )));
    }

    let mut expected_paths = HashSet::with_capacity(manifest.files.len() + 1);
    expected_paths.insert(MANIFEST_FILE_NAME.to_string());

    for entry in &manifest.files {
        let Some(normalized) = validate_archive_path(entry.path.as_bytes(), false)? else {
            return Err(ServerError::Validation(
                "manifest contains empty file path".to_string(),
            ));
        };
        if normalized != entry.path || normalized == MANIFEST_FILE_NAME {
            return Err(ServerError::Validation(format!(
                "manifest contains invalid file path '{}'",
                entry.path
            )));
        }
        if !expected_paths.insert(normalized.clone()) {
            return Err(ServerError::Validation(format!(
                "manifest contains duplicate file entry '{normalized}'"
            )));
        }

        let Some((actual_size, actual_sha256)) = seen_files.get(&normalized) else {
            return Err(ServerError::Validation(format!(
                "backup archive is missing manifest file '{normalized}'"
            )));
        };
        if *actual_size != entry.size_bytes {
            return Err(ServerError::Validation(format!(
                "size mismatch for '{normalized}': manifest expects {}, archive has {}",
                entry.size_bytes, actual_size
            )));
        }
        if *actual_sha256 != entry.sha256 {
            return Err(ServerError::Validation(format!(
                "SHA-256 checksum mismatch for '{normalized}'"
            )));
        }
    }

    for actual_path in seen_files.keys() {
        if !expected_paths.contains(actual_path) {
            return Err(ServerError::Validation(format!(
                "backup archive contains unexpected file not listed in manifest: '{actual_path}'"
            )));
        }
    }

    Ok(manifest)
}

/// Redacts credentials in a PostgreSQL URL or libpq connection string for safe logging/errors.
pub fn redact_database_url(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://") {
        let authority_end = rest
            .find(['/', '?', '#'])
            .unwrap_or(rest.len());
        let (authority, suffix) = rest.split_at(authority_end);
        if let Some((userinfo, hostport)) = authority.rsplit_once('@') {
            let redacted_userinfo = match userinfo.split_once(':') {
                Some((user, _)) => format!("{user}:[REDACTED]"),
                None => "[REDACTED]".to_string(),
            };
            return format!("{scheme}://{redacted_userinfo}@{hostport}{suffix}");
        }
        return url.to_string();
    }

    redact_kv_password(url)
}

fn redact_kv_password(conn: &str) -> String {
    let mut parts = Vec::new();
    for token in conn.split_whitespace() {
        if let Some((key, _)) = token.split_once('=') {
            if key.eq_ignore_ascii_case("password") {
                parts.push("password=[REDACTED]".to_string());
                continue;
            }
        }
        parts.push(token.to_string());
    }
    parts.join(" ")
}

fn extract_database_password(url: &str) -> Option<String> {
    if let Some((_, rest)) = url.split_once("://") {
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let (userinfo, _) = authority.rsplit_once('@')?;
        let (_, pass) = userinfo.split_once(':')?;
        if !pass.is_empty() {
            return Some(pass.to_string());
        }
    }
    for token in url.split_whitespace() {
        if let Some((key, val)) = token.split_once('=') {
            if key.eq_ignore_ascii_case("password") && !val.is_empty() {
                return Some(val.trim_matches('\'').trim_matches('"').to_string());
            }
        }
    }
    None
}

fn sanitize_pg_stderr(stderr: &[u8], database_url: &str) -> String {
    let mut text = String::from_utf8_lossy(stderr).trim().to_string();
    if !database_url.is_empty() {
        text = text.replace(database_url, &redact_database_url(database_url));
    }
    if let Some(password) = extract_database_password(database_url) {
        text = text.replace(&password, "[REDACTED]");
    }
    if text.is_empty() {
        "no stderr output".to_string()
    } else {
        text
    }
}

fn run_pg_dump(database_url: &str, dump_path: &Path) -> Result<(), ServerError> {
    let output = Command::new("pg_dump")
        .arg("--format=custom")
        .arg("--no-owner")
        .arg("--no-privileges")
        .arg("--file")
        .arg(dump_path)
        .arg("--dbname")
        .arg(database_url)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                ServerError::Internal(
                    "pg_dump not found in PATH; install postgresql-client to create backups"
                        .to_string(),
                )
            } else {
                ServerError::Internal(format!(
                    "failed to execute pg_dump against {}: {err}",
                    redact_database_url(database_url)
                ))
            }
        })?;

    if !output.status.success() {
        return Err(ServerError::Internal(format!(
            "pg_dump failed against {} ({}): {}",
            redact_database_url(database_url),
            output.status,
            sanitize_pg_stderr(&output.stderr, database_url)
        )));
    }
    Ok(())
}

fn run_pg_restore(database_url: &str, dump_path: &Path) -> Result<(), ServerError> {
    let output = Command::new("pg_restore")
        .arg("--clean")
        .arg("--if-exists")
        .arg("--no-owner")
        .arg("--no-privileges")
        .arg("--dbname")
        .arg(database_url)
        .arg(dump_path)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                ServerError::Internal(
                    "pg_restore not found in PATH; install postgresql-client to restore backups"
                        .to_string(),
                )
            } else {
                ServerError::Internal(format!(
                    "failed to execute pg_restore against {}: {err}",
                    redact_database_url(database_url)
                ))
            }
        })?;

    if !output.status.success() {
        return Err(ServerError::Internal(format!(
            "pg_restore failed against {} ({}): {}",
            redact_database_url(database_url),
            output.status,
            sanitize_pg_stderr(&output.stderr, database_url)
        )));
    }
    Ok(())
}

fn validate_archive_path(raw_bytes: &[u8], allow_dot_dir: bool) -> Result<Option<String>, ServerError> {
    if raw_bytes.is_empty() {
        return Err(ServerError::Validation(
            "backup archive contains an empty path".to_string(),
        ));
    }
    if raw_bytes.contains(&0) {
        return Err(ServerError::Validation(
            "backup archive path contains a null byte".to_string(),
        ));
    }
    if raw_bytes.contains(&b'\\') {
        return Err(ServerError::Validation(
            "backup archive path contains a backslash".to_string(),
        ));
    }

    let raw = std::str::from_utf8(raw_bytes).map_err(|_| {
        ServerError::Validation("backup archive path is not valid UTF-8".to_string())
    })?;
    if raw.starts_with('/') {
        return Err(ServerError::Validation(format!(
            "backup archive contains absolute path '{raw}'"
        )));
    }

    // Reject Windows drive prefixes (e.g. `C:foo` or `C:/foo`) even when running on Unix.
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(ServerError::Validation(format!(
            "backup archive contains prefixed path '{raw}'"
        )));
    }

    for seg in raw.split('/') {
        if seg == ".." {
            return Err(ServerError::Validation(format!(
                "backup archive contains path traversal '{raw}'"
            )));
        }
    }

    let mut normalized = Vec::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(part) => {
                let s = part.to_str().ok_or_else(|| {
                    ServerError::Validation("backup archive path is not valid UTF-8".to_string())
                })?;
                if s == ".." {
                    return Err(ServerError::Validation(format!(
                        "backup archive contains path traversal '{raw}'"
                    )));
                }
                normalized.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ServerError::Validation(format!(
                    "backup archive contains disallowed path '{raw}'"
                )));
            }
        }
    }

    if normalized.is_empty() {
        if allow_dot_dir {
            return Ok(None);
        }
        return Err(ServerError::Validation(format!(
            "backup archive contains invalid file path '{raw}'"
        )));
    }

    let joined = normalized.join("/");
    if joined.split('/').any(|s| s.is_empty() || s == ".." || s == ".") {
        return Err(ServerError::Validation(format!(
            "backup archive contains invalid path '{raw}'"
        )));
    }
    Ok(Some(joined))
}

fn collect_regular_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<String>,
) -> Result<(), ServerError> {
    for entry_res in fs::read_dir(dir).map_err(|err| {
        ServerError::Internal(format!("failed to read directory '{}': {err}", dir.display()))
    })? {
        let entry = entry_res.map_err(|err| {
            ServerError::Internal(format!("failed to iterate directory '{}': {err}", dir.display()))
        })?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|err| {
            ServerError::Internal(format!("failed to stat '{}': {err}", path.display()))
        })?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            return Err(ServerError::Validation(format!(
                "refusing to archive symlink '{}'",
                path.display()
            )));
        }
        if file_type.is_dir() {
            collect_regular_files(root, &path, out)?;
        } else if file_type.is_file() {
            let rel = path.strip_prefix(root).map_err(|err| {
                ServerError::Internal(format!("failed to relativize archive path: {err}"))
            })?;
            let rel_str = rel
                .components()
                .map(|c| match c {
                    Component::Normal(s) => s.to_str().ok_or_else(|| {
                        ServerError::Validation("archive path must be valid UTF-8".to_string())
                    }),
                    _ => Err(ServerError::Validation(
                        "archive path must be strictly relative".to_string(),
                    )),
                })
                .collect::<Result<Vec<_>, _>>()?
                .join("/");
            let Some(validated) = validate_archive_path(rel_str.as_bytes(), false)? else {
                continue;
            };
            if validated == MANIFEST_FILE_NAME {
                continue;
            }
            out.push(validated);
        } else {
            return Err(ServerError::Validation(format!(
                "refusing to archive non-regular file '{}'",
                path.display()
            )));
        }
    }
    Ok(())
}

fn copy_tree_regular_only(src: &Path, dst: &Path, enforce_tls_key_mode: bool) -> Result<(), ServerError> {
    fs::create_dir_all(dst).map_err(|err| {
        ServerError::Internal(format!("failed to create directory '{}': {err}", dst.display()))
    })?;
    for entry_res in fs::read_dir(src).map_err(|err| {
        ServerError::Internal(format!("failed to read directory '{}': {err}", src.display()))
    })? {
        let entry = entry_res.map_err(|err| {
            ServerError::Internal(format!("failed to iterate directory '{}': {err}", src.display()))
        })?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path).map_err(|err| {
            ServerError::Internal(format!("failed to stat '{}': {err}", src_path.display()))
        })?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(ServerError::Validation(format!(
                "refusing to copy symlink '{}'",
                src_path.display()
            )));
        }
        if ft.is_dir() {
            copy_tree_regular_only(&src_path, &dst_path, enforce_tls_key_mode)?;
        } else if ft.is_file() {
            let is_secret = enforce_tls_key_mode
                && src_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e == "key");
            let mut input = File::open(&src_path).map_err(|err| {
                ServerError::Internal(format!("failed to open '{}': {err}", src_path.display()))
            })?;
            let mut output = open_new_regular_file(&dst_path, is_secret)?;
            io::copy(&mut input, &mut output).map_err(|err| {
                ServerError::Internal(format!("failed to copy '{}': {err}", src_path.display()))
            })?;
            output.sync_all().map_err(|err| {
                ServerError::Internal(format!("failed to sync '{}': {err}", dst_path.display()))
            })?;
            drop(output);
            #[cfg(unix)]
            if is_secret {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&dst_path, fs::Permissions::from_mode(0o600)).map_err(|err| {
                    ServerError::Internal(format!(
                        "failed to set mode 0600 on '{}': {err}",
                        dst_path.display()
                    ))
                })?;
            }
        } else {
            return Err(ServerError::Validation(format!(
                "refusing to copy non-regular file '{}'",
                src_path.display()
            )));
        }
    }
    Ok(())
}

fn swap_dir_in(new_dir: &Path, target: &Path, old_backup: &Path) -> Result<bool, ServerError> {
    let had_existing = target.exists();
    if had_existing {
        fs::rename(target, old_backup).map_err(|err| {
            ServerError::Internal(format!(
                "failed to move existing '{}' aside: {err}",
                target.display()
            ))
        })?;
    }
    if let Err(err) = fs::rename(new_dir, target) {
        if had_existing {
            let _ = fs::rename(old_backup, target);
        }
        return Err(ServerError::Internal(format!(
            "failed to move restored '{}' into place: {err}",
            target.display()
        )));
    }
    Ok(had_existing)
}

fn rollback_dir_swap(target: &Path, old_backup: &Path, had_existing: bool) {
    let _ = fs::remove_dir_all(target);
    if had_existing {
        let _ = fs::rename(old_backup, target);
    }
}

fn dir_is_non_empty(path: &Path) -> Result<bool, ServerError> {
    match fs::read_dir(path) {
        Ok(mut iter) => match iter.next() {
            Some(Ok(_)) => Ok(true),
            Some(Err(err)) => Err(ServerError::Internal(format!(
                "failed to read directory '{}': {err}",
                path.display()
            ))),
            None => Ok(false),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(ServerError::Internal(format!(
            "failed to inspect directory '{}': {err}",
            path.display()
        ))),
    }
}

fn is_private_key_path(rel_path: &str) -> bool {
    rel_path.starts_with("tls/") && rel_path.ends_with(".key")
}

fn temp_archive_path(archive_path: &Path) -> PathBuf {
    let mut tmp = archive_path.as_os_str().to_os_string();
    tmp.push(".tmp");
    PathBuf::from(tmp)
}

fn open_new_archive_file(path: &Path) -> Result<File, ServerError> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).map_err(|err| {
        ServerError::Internal(format!(
            "failed to create temp archive '{}': {err}",
            path.display()
        ))
    })
}

fn open_new_regular_file(path: &Path, secret: bool) -> Result<File, ServerError> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(if secret { 0o600 } else { 0o644 });
    }
    let _ = secret;
    opts.open(path).map_err(|err| {
        ServerError::Internal(format!("failed to create file '{}': {err}", path.display()))
    })
}

fn append_bytes_entry<W: Write>(
    builder: &mut Builder<W>,
    path: &str,
    bytes: &[u8],
    mode: u32,
) -> Result<(), ServerError> {
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Regular);
    header.set_size(bytes.len() as u64);
    header.set_mode(mode);
    header.set_cksum();
    builder
        .append_data(&mut header, path, bytes)
        .map_err(|err| ServerError::Internal(format!("failed to write '{path}' to archive: {err}")))
}

fn hash_file(path: &Path) -> Result<(u64, String), ServerError> {
    let mut file = File::open(path).map_err(|err| {
        ServerError::Internal(format!("failed to open '{}' for hashing: {err}", path.display()))
    })?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; IO_BUF_LEN];
    let mut total = 0_u64;
    loop {
        let n = file.read(&mut buf).map_err(|err| {
            ServerError::Internal(format!("failed to read '{}' for hashing: {err}", path.display()))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hex::encode(hasher.finalize())))
}

fn copy_and_hash<R: Read, W: Write>(reader: &mut R, writer: &mut W) -> io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; IO_BUF_LEN];
    let mut total = 0_u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n])?;
        total += n as u64;
    }
    Ok((total, hex::encode(hasher.finalize())))
}
