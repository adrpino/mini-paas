use reqwest::Client;
use secrecy::SecretString;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;

use crate::error::AppError;
use crate::runtime::{
    AppRuntime, RuntimeEngine, docker::DockerRuntime, firecracker::FirecrackerRuntime,
    mock::LocalMockRuntime,
};

/// The shared state passed to all Axum routes.
pub struct AppState {
    pub http_client: Client,
    pub runtime: Arc<dyn AppRuntime>,
    pub db: PgPool,
    pub master_key: SecretString,
}

impl AppState {
    pub async fn new() -> Result<Self, AppError> {
        let master_key_str = std::env::var("PAAS_MASTER_KEY")
            .unwrap_or_else(|_| "01234567890123456789012345678901".to_string()); // Default for local dev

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
        let database_url = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
            "postgres://paas_admin:supersecretpassword@localhost:5432/paas_state".to_string()
        });

        let db = PgPoolOptions::new()
            .max_connections(10)
            .connect(&database_url)
            .await
            .map_err(|e| AppError(format!("Failed to connect to PostgreSQL: {}", e)))?;

        Ok(Self {
            http_client: Client::new(),
            runtime,
            db,
            master_key,
        })
    }

    /// Creates an AppState with an explicitly provided runtime (useful for tests and mocks).
    #[allow(dead_code)]
    pub fn new_with_runtime(
        runtime: Arc<dyn AppRuntime>,
        db: PgPool,
        master_key: SecretString,
    ) -> Self {
        Self {
            http_client: Client::new(),
            runtime,
            db,
            master_key,
        }
    }
}
