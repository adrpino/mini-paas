use axum::{
    Router,
    extract::DefaultBodyLimit,
    response::Redirect,
    routing::{any, get, post},
};
use std::sync::Arc;
use time::Duration;
use tower_sessions::{Expiry, SessionManagerLayer};
use tower_sessions_sqlx_store::PostgresStore;

use crate::api::{
    change_settings_handler, create_app_handler, deploy_handler, env_sync_handler,
    show_settings_handler,
};
use crate::panel;
use crate::proxy::handle_proxy;
use crate::state::AppState;

/// 50MB hard limit for uploads (defense against fat payloads).
const MAX_UPLOAD_BYTES: usize = 50 * 1024 * 1024;

/// Builds the complete application router: dashboard, management API, and reverse proxy.
/// Used by both the server binary and the integration tests so they always serve the same routes.
pub fn build_router(state: Arc<AppState>) -> Router {
    let session_layer = SessionManagerLayer::new(PostgresStore::new(state.db.clone()))
        .with_secure(false) // Set to true if using HTTPS in prod
        .with_expiry(Expiry::OnInactivity(Duration::days(1)));

    let api_routes = Router::new()
        .route("/apps/{subdomain}", post(create_app_handler))
        .route("/deploy/{subdomain}", post(deploy_handler))
        .route("/env/{subdomain}", post(env_sync_handler))
        .route(
            "/settings/{subdomain}",
            get(show_settings_handler).post(change_settings_handler),
        )
        .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES));

    Router::new()
        // Map exact trailing slash to non-trailing slash seamlessly
        .route("/panel/", get(|| async { Redirect::permanent("/panel") }))
        .nest("/panel", panel::routes())
        .layer(session_layer) // Apply sessions to the panel only
        .nest("/api", api_routes)
        // Catch all other traffic and forward to the proxy
        .fallback(any(handle_proxy))
        .with_state(state)
}
