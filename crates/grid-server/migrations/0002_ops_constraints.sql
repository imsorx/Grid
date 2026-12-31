ALTER TABLE upload_sessions
    ADD COLUMN IF NOT EXISTS chunk_size_bytes BIGINT NOT NULL DEFAULT 2097152 CHECK (chunk_size_bytes > 0);

ALTER TABLE upload_sessions
    ADD CONSTRAINT chk_upload_sessions_received_lte_expected
    CHECK (received_bytes <= expected_size);

CREATE TABLE IF NOT EXISTS upload_session_chunks (
    session_id UUID NOT NULL REFERENCES upload_sessions(id) ON DELETE CASCADE,
    chunk_index INT NOT NULL CHECK (chunk_index >= 0),
    size_bytes BIGINT NOT NULL CHECK (size_bytes >= 0),
    sha256 TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (session_id, chunk_index)
);

ALTER TABLE messages
    ADD CONSTRAINT chk_messages_e2ee_body_null
    CHECK (encryption = 'none' OR body IS NULL);

ALTER TABLE mentions
    ADD CONSTRAINT chk_mentions_target_required
    CHECK (kind NOT IN ('user', 'role') OR target_id IS NOT NULL);

CREATE INDEX IF NOT EXISTS idx_event_log_channel_id
    ON event_log (channel_id)
    WHERE channel_id IS NOT NULL;

CREATE UNIQUE INDEX IF NOT EXISTS idx_roles_single_default
    ON roles (is_default)
    WHERE is_default = true;
