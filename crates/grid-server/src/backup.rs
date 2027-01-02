use crate::error::ServerError;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path};
use std::process::{Command, Stdio};
use tar::{Archive, Builder, EntryType, Header};
use tempfile::NamedTempFile;
use time::OffsetDateTime;
use uuid::Uuid;

pub const BACKUP_MANIFEST_VERSION: u32 = 1;
pub const MANIFEST_FILE_NAME: &str = "manifest.json";
pub const DB_DUMP_ARCHIVE_PATH: &str = "db/grid.dump";

pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct PgCommandTarget {
    dbname_without_password: String,
    password: Option<String>,
    secrets_to_redact: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct KvPair<'a> {
    key: &'a str,
    raw_pair: &'a str,
    raw_value: &'a str,
    decoded_value: String,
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

/// Verifies archive safety and SHA-256 checksums, stages replacement directories under
/// `data_dir`, restores the PostgreSQL dump via
/// `pg_restore --clean --if-exists --no-owner --no-privileges`, and only then atomically
/// swaps `uploads/` (and `tls/` if present in the archive).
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

    // Stage replacement directories on `data_dir`'s filesystem BEFORE running `pg_restore`
    // so disk copy errors fail before mutating the database, and live directories stay
    // untouched if `pg_restore` fails.
    fs::create_dir_all(data_dir)
        .map_err(|err| ServerError::Internal(format!("failed to create data_dir: {err}")))?;

    let has_tls = manifest.files.iter().any(|f| f.path.starts_with("tls/"));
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

    // Only restore database and swap live directories after full verification and staging succeed.
    if let Err(err) = run_pg_restore(database_url, &staged_dump) {
        let _ = fs::remove_dir_all(&uploads_new);
        if let Some((ref tls_new, _, _)) = tls_pair {
            let _ = fs::remove_dir_all(tls_new);
        }
        return Err(err);
    }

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
/// with a deterministic SHA-256 `manifest.json`, written atomically via `NamedTempFile`
/// (random name, `O_EXCL`, mode `0600` on Unix) in the destination parent directory.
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
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|err| {
        ServerError::Internal(format!("failed to serialize backup manifest: {err}"))
    })?;

    let parent = match archive_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent).map_err(|err| {
        ServerError::Internal(format!("failed to create backup destination dir: {err}"))
    })?;

    let tmp_file = NamedTempFile::new_in(parent).map_err(|err| {
        ServerError::Internal(format!("failed to create temp backup archive: {err}"))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp_file
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| {
                ServerError::Internal(format!("failed to set mode 0600 on backup archive: {err}"))
            })?;
    }

    let encoder = GzEncoder::new(tmp_file, Compression::default());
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
    let tmp_file = encoder
        .finish()
        .map_err(|err| ServerError::Internal(format!("failed to finalize gzip archive: {err}")))?;
    tmp_file
        .as_file()
        .sync_all()
        .map_err(|err| ServerError::Internal(format!("failed to sync backup archive: {err}")))?;

    tmp_file.persist(archive_path).map_err(|err| {
        ServerError::Internal(format!(
            "failed to move backup archive into place: {}",
            err.error
        ))
    })?;

    Ok(manifest)
}

