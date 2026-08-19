mod api;
mod archive;
mod build;
mod crypto;
mod db;
mod error;
mod panel;
mod proxy;
mod reaper;
mod runtime;
mod state;
mod transmogrifier;

use axum::{
    Router,
    extract::DefaultBodyLimit,
    routing::{any, post},
};
use std::sync::Arc;
use tower_sessions::{Expiry, SessionManagerLayer};
use tower_sessions_sqlx_store::PostgresStore;

use crate::api::{create_app_handler, deploy_handler, env_sync_handler};
use crate::db::{run_migrations, seed_admin};
use crate::proxy::handle_proxy;
use crate::reaper::start_reaper;
use crate::state::AppState;

#[tokio::main]
async fn main() {
    // Attempt to load .env for local dev
    let _ = dotenvy::dotenv();

    println!("🟢 Starting Mini-PaaS Router...");

    // Initialize shared state
    let state = Arc::new(
        AppState::new()
            .await
            .expect("Failed to initialize AppState. Is Docker/Postgres running?"),
    );

    // Run database migrations automatically at startup
    run_migrations(&state.db)
        .await
        .expect("Failed to run migrations at startup");

    // Seed admin user
    seed_admin(&state.db)
        .await
        .expect("Failed to seed admin user");

    // Launch the background Garbage Collector
    start_reaper(state.db.clone(), state.runtime.clone());
    println!("🧹 Reaper initialized. Monitoring for idle containers...");

    // Configure Session Store for the Panel
    let session_store = PostgresStore::new(state.db.clone());
    let session_layer = SessionManagerLayer::new(session_store)
        .with_secure(false) // Set to true if using HTTPS in prod
        .with_expiry(Expiry::OnInactivity(time::Duration::days(1)));

    // Define the Management API routes
    let api_routes = Router::new()
        .route("/apps/{subdomain}", post(create_app_handler))
        .route("/deploy/{subdomain}", post(deploy_handler))
        .route("/env/{subdomain}", post(env_sync_handler))
        // 50MB hard limit for zip uploads (Defense against fat payloads)
        .layer(DefaultBodyLimit::max(50 * 1024 * 1024));

    // Build our main router
    let app = Router::new()
        // Map exact trailing slash to non-trailing slash seamlessly
        .route(
            "/panel/",
            axum::routing::get(|| async { axum::response::Redirect::permanent("/panel") }),
        )
        .nest("/panel", panel::routes())
        .layer(session_layer) // Apply sessions to the panel
        // Mount the API routes
        .nest("/api", api_routes)
        // Catch all other traffic and forward to the proxy
        .fallback(any(handle_proxy))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await.unwrap();
    println!("🎧 Listening for traffic on http://0.0.0.0:8080");

    axum::serve(listener, app).await.unwrap();
}
