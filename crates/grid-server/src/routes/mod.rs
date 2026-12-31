pub mod server;

use crate::AppState;
use axum::routing::get;
use axum::Router;

pub fn router(state: AppState) -> Router {
    let api_v1 = Router::new().route("/server/info", get(server::get_server_info));

    Router::new()
        .route("/healthz", get(server::healthz))
        .route("/readyz", get(server::readyz))
        .nest("/api/v1", api_v1)
        .with_state(state)
}