/// Extracts a gzipped tarball into an empty `staging_dir` while strictly enforcing
/// path-traversal, symlink/hardlink/device, duplicate, manifest size cap, manifest,
/// size, SHA-256, and unexpected-file verification.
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
                    ServerError::Internal(format!(
                        "failed to create staged dir '{rel_path}': {err}"
                    ))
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

        let expected_size = entry.header().size().map_err(|err| {
            ServerError::Validation(format!("invalid tar size header for '{rel_path}': {err}"))
        })?;
        // Enforce manifest size cap BEFORE creating the output file or reading bytes.
        if rel_path == MANIFEST_FILE_NAME && expected_size > MAX_MANIFEST_BYTES {
            return Err(ServerError::Validation(
                "backup manifest exceeds maximum allowed size".to_string(),
            ));
        }

        let dest = staging_dir.join(&rel_path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                ServerError::Internal(format!(
                    "failed to create parent dir for '{rel_path}': {err}"
                ))
            })?;
        }

        let is_secret = is_private_key_path(&rel_path);
        let mut out = open_new_regular_file(&dest, is_secret)?;
        let (written, sha256) = if rel_path == MANIFEST_FILE_NAME {
            let mut limited = (&mut entry).take(MAX_MANIFEST_BYTES + 1);
            copy_and_hash(&mut limited, &mut out)
        } else {
            copy_and_hash(&mut entry, &mut out)
        }
        .map_err(|err| ServerError::Validation(format!("failed to extract '{rel_path}': {err}")))?;
        out.sync_all().map_err(|err| {
            ServerError::Internal(format!("failed to sync staged file '{rel_path}': {err}"))
        })?;
        drop(out);

        if rel_path == MANIFEST_FILE_NAME && written > MAX_MANIFEST_BYTES {
            let _ = fs::remove_file(&dest);
            return Err(ServerError::Validation(
                "backup manifest exceeds maximum allowed size".to_string(),
            ));
        }

        #[cfg(unix)]
        if is_secret {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o600)).map_err(|err| {
                ServerError::Internal(format!("failed to chmod 0600 on '{rel_path}': {err}"))
            })?;
        }

        if written != expected_size {
            return Err(ServerError::Validation(format!(
                "size mismatch while extracting '{rel_path}'"
            )));
        }

        seen_files.insert(rel_path, (written, sha256));
    }

    if !seen_files.contains_key(MANIFEST_FILE_NAME) {
        return Err(ServerError::Validation(format!(
            "backup archive is missing {MANIFEST_FILE_NAME}"
        )));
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
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, suffix) = rest.split_at(authority_end);
        let redacted_authority = match authority.rsplit_once('@') {
            Some((userinfo, hostport)) => {
                let redacted_userinfo = match userinfo.split_once(':') {
                    Some((user, _)) => format!("{user}:[REDACTED]"),
                    None => "[REDACTED]".to_string(),
                };
                format!("{redacted_userinfo}@{hostport}")
            }
            None => authority.to_string(),
        };
        let redacted_suffix = redact_uri_query_password(suffix);
        return format!("{scheme}://{redacted_authority}{redacted_suffix}");
    }

    redact_kv_password(url)
}

fn redact_uri_query_password(suffix: &str) -> String {
    let (before_frag, frag) = match suffix.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (suffix, None),
    };
    let (path, query) = match before_frag.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (before_frag, None),
    };

    let Some(query) = query else {
        return suffix.to_string();
    };

    let new_query = query
        .split('&')
        .map(|part| match part.split_once('=') {
            Some((k, _)) if k == "password" => "password=[REDACTED]".to_string(),
            _ => part.to_string(),
        })
        .collect::<Vec<_>>()
        .join("&");

    match frag {
        Some(f) => format!("{path}?{new_query}#{f}"),
        None => format!("{path}?{new_query}"),
    }
}

fn redact_kv_password(conn: &str) -> String {
    match parse_kv_pairs(conn) {
        Ok(pairs) => pairs
            .into_iter()
            .map(|p| {
                if p.key.eq_ignore_ascii_case("password") {
                    "password=[REDACTED]".to_string()
                } else {
                    p.raw_pair.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
        Err(_) => {
            // Fail closed on malformed quotes so a password fragment is never leaked.
            if let Some(idx) = conn.to_ascii_lowercase().find("password=") {
                format!("{}password=[REDACTED]", &conn[..idx])
            } else {
                conn.to_string()
            }
        }
    }
}

fn parse_pg_connection(database_url: &str) -> Result<PgCommandTarget, ServerError> {
    if let Some((scheme, rest)) = database_url.split_once("://") {
        return parse_uri_connection(scheme, rest);
    }
    parse_kv_connection(database_url)
}

fn parse_uri_connection(scheme: &str, rest: &str) -> Result<PgCommandTarget, ServerError> {
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, suffix) = rest.split_at(authority_end);

    let mut password: Option<String> = None;
    let mut secrets_to_redact: Vec<String> = Vec::new();

    let clean_authority = match authority.rsplit_once('@') {
        Some((userinfo, hostport)) => match userinfo.split_once(':') {
            Some((user, raw_pass)) => {
                if !raw_pass.is_empty() {
                    let decoded = percent_decode(raw_pass)?;
                    push_secret(&mut secrets_to_redact, raw_pass);
                    push_secret(&mut secrets_to_redact, &decoded);
                    password = Some(decoded);
                }
                format!("{user}@{hostport}")
            }
            None => authority.to_string(),
        },
        None => authority.to_string(),
    };

    let (before_frag, frag) = match suffix.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (suffix, None),
    };
    let (path, query) = match before_frag.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (before_frag, None),
    };

    let clean_query = match query {
        Some(q) => {
            let mut kept = Vec::new();
            for part in q.split('&') {
                if part.is_empty() {
                    continue;
                }
                if let Some((k, raw_val)) = part.split_once('=') {
                    if k == "password" {
                        if !raw_val.is_empty() {
                            let decoded = percent_decode(raw_val)?;
                            push_secret(&mut secrets_to_redact, raw_val);
                            push_secret(&mut secrets_to_redact, &decoded);
                            password = Some(decoded);
                        }
                        continue;
                    }
                }
                kept.push(part);
            }
            if kept.is_empty() {
                None
            } else {
                Some(kept.join("&"))
            }
        }
        None => None,
    };

    let mut dbname_without_password = format!("{scheme}://{clean_authority}{path}");
    if let Some(q) = clean_query {
        dbname_without_password.push('?');
        dbname_without_password.push_str(&q);
    }
    if let Some(f) = frag {
        dbname_without_password.push('#');
        dbname_without_password.push_str(f);
    }

    secrets_to_redact.sort_by(|a, b| b.len().cmp(&a.len()));
    Ok(PgCommandTarget {
        dbname_without_password,
        password,
        secrets_to_redact,
    })
}

