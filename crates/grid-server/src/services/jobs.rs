use crate::error::ServerError;
use crate::storage;
use crate::AppState;
use sqlx::{PgPool, Row};
use std::path::Path;
use time::{Duration, OffsetDateTime};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

pub const DEFAULT_DELETED_ATTACHMENT_GRACE_SECS: i64 = 3600;
pub const DEFAULT_EXPIRED_SESSION_GRACE_DAYS: i64 = 7;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintenanceReport {
    pub expired_upload_sessions_deleted: u64,
    pub soft_deleted_attachments_purged: u64,
    pub expired_sessions_deleted: u64,
    pub event_log_rows_trimmed: u64,
    pub channel_messages_pruned: u64,
    pub dm_messages_pruned: u64,
    pub retention_attachments_purged: u64,
    pub audit_logs_pruned: u64,
}

impl MaintenanceReport {
    pub fn total_deleted_rows(&self) -> u64 {
        self.expired_upload_sessions_deleted
            + self.soft_deleted_attachments_purged
            + self.expired_sessions_deleted
            + self.event_log_rows_trimmed
            + self.channel_messages_pruned
            + self.dm_messages_pruned
            + self.retention_attachments_purged
            + self.audit_logs_pruned
    }
}

pub async fn run_maintenance_cycle(
    pool: &PgPool,
    data_dir: &Path,
    event_log_retention_rows: i64,
) -> Result<MaintenanceReport, ServerError> {
    run_maintenance_cycle_with_grace(
        pool,
        data_dir,
        event_log_retention_rows,
        DEFAULT_DELETED_ATTACHMENT_GRACE_SECS,
    )
    .await
}

pub async fn run_maintenance_cycle_with_grace(
    pool: &PgPool,
    data_dir: &Path,
    event_log_retention_rows: i64,
    deleted_attachment_grace_secs: i64,
) -> Result<MaintenanceReport, ServerError> {
    let mut report = MaintenanceReport::default();

    // 1. Clean expired uncompleted upload sessions: remove chunk dirs derived strictly from UUID
    // before deleting each DB row so I/O errors or crashes leave the row to retry next cycle.
    let expired_session_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id \
         FROM upload_sessions \
         WHERE expires_at < now() \
           AND completed_attachment_id IS NULL",
    )
    .fetch_all(pool)
    .await?;

    let mut expired_sessions_deleted = 0_u64;
    for session_id in expired_session_ids {
        let dir = storage::chunk_dir_path(data_dir, session_id);
        if !remove_dir_checked(&dir).await {
            continue;
        }
        expired_sessions_deleted += sqlx::query(
            "DELETE FROM upload_sessions \
             WHERE id = $1 \
               AND expires_at < now() \
               AND completed_attachment_id IS NULL",
        )
        .bind(session_id)
        .execute(pool)
        .await?
        .rows_affected();
    }
    report.expired_upload_sessions_deleted = expired_sessions_deleted;

    // 2. Purge soft-deleted attachments past the grace window (skipping active avatars/icons).
    report.soft_deleted_attachments_purged =
        purge_soft_deleted_attachments(pool, data_dir, None, deleted_attachment_grace_secs).await?;

    // 3. Clean expired/revoked sessions past retention cutoff (leave `devices` intact for FKs).
    let session_cutoff =
        OffsetDateTime::now_utc() - Duration::days(DEFAULT_EXPIRED_SESSION_GRACE_DAYS);
    report.expired_sessions_deleted = sqlx::query(
        "DELETE FROM sessions \
         WHERE expires_at < $1 \
            OR (revoked_at IS NOT NULL AND revoked_at < $1)",
    )
    .bind(session_cutoff)
    .execute(pool)
    .await?
    .rows_affected();

    // 4. Trim `event_log` to keep at most `event_log_retention_rows` newest rows.
    if event_log_retention_rows > 0 {
        report.event_log_rows_trimmed = sqlx::query(
            "DELETE FROM event_log \
             WHERE seq <= ( \
                 SELECT seq \
                 FROM event_log \
                 ORDER BY seq DESC \
                 OFFSET $1 \
                 LIMIT 1 \
             )",
        )
        .bind(event_log_retention_rows)
        .execute(pool)
        .await?
        .rows_affected();
    }

    // 5. Apply workspace retention policies (NULL means keep forever).
    if let Some(settings) = sqlx::query(
        "SELECT retention_days, dm_retention_days, audit_retention_days \
         FROM workspace_settings \
         WHERE id = 1",
    )
    .fetch_optional(pool)
    .await?
    {
        if let Some(days) = settings.get::<Option<i32>, _>("retention_days") {
            let (msgs, atts) = prune_messages_for_retention(pool, data_dir, false, days).await?;
            report.channel_messages_pruned = msgs;
            report.retention_attachments_purged += atts;
        }

        if let Some(days) = settings.get::<Option<i32>, _>("dm_retention_days") {
            let (msgs, atts) = prune_messages_for_retention(pool, data_dir, true, days).await?;
            report.dm_messages_pruned = msgs;
            report.retention_attachments_purged += atts;
        }

        if let Some(days) = settings.get::<Option<i32>, _>("audit_retention_days") {
            if days > 0 {
                let cutoff = OffsetDateTime::now_utc() - Duration::days(i64::from(days));
                report.audit_logs_pruned =
                    sqlx::query("DELETE FROM audit_logs WHERE created_at < $1")
                        .bind(cutoff)
                        .execute(pool)
                        .await?
                        .rows_affected();
            }
        }
    }

    Ok(report)
}

