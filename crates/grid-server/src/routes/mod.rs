pub mod admin;
pub mod auth;
pub mod me;
pub mod server;
pub mod users;

use crate::AppState;
use axum::routing::{delete, get, patch, post};
use axum::Router;

pub fn router(state: AppState) -> Router {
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
        .route(
            "/admin/pending-users/{id}/reject",
            post(admin::reject_pending_user),
        )
        .route("/admin/audit-logs", get(admin::list_audit_logs));

    Router::new()
        .route("/healthz", get(server::healthz))
        .route("/readyz", get(server::readyz))
        .nest("/api/v1", api_v1)
        .with_state(state)
}
