//! Grid v3 backend server library.

pub mod admin;
pub mod auth;
pub mod bootstrap;
pub mod config;
pub mod db;
pub mod error;
pub mod routes;
pub mod services;

use axum::Router;
use sqlx::PgPool;

pub use bootstrap::{bootstrap_workspace, BootstrapAdmin, BootstrapError, BootstrapOutcome};
pub use config::{Config, ConfigError};
pub use db::connect_and_migrate;
pub use error::ServerError;
pub use grid_proto;
pub use services::events::EventHub;

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub config: Config,
    pub event_hub: EventHub,
}

impl AppState {
    pub fn new(pool: PgPool, config: Config) -> Self {
        Self {
            pool,
            config,
            event_hub: EventHub::new(),
        }
    }
}

pub fn build_router(state: AppState) -> Router {
    routes::router(state)
}