async fn purge_soft_deleted_attachments(
    pool: &PgPool,
    data_dir: &Path,
    only_ids: Option<&[Uuid]>,
    grace_secs: i64,
) -> Result<u64, ServerError> {
    let cutoff = OffsetDateTime::now_utc() - Duration::seconds(grace_secs.max(0));
    let rows = sqlx::query(
        "SELECT a.id, a.storage_key, a.thumb_storage_key \
         FROM attachments a \
         WHERE a.deleted_at IS NOT NULL \
           AND a.deleted_at <= $1 \
           AND ($2::uuid[] IS NULL OR a.id = ANY($2)) \
           AND NOT EXISTS (SELECT 1 FROM users u WHERE u.avatar_attachment_id = a.id) \
           AND NOT EXISTS (SELECT 1 FROM workspace_settings ws WHERE ws.icon_attachment_id = a.id)",
    )
    .bind(cutoff)
    .bind(only_ids)
    .fetch_all(pool)
    .await?;

    let mut purged = 0_u64;
    for row in rows {
        let id: Uuid = row.get("id");
        let storage_key: String = row.get("storage_key");
        let thumb_storage_key: Option<String> = row.get("thumb_storage_key");

        let main_path = match storage::attachment_path(data_dir, &storage_key) {
            Ok(path) => path,
            Err(err) => {
                tracing::warn!(
                    attachment_id = %id,
                    error = %err,
                    "skipping attachment GC due to invalid storage_key"
                );
                continue;
            }
        };

        let thumb_path = match thumb_storage_key.as_deref() {
            Some(key) => match storage::attachment_path(data_dir, key) {
                Ok(path) => Some(path),
                Err(err) => {
                    tracing::warn!(
                        attachment_id = %id,
                        error = %err,
                        "skipping attachment GC due to invalid thumb_storage_key"
                    );
                    continue;
                }
            },
            None => None,
        };

        if !remove_file_checked(&main_path).await {
            continue;
        }
        if let Some(ref tp) = thumb_path {
            if !remove_file_checked(tp).await {
                continue;
            }
        }

        let deleted = sqlx::query(
            "DELETE FROM attachments a \
             WHERE a.id = $1 \
               AND a.deleted_at IS NOT NULL \
               AND NOT EXISTS (SELECT 1 FROM users u WHERE u.avatar_attachment_id = a.id) \
               AND NOT EXISTS (SELECT 1 FROM workspace_settings ws WHERE ws.icon_attachment_id = a.id)",
        )
        .bind(id)
        .execute(pool)
        .await?
        .rows_affected();
        purged += deleted;
    }

    Ok(purged)
}

async fn remove_dir_checked(path: &Path) -> bool {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to remove expired upload chunk dir"
            );
            false
        }
    }
}

async fn remove_file_checked(path: &Path) -> bool {
    match tokio::fs::remove_file(path).await {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "failed to remove attachment file");
            false
        }
    }
}

