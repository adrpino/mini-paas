use std::env::var;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::select;
use tokio::signal::ctrl_c;
use tokio::signal::unix::{SignalKind, signal};

use mini_paas::db::{run_migrations, seed_admin};
use mini_paas::error::AppError;
use mini_paas::reaper::start_reaper;
use mini_paas::router::build_router;
use mini_paas::state::AppState;

const DEFAULT_PORT: u16 = 8080;

/// Pure function: Parses the `PAAS_PORT` setting, falling back to the default when it is unset.
fn parse_port(value: Option<&str>) -> Result<u16, AppError> {
    match value.map(str::trim) {
        None | Some("") => Ok(DEFAULT_PORT),
        Some(port) => port
            .parse()
            .map_err(|_| AppError(format!("PAAS_PORT is not a valid port: {port}"))),
    }
}

async fn shutdown_signal() {
    let mut terminate = signal(SignalKind::terminate()).expect("Failed to listen for SIGTERM");
    select! {
        _ = ctrl_c() => {}
        _ = terminate.recv() => {}
    }
}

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

    let app = build_router(state);

    let port = parse_port(var("PAAS_PORT").ok().as_deref()).expect("Invalid configuration");
    let listener = TcpListener::bind(("0.0.0.0", port))
        .await
        .unwrap_or_else(|e| {
            panic!("Cannot listen on port {port} ({e}). Set PAAS_PORT to use another.")
        });
    println!("🎧 Listening for traffic on http://0.0.0.0:{port}");

    // Returning from main, unlike being killed by the signal, stops the microVMs as well
    select! {
        result = axum::serve(listener, app) => result.unwrap(),
        () = shutdown_signal() => println!("👋 Shutting down"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_port() {
        assert_eq!(parse_port(None).unwrap(), DEFAULT_PORT);
        assert_eq!(parse_port(Some("")).unwrap(), DEFAULT_PORT);
        assert_eq!(parse_port(Some("9090")).unwrap(), 9090);
        assert!(parse_port(Some("99999")).is_err());
        assert!(parse_port(Some("http")).is_err());
    }
}
