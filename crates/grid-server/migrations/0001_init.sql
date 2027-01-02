CREATE EXTENSION IF NOT EXISTS citext;

CREATE TYPE encryption_mode AS ENUM ('none', 'e2ee_v1');
CREATE TYPE registration_mode AS ENUM ('invite_only', 'admin_approval', 'open');
CREATE TYPE account_state AS ENUM ('active', 'pending', 'banned', 'deactivated');
CREATE TYPE status_mode AS ENUM ('online', 'idle', 'dnd', 'invisible');
CREATE TYPE channel_kind AS ENUM ('public_text', 'private_text', 'dm', 'group_dm', 'voice_stub');
CREATE TYPE notify_level AS ENUM ('all', 'mentions', 'none');
CREATE TYPE mention_kind AS ENUM ('user', 'channel', 'here', 'role');
CREATE TYPE moderation_action_kind AS ENUM ('kick', 'ban', 'unban', 'timeout', 'untimeout');
CREATE TYPE call_kind AS ENUM ('audio', 'video');
CREATE TYPE call_status AS ENUM ('active', 'ended');

CREATE TABLE workspace_settings (
    id SMALLINT PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    name TEXT NOT NULL,
    description TEXT,
    icon_attachment_id UUID,
    registration_mode registration_mode NOT NULL DEFAULT 'invite_only',
    max_upload_bytes BIGINT NOT NULL DEFAULT 26214400 CHECK (max_upload_bytes > 0),
    global_storage_quota_bytes BIGINT CHECK (global_storage_quota_bytes IS NULL OR global_storage_quota_bytes > 0),
    retention_days INTEGER CHECK (retention_days IS NULL OR retention_days > 0),
    dm_retention_days INTEGER CHECK (dm_retention_days IS NULL OR dm_retention_days > 0),
    audit_retention_days INTEGER CHECK (audit_retention_days IS NULL OR audit_retention_days > 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE users (
    id UUID PRIMARY KEY,
    username CITEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    email CITEXT UNIQUE,
    password_hash TEXT NOT NULL,
    avatar_attachment_id UUID,
    status_mode status_mode NOT NULL DEFAULT 'online',
    custom_status TEXT,
    status_expires_at TIMESTAMPTZ,
    account_state account_state NOT NULL DEFAULT 'active',
    totp_secret_enc BYTEA,
    totp_enabled BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE user_recovery_codes (
    id UUID PRIMARY KEY,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    code_hash TEXT NOT NULL,
    used_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_user_recovery_codes_user_id ON user_recovery_codes (user_id);

CREATE TABLE devices (
    id UUID PRIMARY KEY,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    platform TEXT NOT NULL,
    last_seen_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    revoked_at TIMESTAMPTZ
);
CREATE INDEX idx_devices_user_id ON devices (user_id);

CREATE TABLE device_keys (
    device_id UUID PRIMARY KEY REFERENCES devices(id) ON DELETE CASCADE,
    identity_pubkey BYTEA NOT NULL,
    signed_prekey BYTEA NOT NULL,
    signed_prekey_sig BYTEA NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE sessions (
    id UUID PRIMARY KEY,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    device_id UUID NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    refresh_token_hash TEXT NOT NULL UNIQUE,
    token_family_id UUID NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    revoked_at TIMESTAMPTZ,
    last_ip TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_sessions_user_id ON sessions (user_id);
CREATE INDEX idx_sessions_token_family_id ON sessions (token_family_id);

CREATE TABLE roles (
    id UUID PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    color TEXT,
    position INTEGER NOT NULL DEFAULT 0,
    permissions BIGINT NOT NULL DEFAULT 0,
    is_default BOOLEAN NOT NULL DEFAULT FALSE,
    is_system BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE role_assignments (
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role_id UUID NOT NULL REFERENCES roles(id) ON DELETE CASCADE,
    PRIMARY KEY (user_id, role_id)
);
CREATE INDEX idx_role_assignments_role_id ON role_assignments (role_id);

CREATE TABLE invites (
    id UUID PRIMARY KEY,
    code TEXT NOT NULL UNIQUE,
    created_by UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    role_id UUID REFERENCES roles(id) ON DELETE SET NULL,
    max_uses INTEGER CHECK (max_uses IS NULL OR max_uses > 0),
    uses INTEGER NOT NULL DEFAULT 0 CHECK (uses >= 0),
    expires_at TIMESTAMPTZ,
    revoked_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE channel_categories (
    id UUID PRIMARY KEY,
    name TEXT NOT NULL,
    position INTEGER NOT NULL DEFAULT 0,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE channels (
    id UUID PRIMARY KEY,
    category_id UUID REFERENCES channel_categories(id) ON DELETE SET NULL,
    kind channel_kind NOT NULL,
    slug TEXT,
    name TEXT NOT NULL,
    topic TEXT,
    position INTEGER NOT NULL DEFAULT 0,
    is_encrypted_default BOOLEAN NOT NULL DEFAULT FALSE,
    storage_quota_bytes BIGINT CHECK (storage_quota_bytes IS NULL OR storage_quota_bytes > 0),
    slowmode_secs INTEGER NOT NULL DEFAULT 0 CHECK (slowmode_secs >= 0),
    dm_pair_key TEXT,
    archived_at TIMESTAMPTZ,
    created_by UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX idx_channels_dm_pair_key ON channels (dm_pair_key) WHERE dm_pair_key IS NOT NULL;
CREATE UNIQUE INDEX idx_channels_slug ON channels (slug) WHERE slug IS NOT NULL;

CREATE TABLE channel_members (
    channel_id UUID NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    joined_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    notify_level notify_level NOT NULL DEFAULT 'all',
    muted_until TIMESTAMPTZ,
    PRIMARY KEY (channel_id, user_id)
);
CREATE INDEX idx_channel_members_user_id ON channel_members (user_id);

CREATE TABLE channel_role_overrides (
    channel_id UUID NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    role_id UUID NOT NULL REFERENCES roles(id) ON DELETE CASCADE,
    allow BIGINT NOT NULL DEFAULT 0,
    deny BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (channel_id, role_id)
);

CREATE TABLE channel_member_overrides (
    channel_id UUID NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    allow BIGINT NOT NULL DEFAULT 0,
    deny BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (channel_id, user_id)
);

CREATE TABLE messages (
    id UUID PRIMARY KEY,
    channel_id UUID NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    author_id UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    thread_root_id UUID REFERENCES messages(id) ON DELETE CASCADE,
    reply_to_id UUID REFERENCES messages(id) ON DELETE SET NULL,
    encryption encryption_mode NOT NULL DEFAULT 'none',
    body TEXT,
    ciphertext BYTEA,
    encryption_meta JSONB,
    client_nonce TEXT,
    search_tsv TSVECTOR GENERATED ALWAYS AS (
        CASE
            WHEN encryption = 'none' THEN to_tsvector('simple', coalesce(body, ''))
            ELSE NULL
        END
    ) STORED,
    pinned_at TIMESTAMPTZ,
    pinned_by UUID REFERENCES users(id) ON DELETE SET NULL,
    edited_at TIMESTAMPTZ,
    deleted_at TIMESTAMPTZ,
    deleted_by UUID REFERENCES users(id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX idx_messages_client_nonce
    ON messages (channel_id, author_id, client_nonce)
    WHERE client_nonce IS NOT NULL;
CREATE INDEX idx_messages_search_tsv
    ON messages USING GIN (search_tsv)
    WHERE deleted_at IS NULL AND encryption = 'none';
CREATE INDEX idx_messages_channel_id_desc
    ON messages (channel_id, id DESC);
CREATE INDEX idx_messages_thread_root_id_asc
    ON messages (thread_root_id, id ASC);

CREATE TABLE message_edits (
    id UUID PRIMARY KEY,
    message_id UUID NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    previous_body TEXT NOT NULL,
    edited_by UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    edited_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_message_edits_message_id ON message_edits (message_id, edited_at DESC);

CREATE TABLE reactions (
    message_id UUID NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    emoji TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (message_id, user_id, emoji)
);

CREATE TABLE mentions (
    id UUID PRIMARY KEY,
    message_id UUID NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    kind mention_kind NOT NULL,
    target_id UUID
);
CREATE INDEX idx_mentions_message_id ON mentions (message_id);
CREATE INDEX idx_mentions_target_id ON mentions (target_id) WHERE target_id IS NOT NULL;

CREATE TABLE read_states (
    channel_id UUID NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    last_read_message_id UUID REFERENCES messages(id) ON DELETE SET NULL,
    mention_count INTEGER NOT NULL DEFAULT 0 CHECK (mention_count >= 0),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (channel_id, user_id)
);

CREATE TABLE thread_read_states (
    thread_root_id UUID NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    last_read_message_id UUID REFERENCES messages(id) ON DELETE SET NULL,
    mention_count INTEGER NOT NULL DEFAULT 0 CHECK (mention_count >= 0),
    muted BOOLEAN NOT NULL DEFAULT FALSE,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (thread_root_id, user_id)
);

CREATE TABLE attachments (
    id UUID PRIMARY KEY,
    channel_id UUID REFERENCES channels(id) ON DELETE CASCADE,
    message_id UUID REFERENCES messages(id) ON DELETE SET NULL,
    uploader_id UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    filename TEXT NOT NULL,
    detected_mime TEXT,
    size_bytes BIGINT NOT NULL CHECK (size_bytes >= 0),
    sha256 TEXT NOT NULL,
    encryption encryption_mode NOT NULL DEFAULT 'none',
    encryption_meta JSONB,
    storage_key TEXT NOT NULL UNIQUE,
    thumb_storage_key TEXT,
    width INTEGER,
    height INTEGER,
    is_avatar BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at TIMESTAMPTZ
);
CREATE INDEX idx_attachments_channel_id ON attachments (channel_id, created_at DESC);
CREATE INDEX idx_attachments_message_id ON attachments (message_id) WHERE message_id IS NOT NULL;

ALTER TABLE workspace_settings
    ADD CONSTRAINT fk_workspace_settings_icon_attachment
    FOREIGN KEY (icon_attachment_id) REFERENCES attachments(id) ON DELETE SET NULL;

ALTER TABLE users
    ADD CONSTRAINT fk_users_avatar_attachment
    FOREIGN KEY (avatar_attachment_id) REFERENCES attachments(id) ON DELETE SET NULL;

CREATE TABLE upload_sessions (
    id UUID PRIMARY KEY,
    uploader_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    channel_id UUID REFERENCES channels(id) ON DELETE CASCADE,
    filename TEXT NOT NULL,
    expected_size BIGINT NOT NULL CHECK (expected_size >= 0),
    expected_sha256 TEXT,
    encryption encryption_mode NOT NULL DEFAULT 'none',
    encryption_meta JSONB,
    received_bytes BIGINT NOT NULL DEFAULT 0 CHECK (received_bytes >= 0),
    chunk_dir TEXT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    completed_attachment_id UUID REFERENCES attachments(id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_upload_sessions_expires_at ON upload_sessions (expires_at);

CREATE TABLE call_rooms (
    id UUID PRIMARY KEY,
    channel_id UUID NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    kind call_kind NOT NULL,
    status call_status NOT NULL DEFAULT 'active',
    created_by UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    ended_at TIMESTAMPTZ
);
CREATE INDEX idx_call_rooms_channel_status ON call_rooms (channel_id, status);

CREATE TABLE call_participants (
    room_id UUID NOT NULL REFERENCES call_rooms(id) ON DELETE CASCADE,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    device_id UUID NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    joined_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    left_at TIMESTAMPTZ,
    muted BOOLEAN NOT NULL DEFAULT FALSE,
    deafened BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (room_id, user_id, device_id)
);

CREATE TABLE moderation_actions (
    id UUID PRIMARY KEY,
    action moderation_action_kind NOT NULL,
    target_user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    actor_id UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    reason TEXT,
    expires_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_moderation_actions_target_user ON moderation_actions (target_user_id, created_at DESC);

CREATE TABLE audit_logs (
    id UUID PRIMARY KEY,
    actor_id UUID REFERENCES users(id) ON DELETE SET NULL,
    action TEXT NOT NULL,
    target_type TEXT NOT NULL,
    target_id TEXT,
    metadata JSONB NOT NULL DEFAULT '{}'::jsonb,
    ip_addr TEXT,
    device_id UUID REFERENCES devices(id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_audit_logs_created_at ON audit_logs (created_at DESC);
CREATE INDEX idx_audit_logs_actor_created_at ON audit_logs (actor_id, created_at DESC);

CREATE TABLE event_log (
    seq BIGSERIAL PRIMARY KEY,
    channel_id UUID REFERENCES channels(id) ON DELETE CASCADE,
    scope TEXT NOT NULL CHECK (scope IN ('workspace', 'channel', 'user')),
    scope_id UUID,
    event_type TEXT NOT NULL,
    payload JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_event_log_scope_seq ON event_log (scope, scope_id, seq);
