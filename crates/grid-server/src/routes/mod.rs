pub mod admin;
pub mod auth;
pub mod channels;
pub mod me;
pub mod messages;
pub mod search;
pub mod server;
pub mod uploads;
pub mod users;

use crate::AppState;
use axum::extract::DefaultBodyLimit;
use axum::routing::{delete, get, patch, post, put};
use axum::Router;

pub fn router(state: AppState) -> Router {
    let chunk_limit = usize::try_from(state.config.upload_chunk_bytes).unwrap_or(usize::MAX);
    let avatar_limit = uploads::MAX_AVATAR_BYTES;

    let api_v1 = Router::new()
        .route("/server/info", get(server::get_server_info))
        .route("/auth/register", post(auth::register))
        .route("/auth/login", post(auth::login))
        .route("/auth/totp/verify", post(auth::totp_verify))
        .route("/auth/refresh", post(auth::refresh))
        .route("/auth/logout", post(auth::logout))
        .route("/me", get(me::get_me).patch(me::update_me))
        .route("/me/sessions", get(me::list_sessions))
        .route("/me/sessions/{id}", delete(me::revoke_session))
        .route("/me/totp/setup", post(me::totp_setup))
        .route("/me/totp/enable", post(me::totp_enable))
        .route("/me/totp/disable", post(me::totp_disable))
        .route("/users", get(users::list_users))
        .route("/users/{id}", get(users::get_user))
        .route("/users/{id}/roles", patch(users::update_user_roles))
        .route("/users/{id}/kick", post(users::kick_user))
        .route(
            "/users/{id}/ban",
            post(users::ban_user).delete(users::unban_user),
        )
        .route("/users/{id}/timeout", post(users::timeout_user))
        .route(
            "/admin/workspace",
            get(admin::get_workspace).patch(admin::update_workspace),
        )
        .route(
            "/admin/roles",
            get(admin::list_roles).post(admin::create_role),
        )
        .route(
            "/admin/roles/{id}",
            patch(admin::update_role).delete(admin::delete_role),
        )
        .route(
            "/admin/invites",
            get(admin::list_invites).post(admin::create_invite),
        )
        .route("/admin/invites/{id}", delete(admin::revoke_invite))
        .route("/admin/pending-users", get(admin::list_pending_users))
        .route(
            "/admin/pending-users/{id}/approve",
            post(admin::approve_pending_user),
        )
        .route("/admin/pending-users/{id}/reject", post(admin::reject_pending_user))
        .route("/admin/audit-logs", get(admin::list_audit_logs))
        .route("/admin/storage", get(admin::get_storage_stats))
        .route(
            "/me/avatar",
            post(uploads::upload_avatar).layer(DefaultBodyLimit::max(avatar_limit)),
        )
        .route("/uploads", post(uploads::create_upload))
        .route("/uploads/{id}", get(uploads::get_upload))
        .route(
            "/uploads/{id}/chunks/{index}",
            put(uploads::put_upload_chunk).layer(DefaultBodyLimit::max(chunk_limit)),
        )
        .route("/uploads/{id}/complete", post(uploads::complete_upload))
        .route("/attachments/{id}", get(uploads::get_attachment))
        .route("/attachments/{id}/thumb", get(uploads::get_attachment_thumb))
        .route(
            "/categories",
            get(channels::list_categories).post(channels::create_category),
        )
        .route(
            "/categories/{id}",
            patch(channels::update_category).delete(channels::delete_category),
        )
        .route(
            "/channels",
            get(channels::list_channels).post(channels::create_channel),
        )
        .route(
            "/channels/{id}",
            get(channels::get_channel)
                .patch(channels::update_channel)
                .delete(channels::delete_channel),
        )
        .route("/channels/{id}/join", post(channels::join_channel))
        .route("/channels/{id}/leave", post(channels::leave_channel))
        .route(
            "/channels/{id}/members/{user_id}",
            get(channels::get_channel_member)
                .put(channels::upsert_channel_member)
                .delete(channels::remove_channel_member),
        )
        .route(
            "/channels/{id}/overrides/roles/{role_id}",
            put(channels::set_role_override),
        )
        .route(
            "/channels/{id}/overrides/users/{user_id}",
            put(channels::set_member_override),
        )
        .route("/dms", post(channels::create_dm))
        .route(
            "/channels/{id}/messages",
            get(messages::list_messages).post(messages::create_message),
        )
        .route(
            "/messages/{id}",
            get(messages::get_message)
                .patch(messages::update_message)
                .delete(messages::delete_message),
        )
        .route("/messages/{id}/edits", get(messages::list_message_edits))
        .route("/messages/{id}/thread", get(messages::get_thread))
        .route(
            "/messages/{id}/reactions/{emoji}",
            put(messages::add_reaction).delete(messages::remove_reaction),
        )
        .route("/channels/{id}/pins", get(messages::list_pins))
        .route(
            "/channels/{id}/pins/{msg_id}",
            put(messages::pin_message).delete(messages::unpin_message),
        )
        .route("/channels/{id}/read", post(messages::update_read_state))
        .route("/search/messages", get(search::search_messages))
        .route("/search/files", get(search::search_files))
        .route("/ws", get(crate::ws::ws_upgrade));

    Router::new()
        .route("/healthz", get(server::healthz))
        .route("/readyz", get(server::readyz))
        .nest("/api/v1", api_v1)
        .with_state(state)
}
