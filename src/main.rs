use secrecy::ExposeSecret;
use std::env::var;
use std::net::{IpAddr, Ipv4Addr};
use std::process::exit;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::select;
use tokio::signal::ctrl_c;
use tokio::signal::unix::{SignalKind, signal};

use mini_paas::db::{find_admin_with_public_password, run_migrations, seed_admin};
use mini_paas::error::AppError;
use mini_paas::reaper::start_reaper;
use mini_paas::router::build_router;
use mini_paas::state::{AppState, PUBLIC_MASTER_KEY};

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

/// Pure function: Parses the `PAAS_HOST` setting. Only this computer can connect by default.
fn parse_host(value: Option<&str>) -> Result<IpAddr, AppError> {
    match value.map(str::trim) {
        None | Some("") => Ok(Ipv4Addr::LOCALHOST.into()),
        Some(host) => host
            .parse()
            .map_err(|_| AppError(format!("PAAS_HOST is not a valid IP address: {host}"))),
    }
}

/// Fails if anyone who read this project's repository could log in or decrypt the stored secrets.
async fn check_credentials_are_private(state: &AppState) -> Result<(), AppError> {
    if state.master_key.expose_secret() == PUBLIC_MASTER_KEY {
        return Err(AppError(
            "PAAS_MASTER_KEY is the public default. Generate one with: openssl rand -hex 16".into(),
        ));
    }
    match find_admin_with_public_password(&state.db).await? {
        Some(email) => Err(AppError(format!(
            "Admin {email} has a public default password. Set ADMIN_EMAIL={email} and a private ADMIN_PASSWORD"
        ))),
        None => Ok(()),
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

    let host = parse_host(var("PAAS_HOST").ok().as_deref()).expect("Invalid configuration");
    if !host.is_loopback()
        && let Err(e) = check_credentials_are_private(&state).await
    {
        eprintln!(
            "❌ Refusing to accept connections from other computers (PAAS_HOST={host}): {}",
            e.0
        );
        exit(1);
    }

    // Launch the background Garbage Collector
    start_reaper(state.db.clone(), state.runtime.clone());
    println!("🧹 Reaper initialized. Monitoring for idle containers...");

    let app = build_router(state);

    let port = parse_port(var("PAAS_PORT").ok().as_deref()).expect("Invalid configuration");
    let listener = TcpListener::bind((host, port)).await.unwrap_or_else(|e| {
        panic!("Cannot listen on port {port} ({e}). Set PAAS_PORT to use another.")
    });
    let address = listener.local_addr().expect("Listener has no address");
    println!("🎧 Listening for traffic on http://{address}");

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
    fn test_parse_host() {
        assert!(parse_host(None).unwrap().is_loopback());
        assert!(parse_host(Some("")).unwrap().is_loopback());
        assert!(!parse_host(Some("0.0.0.0")).unwrap().is_loopback());
        assert!(parse_host(Some("example.com")).is_err());
    }

    #[test]
    fn test_parse_port() {
        assert_eq!(parse_port(None).unwrap(), DEFAULT_PORT);
        assert_eq!(parse_port(Some("")).unwrap(), DEFAULT_PORT);
        assert_eq!(parse_port(Some("9090")).unwrap(), 9090);
        assert!(parse_port(Some("99999")).is_err());
        assert!(parse_port(Some("http")).is_err());
    }
}
