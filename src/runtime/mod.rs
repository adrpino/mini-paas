pub mod docker;
pub mod firecracker;
pub mod mock;
pub mod network;

use async_trait::async_trait;

use crate::error::AppError;
use docker::DockerRuntime;
use firecracker::FirecrackerRuntime;
use mock::LocalMockRuntime;

/// Unified runtime contract for application orchestration engines (Docker, Local Mock, Firecracker).
#[async_trait]
pub trait AppRuntime: Send + Sync {
    /// Boots an app instance from the specified image.
    /// Returns a tuple of `(instance_id, assigned_port)`.
    async fn start_app(
        &self,
        image_name: &str,
        container_port: &str,
        memory_limit_mb: i64,
        env_vars: Vec<String>,
    ) -> Result<(String, u16), AppError>;

    /// Gracefully stops and removes an app instance.
    async fn stop_app(&self, instance_id: &str) -> Result<(), AppError>;
}

pub enum RuntimeEngine {
    Docker(DockerRuntime),
    Mock(LocalMockRuntime),
    Firecracker(FirecrackerRuntime),
}

#[async_trait]
impl AppRuntime for RuntimeEngine {
    async fn start_app(
        &self,
        image_name: &str,
        container_port: &str,
        memory_limit_mb: i64,
        env_vars: Vec<String>,
    ) -> Result<(String, u16), AppError> {
        match self {
            Self::Docker(engine) => {
                engine
                    .start_app(image_name, container_port, memory_limit_mb, env_vars)
                    .await
            }
            Self::Mock(engine) => {
                engine
                    .start_app(image_name, container_port, memory_limit_mb, env_vars)
                    .await
            }
            Self::Firecracker(engine) => {
                engine
                    .start_app(image_name, container_port, memory_limit_mb, env_vars)
                    .await
            }
        }
    }

    async fn stop_app(&self, instance_id: &str) -> Result<(), AppError> {
        match self {
            Self::Docker(engine) => engine.stop_app(instance_id).await,
            Self::Mock(engine) => engine.stop_app(instance_id).await,
            Self::Firecracker(engine) => engine.stop_app(instance_id).await,
        }
    }
}