fn parse_kv_connection(conn: &str) -> Result<PgCommandTarget, ServerError> {
    let pairs = parse_kv_pairs(conn)?;
    let mut kept = Vec::new();
    let mut password: Option<String> = None;
    let mut secrets_to_redact = Vec::new();

    for pair in pairs {
        if pair.key.eq_ignore_ascii_case("password") {
            if !pair.decoded_value.is_empty() {
                push_secret(&mut secrets_to_redact, pair.raw_value);
                push_secret(&mut secrets_to_redact, &pair.decoded_value);
                if pair.raw_value.len() >= 2
                    && ((pair.raw_value.starts_with('\'') && pair.raw_value.ends_with('\''))
                        || (pair.raw_value.starts_with('"') && pair.raw_value.ends_with('"')))
                {
                    push_secret(
                        &mut secrets_to_redact,
                        &pair.raw_value[1..pair.raw_value.len() - 1],
                    );
                }
                password = Some(pair.decoded_value);
            }
            continue;
        }
        kept.push(pair.raw_pair);
    }

    secrets_to_redact.sort_by(|a, b| b.len().cmp(&a.len()));
    Ok(PgCommandTarget {
        dbname_without_password: kept.join(" "),
        password,
        secrets_to_redact,
    })
}

fn push_secret(secrets: &mut Vec<String>, candidate: &str) {
    if !candidate.is_empty() && !secrets.iter().any(|s| s == candidate) {
        secrets.push(candidate.to_string());
    }
}

fn percent_decode(input: &str) -> Result<String, ServerError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(ServerError::Validation(
                    "invalid percent-encoding in database URL password".to_string(),
                ));
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or_else(|| {
                ServerError::Validation(
                    "invalid percent-encoding in database URL password".to_string(),
                )
            })?;
            let lo = hex_nibble(bytes[i + 2]).ok_or_else(|| {
                ServerError::Validation(
                    "invalid percent-encoding in database URL password".to_string(),
                )
            })?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| {
        ServerError::Validation("database URL password is not valid UTF-8".to_string())
    })
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_kv_pairs(conn: &str) -> Result<Vec<KvPair<'_>>, ServerError> {
    let bytes = conn.as_bytes();
    let mut i = 0;
    let mut pairs = Vec::new();

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        let pair_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key = &conn[pair_start..i];
        if key.is_empty() {
            return Err(ServerError::Validation(
                "invalid database connection string: empty keyword".to_string(),
            ));
        }

        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            return Err(ServerError::Validation(format!(
                "invalid database connection string: missing '=' after '{key}'"
            )));
        }
        i += 1; // skip '='

        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        let val_start = i;
        let mut decoded = String::new();
        if i < bytes.len() && (bytes[i] == b'\'' || bytes[i] == b'"') {
            let quote = bytes[i];
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                let ch = conn[i..].chars().next().unwrap();
                if ch == '\\' {
                    i += ch.len_utf8();
                    if i >= bytes.len() {
                        return Err(ServerError::Validation(
                            "invalid database connection string: trailing escape".to_string(),
                        ));
                    }
                    let escaped = conn[i..].chars().next().unwrap();
                    decoded.push(escaped);
                    i += escaped.len_utf8();
                } else if ch as u32 == quote as u32 {
                    i += 1;
                    closed = true;
                    break;
                } else {
                    decoded.push(ch);
                    i += ch.len_utf8();
                }
            }
            if !closed {
                return Err(ServerError::Validation(
                    "invalid database connection string: unterminated quoted value".to_string(),
                ));
            }
        } else {
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                let ch = conn[i..].chars().next().unwrap();
                if ch == '\\' {
                    i += ch.len_utf8();
                    if i >= bytes.len() {
                        return Err(ServerError::Validation(
                            "invalid database connection string: trailing escape".to_string(),
                        ));
                    }
                    let escaped = conn[i..].chars().next().unwrap();
                    decoded.push(escaped);
                    i += escaped.len_utf8();
                } else {
                    decoded.push(ch);
                    i += ch.len_utf8();
                }
            }
        }

        let val_end = i;
        pairs.push(KvPair {
            key,
            raw_pair: &conn[pair_start..val_end],
            raw_value: &conn[val_start..val_end],
            decoded_value: decoded,
        });
    }

    Ok(pairs)
}

