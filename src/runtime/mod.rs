pub mod docker;
pub mod firecracker;
pub mod guest;
pub mod mock;
pub mod network;

use async_trait::async_trait;
use std::net::SocketAddr;

use crate::error::AppError;
use docker::DockerRuntime;
use firecracker::FirecrackerRuntime;
use mock::LocalMockRuntime;

/// Unified runtime contract for application orchestration engines (Docker, Local Mock, Firecracker).
#[async_trait]
pub trait AppRuntime: Send + Sync {
    /// Boots an app instance from the specified image.
    /// Returns a tuple of `(instance_id, address)`, where the address is reachable from this host.
    async fn start_app(
        &self,
        image_name: &str,
        container_port: &str,
        memory_limit_mb: i64,
        env_vars: Vec<String>,
    ) -> Result<(String, SocketAddr), AppError>;

    /// Gracefully stops and removes an app instance.
    async fn stop_app(&self, instance_id: &str) -> Result<(), AppError>;

    /// Whether the instance can still serve requests. Returns true if the engine cannot tell.
    async fn is_alive(&self, _instance_id: &str) -> bool {
        true
    }

    /// The instance's recent output, or None if it is gone or the engine keeps none.
    async fn logs(&self, _instance_id: &str) -> Option<String> {
        None
    }

    /// Whether apps boot from the disk generated at deploy time instead of from the image.
    fn boots_from_disk(&self) -> bool {
        false
    }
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
    ) -> Result<(String, SocketAddr), AppError> {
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

    async fn is_alive(&self, instance_id: &str) -> bool {
        match self {
            Self::Docker(engine) => engine.is_alive(instance_id).await,
            Self::Mock(engine) => engine.is_alive(instance_id).await,
            Self::Firecracker(engine) => engine.is_alive(instance_id).await,
        }
    }

    async fn logs(&self, instance_id: &str) -> Option<String> {
        match self {
            Self::Docker(engine) => engine.logs(instance_id).await,
            Self::Mock(engine) => engine.logs(instance_id).await,
            Self::Firecracker(engine) => engine.logs(instance_id).await,
        }
    }

    fn boots_from_disk(&self) -> bool {
        match self {
            Self::Docker(engine) => engine.boots_from_disk(),
            Self::Mock(engine) => engine.boots_from_disk(),
            Self::Firecracker(engine) => engine.boots_from_disk(),
        }
    }
}