async fn prune_messages_for_retention(
    pool: &PgPool,
    data_dir: &Path,
    is_dm: bool,
    retention_days: i32,
) -> Result<(u64, u64), ServerError> {
    if retention_days <= 0 {
        return Ok((0, 0));
    }
    let cutoff = OffsetDateTime::now_utc() - Duration::days(i64::from(retention_days));

    let mut tx = pool.begin().await?;

    // Lock candidate rows in deterministic order so concurrent pins or replies cannot race
    // with the thread protection check and deletion.
    let locked_candidates: Vec<Uuid> = if is_dm {
        sqlx::query_scalar(
            "SELECT m.id \
             FROM messages m \
             JOIN channels c ON c.id = m.channel_id \
             WHERE c.kind IN ('dm', 'group_dm') \
               AND m.pinned_at IS NULL \
               AND m.created_at < $1 \
             ORDER BY m.id ASC \
             FOR UPDATE OF m",
        )
        .bind(cutoff)
        .fetch_all(&mut *tx)
        .await?
    } else {
        sqlx::query_scalar(
            "SELECT m.id \
             FROM messages m \
             JOIN channels c ON c.id = m.channel_id \
             WHERE c.kind NOT IN ('dm', 'group_dm') \
               AND m.pinned_at IS NULL \
               AND m.created_at < $1 \
             ORDER BY m.id ASC \
             FOR UPDATE OF m",
        )
        .bind(cutoff)
        .fetch_all(&mut *tx)
        .await?
    };

    if locked_candidates.is_empty() {
        tx.commit().await?;
        return Ok((0, 0));
    }

    // Protect any message referenced (directly or transitively) via `thread_root_id`
    // (ON DELETE CASCADE) by a message outside `locked_candidates` (e.g. pinned or newer reply).
    let to_delete: Vec<Uuid> = sqlx::query_scalar(
        "WITH RECURSIVE protected AS ( \
             SELECT DISTINCT m.thread_root_id AS id \
             FROM messages m \
             WHERE m.thread_root_id IS NOT NULL \
               AND NOT (m.id = ANY($1)) \
             UNION \
             SELECT parent.thread_root_id AS id \
             FROM protected p \
             JOIN messages parent ON parent.id = p.id \
             WHERE parent.thread_root_id IS NOT NULL \
         ) \
         SELECT m.id \
         FROM messages m \
         WHERE m.id = ANY($1) \
           AND NOT EXISTS (SELECT 1 FROM protected p WHERE p.id = m.id)",
    )
    .bind(&locked_candidates)
    .fetch_all(&mut *tx)
    .await?;

    if to_delete.is_empty() {
        tx.commit().await?;
        return Ok((0, 0));
    }

    // Mark linked attachments deleted and unlink them inside the same transaction so a crash
    // before disk removal leaves them scheduled for GC rather than orphaned.
    let attachment_ids: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE attachments a \
         SET deleted_at = COALESCE(a.deleted_at, now()), message_id = NULL \
         WHERE a.message_id = ANY($1) \
           AND NOT EXISTS (SELECT 1 FROM users u WHERE u.avatar_attachment_id = a.id) \
           AND NOT EXISTS (SELECT 1 FROM workspace_settings ws WHERE ws.icon_attachment_id = a.id) \
         RETURNING a.id",
    )
    .bind(&to_delete)
    .fetch_all(&mut *tx)
    .await?;

    let deleted_messages = sqlx::query("DELETE FROM messages WHERE id = ANY($1)")
        .bind(&to_delete)
        .execute(&mut *tx)
        .await?
        .rows_affected();

    tx.commit().await?;

    let purged_attachments = if attachment_ids.is_empty() {
        0
    } else {
        purge_soft_deleted_attachments(pool, data_dir, Some(&attachment_ids), 0).await?
    };

    Ok((deleted_messages, purged_attachments))
}

pub fn spawn_maintenance_loop(
    state: AppState,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let interval_secs = state.config.job_interval_secs.max(1);
    tokio::spawn(async move {
        if *shutdown_rx.borrow() {
            return;
        }
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Skip the immediate first tick so startup does not trigger an unscheduled purge.
        interval.tick().await;

        loop {
            tokio::select! {
                biased;
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    match run_maintenance_cycle(
                        &state.pool,
                        &state.config.data_dir,
                        state.config.event_log_retention_rows,
                    )
                    .await
                    {
                        Ok(report) => {
                            let total = report.total_deleted_rows();
                            state.metrics.inc_jobs_runs();
                            state.metrics.add_jobs_deleted_rows(total);
                            if total > 0 {
                                tracing::info!(
                                    expired_upload_sessions = report.expired_upload_sessions_deleted,
                                    soft_deleted_attachments = report.soft_deleted_attachments_purged,
                                    expired_sessions = report.expired_sessions_deleted,
                                    event_log_rows_trimmed = report.event_log_rows_trimmed,
                                    channel_messages_pruned = report.channel_messages_pruned,
                                    dm_messages_pruned = report.dm_messages_pruned,
                                    retention_attachments_purged = report.retention_attachments_purged,
                                    audit_logs_pruned = report.audit_logs_pruned,
                                    "maintenance cycle completed"
                                );
                            } else {
                                tracing::debug!("maintenance cycle completed (no deletions)");
                            }
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "maintenance cycle failed");
                        }
                    }
                }
            }
        }
        tracing::info!("maintenance loop stopped");
    })
}