fn sanitize_pg_stderr(stderr: &[u8], database_url: &str, secrets: &[String]) -> String {
    let mut text = String::from_utf8_lossy(stderr).trim().to_string();
    if !database_url.is_empty() {
        text = text.replace(database_url, &redact_database_url(database_url));
    }
    for secret in secrets {
        if !secret.is_empty() {
            text = text.replace(secret, "[REDACTED]");
        }
    }
    if text.is_empty() {
        "no stderr output".to_string()
    } else {
        text
    }
}

fn run_pg_dump(database_url: &str, dump_path: &Path) -> Result<(), ServerError> {
    let target = parse_pg_connection(database_url)?;
    let mut cmd = Command::new("pg_dump");
    cmd.arg("--format=custom")
        .arg("--no-owner")
        .arg("--no-privileges")
        .arg("--file")
        .arg(dump_path)
        .arg("--dbname")
        .arg(&target.dbname_without_password)
        .stdin(Stdio::null());
    if let Some(ref pw) = target.password {
        cmd.env("PGPASSWORD", pw);
    }

    let output = cmd.output().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            ServerError::Internal(
                "pg_dump not found in PATH; install postgresql-client-16 to create backups"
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
            sanitize_pg_stderr(&output.stderr, database_url, &target.secrets_to_redact)
        )));
    }
    Ok(())
}

fn run_pg_restore(database_url: &str, dump_path: &Path) -> Result<(), ServerError> {
    let target = parse_pg_connection(database_url)?;
    let mut cmd = Command::new("pg_restore");
    cmd.arg("--clean")
        .arg("--if-exists")
        .arg("--no-owner")
        .arg("--no-privileges")
        .arg("--dbname")
        .arg(&target.dbname_without_password)
        .arg(dump_path)
        .stdin(Stdio::null());
    if let Some(ref pw) = target.password {
        cmd.env("PGPASSWORD", pw);
    }

    let output = cmd.output().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            ServerError::Internal(
                "pg_restore not found in PATH; install postgresql-client-16 to restore backups"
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
            sanitize_pg_stderr(&output.stderr, database_url, &target.secrets_to_redact)
        )));
    }
    Ok(())
}

