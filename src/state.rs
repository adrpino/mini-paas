use reqwest::{Client, redirect::Policy};
use secrecy::SecretString;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{OnceCell, broadcast};

use crate::error::AppError;
use crate::lifecycle::AppLocks;
use crate::runtime::{
    AppRuntime, RuntimeEngine, docker::DockerRuntime, firecracker::FirecrackerRuntime,
    mock::LocalMockRuntime,
};

/// Returns `DATABASE_URL`, defaulting to the docker-compose database on `PAAS_DB_PORT` (5432).
pub fn database_url() -> String {
    std::env::var("DATABASE_URL").unwrap_or_else(|_| {
        let port = std::env::var("PAAS_DB_PORT").unwrap_or_else(|_| "5432".to_string());
        format!("postgres://paas_admin:supersecretpassword@localhost:{port}/paas_state")
    })
}

/// A started app.
#[derive(Clone, Debug)]
pub struct Instance {
    pub id: String,
    pub address: SocketAddr,
}

/// Outcome of a cold start, shared by every request that waits for it: the instance or an error message.
pub type ColdStart = Arc<OnceCell<Result<Instance, String>>>;

/// Development default. It is in the public repository, so it protects nothing.
pub const PUBLIC_MASTER_KEY: &str = "01234567890123456789012345678901";

/// The shared state passed to all Axum routes.
pub struct AppState {
    pub http_client: Client,
    pub runtime: Arc<dyn AppRuntime>,
    pub db: PgPool,
    pub master_key: SecretString,
    /// Cold starts in progress, by deployment ID.
    pub cold_starts: Mutex<HashMap<String, ColdStart>>,
    pub locks: AppLocks,
    /// Held during a whole deploy, so those of one app run one after the other. Unlike `locks`, it
    /// does not keep visitors waiting for the build.
    pub deploys: AppLocks,
    /// Announces the IDs of stopped instances, so their open connections can be closed.
    pub stopped: broadcast::Sender<String>,
}

impl AppState {
    pub async fn new() -> Result<Self, AppError> {
        let master_key_str =
            std::env::var("PAAS_MASTER_KEY").unwrap_or_else(|_| PUBLIC_MASTER_KEY.to_string());

        if master_key_str.len() != 32 {
            return Err(AppError("PAAS_MASTER_KEY must be exactly 32 bytes".into()));
        }

        let master_key = SecretString::from(master_key_str);

        // 1. Initialize the Runtime Engine based on PAAS_RUNTIME env var (defaults to docker)
        let runtime_mode = std::env::var("PAAS_RUNTIME").unwrap_or_else(|_| "docker".to_string());
        let runtime: Arc<dyn AppRuntime> = match runtime_mode.to_lowercase().as_str() {
            "mock" => Arc::new(RuntimeEngine::Mock(LocalMockRuntime::new())),
            "firecracker" => {
                let fc_engine = FirecrackerRuntime::new()?;
                Arc::new(RuntimeEngine::Firecracker(fc_engine))
            }
            _ => {
                let docker_engine = DockerRuntime::new()?;
                Arc::new(RuntimeEngine::Docker(docker_engine))
            }
        };

        // 2. Connect to PostgreSQL
        let database_url = database_url();

        let db = PgPoolOptions::new()
            .max_connections(10)
            .connect(&database_url)
            .await
            .map_err(|e| AppError(format!("Failed to connect to PostgreSQL: {}", e)))?;

        Ok(Self::new_with_runtime(runtime, db, master_key))
    }

    /// Creates an AppState with an explicitly provided runtime (useful for tests and mocks).
    pub fn new_with_runtime(
        runtime: Arc<dyn AppRuntime>,
        db: PgPool,
        master_key: SecretString,
    ) -> Self {
        Self {
            http_client: Client::builder()
                // Instances are on this host; a longer wait means the microVM is gone
                .connect_timeout(Duration::from_secs(2))
                // Redirects are for the visitor; following one could expose services on this host
                .redirect(Policy::none())
                .build()
                .expect("Failed to create HTTP client"),
            runtime,
            db,
            master_key,
            cold_starts: Mutex::default(),
            locks: AppLocks::default(),
            deploys: AppLocks::default(),
            stopped: broadcast::Sender::new(64),
        }
    }
}