fn validate_archive_path(
    raw_bytes: &[u8],
    allow_dot_dir: bool,
) -> Result<Option<String>, ServerError> {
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
            ServerError::Internal(format!(
                "failed to iterate directory '{}': {err}",
                dir.display()
            ))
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

fn copy_tree_regular_only(
    src: &Path,
    dst: &Path,
    enforce_tls_key_mode: bool,
) -> Result<(), ServerError> {
    fs::create_dir_all(dst).map_err(|err| {
        ServerError::Internal(format!("failed to create directory '{}': {err}", dst.display()))
    })?;
    for entry_res in fs::read_dir(src).map_err(|err| {
        ServerError::Internal(format!("failed to read directory '{}': {err}", src.display()))
    })? {
        let entry = entry_res.map_err(|err| {
            ServerError::Internal(format!(
                "failed to iterate directory '{}': {err}",
                src.display()
            ))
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
            if let Err(rb_err) = fs::rename(old_backup, target) {
                tracing::warn!(
                    target = %target.display(),
                    backup = %old_backup.display(),
                    error = %rb_err,
                    "failed to roll back directory swap"
                );
            }
        }
        return Err(ServerError::Internal(format!(
            "failed to move restored '{}' into place: {err}",
            target.display()
        )));
    }
    Ok(had_existing)
}

fn rollback_dir_swap(target: &Path, old_backup: &Path, had_existing: bool) {
    if let Err(err) = fs::remove_dir_all(target) {
        if err.kind() != io::ErrorKind::NotFound {
            tracing::warn!(
                target = %target.display(),
                error = %err,
                "failed to remove partially swapped directory during rollback"
            );
        }
    }
    if had_existing {
        if let Err(err) = fs::rename(old_backup, target) {
            tracing::warn!(
                target = %target.display(),
                backup = %old_backup.display(),
                error = %err,
                "failed to restore previous directory from backup during rollback"
            );
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_pg_connection_strips_uri_and_query_passwords_and_percent_decodes() {
        let uri = "postgres://grid:p%40ss%20word%2F1%2B2@127.0.0.1:5432/grid?sslmode=disable#frag";
        let parsed = parse_pg_connection(uri).unwrap();
        assert_eq!(
            parsed.dbname_without_password,
            "postgres://grid@127.0.0.1:5432/grid?sslmode=disable#frag"
        );
        assert_eq!(parsed.password.as_deref(), Some("p@ss word/1+2"));
        assert!(!parsed.dbname_without_password.contains("p%40ss"));
        assert_eq!(
            redact_database_url(uri),
            "postgres://grid:[REDACTED]@127.0.0.1:5432/grid?sslmode=disable#frag"
        );
        let scrubbed = sanitize_pg_stderr(
            b"FATAL: auth failed for p@ss word/1+2 using p%40ss%20word%2F1%2B2",
            uri,
            &parsed.secrets_to_redact,
        );
        assert!(!scrubbed.contains("p@ss word/1+2"));
        assert!(!scrubbed.contains("p%40ss"));

        let q_uri = "postgresql://grid@db.local:5432/grid?password=my%20secret%21&sslmode=require";
        let q_parsed = parse_pg_connection(q_uri).unwrap();
        assert_eq!(
            q_parsed.dbname_without_password,
            "postgresql://grid@db.local:5432/grid?sslmode=require"
        );
        assert_eq!(q_parsed.password.as_deref(), Some("my secret!"));
        assert_eq!(
            redact_database_url(q_uri),
            "postgresql://[REDACTED]@db.local:5432/grid?password=[REDACTED]&sslmode=require"
        );

        let no_pw = "postgres://grid@127.0.0.1:5432/grid";
        let no_pw_parsed = parse_pg_connection(no_pw).unwrap();
        assert_eq!(no_pw_parsed.dbname_without_password, no_pw);
        assert_eq!(no_pw_parsed.password, None);

        assert!(parse_pg_connection("postgres://grid:bad%2G@127.0.0.1/grid").is_err());
    }

    #[test]
    fn parse_pg_connection_and_redact_handle_quoted_kv_passwords_with_spaces_and_escapes() {
        let kv = r#"host=127.0.0.1 user=grid password='my \'secret\\ pass' dbname=grid options='-c statement_timeout=5000'"#;
        let parsed = parse_pg_connection(kv).unwrap();
        assert_eq!(
            parsed.dbname_without_password,
            "host=127.0.0.1 user=grid dbname=grid options='-c statement_timeout=5000'"
        );
        assert_eq!(parsed.password.as_deref(), Some(r"my 'secret\ pass"));
        assert_eq!(
            redact_database_url(kv),
            "host=127.0.0.1 user=grid password=[REDACTED] dbname=grid options='-c statement_timeout=5000'"
        );
        let scrubbed = sanitize_pg_stderr(
            br#"conn error password='my \'secret\\ pass' decoded=my 'secret\ pass"#,
            kv,
            &parsed.secrets_to_redact,
        );
        assert!(!scrubbed.contains("secret"));

        let dquoted = r#"host=127.0.0.1 password="two words \"quoted\"" dbname=grid"#;
        let dq_parsed = parse_pg_connection(dquoted).unwrap();
        assert_eq!(dq_parsed.dbname_without_password, "host=127.0.0.1 dbname=grid");
        assert_eq!(
            dq_parsed.password.as_deref(),
            Some(r#"two words "quoted""#)
        );
        assert_eq!(
            redact_database_url(dquoted),
            "host=127.0.0.1 password=[REDACTED] dbname=grid"
        );

        let malformed = "host=127.0.0.1 password='unterminated secret";
        assert!(parse_pg_connection(malformed).is_err());
        let redacted_malformed = redact_database_url(malformed);
        assert!(!redacted_malformed.contains("secret"));
        assert!(redacted_malformed.contains("password=[REDACTED]"));
    }
}
