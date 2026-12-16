use async_trait::async_trait;
use bollard::{
    API_DEFAULT_VERSION, Docker,
    errors::Error as DockerError,
    models::{ContainerCreateBody, HostConfig, HostConfigLogConfig, PortBinding},
    query_parameters::{
        CreateContainerOptions, InspectContainerOptions, RemoveContainerOptions,
        StartContainerOptions, StopContainerOptions,
    },
};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use tokio::process::Command;

use super::AppRuntime;
use crate::error::AppError;
use crate::logs::clean_log;

/// Pure function: Whether Docker answered that the container does not exist.
fn is_not_found(error: &DockerError) -> bool {
    matches!(
        error,
        DockerError::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

pub struct DockerRuntime {
    client: Docker,
}

impl DockerRuntime {
    pub fn new() -> Result<Self, AppError> {
        // 1. Connect to Docker (Handles both native and Rancher sockets)
        let client = Docker::connect_with_local_defaults()
            .or_else(|_| {
                let home_dir = std::env::var("HOME").unwrap_or_else(|_| String::from(""));
                let rancher_path = format!("{}/.rd/docker.sock", home_dir);

                if Path::new(&rancher_path).exists() {
                    println!(
                        "🔧 [DOCKER] Detected Rancher Desktop. Connecting via {}",
                        rancher_path
                    );
                    Docker::connect_with_socket(&rancher_path, 120, API_DEFAULT_VERSION)
                } else {
                    Docker::connect_with_local_defaults()
                }
            })
            .map_err(|e| AppError(format!("Failed to connect to Docker daemon: {}", e)))?;

        Ok(Self { client })
    }

    /// Starts a created container and returns the host address of the given container port.
    async fn start_container(
        &self,
        container_id: &str,
        container_port: &str,
    ) -> Result<SocketAddr, AppError> {
        self.client
            .start_container(container_id, None::<StartContainerOptions>)
            .await?;

        // Find out WHICH port Docker actually assigned
        let inspect_res = self
            .client
            .inspect_container(container_id, None::<InspectContainerOptions>)
            .await?;

        let assigned_port = inspect_res
            .network_settings
            .and_then(|ns| ns.ports)
            .and_then(|ports| ports.get(container_port).cloned())
            .and_then(|bindings| bindings)
            .and_then(|bindings| bindings.first().cloned())
            .and_then(|binding| binding.host_port.clone())
            .and_then(|port_str| port_str.parse::<u16>().ok())
            .ok_or_else(|| AppError("Failed to extract mapped port from Docker".into()))?;

        Ok((Ipv4Addr::LOCALHOST, assigned_port).into())
    }
}

#[async_trait]
impl AppRuntime for DockerRuntime {
    /// Boots a Docker container from the specified image with strict sandboxing.
    /// Returns (container_id, host_address).
    async fn start_app(
        &self,
        image_name: &str,
        container_port: &str,
        memory_limit_mb: i64,
        env_vars: Vec<String>,
    ) -> Result<(String, SocketAddr), AppError> {
        let memory_bytes = memory_limit_mb * 1024 * 1024;

        // 1. Tell Docker to assign a random host port to our container port
        let mut port_bindings = HashMap::new();
        port_bindings.insert(
            String::from(container_port),
            Some(vec![PortBinding {
                host_ip: Some(String::from("127.0.0.1")),
                host_port: Some(String::from("0")), // "0" means Docker picks a random free port
            }]),
        );

        let host_config = HostConfig {
            // Resource Limits
            memory: Some(memory_bytes),
            memory_swap: Some(memory_bytes), // Disable swap (equals memory limit)
            pids_limit: Some(64),            // Stops Fork Bombs

            // Privilege Restrictions (The "Shady Binary" Defense)
            security_opt: Some(vec!["no-new-privileges=true".to_string()]),
            cap_drop: Some(vec!["ALL".to_string()]),

            port_bindings: Some(port_bindings),

            // By default Docker keeps everything an app prints, without limit
            log_config: Some(HostConfigLogConfig {
                typ: Some("json-file".to_string()),
                config: Some(HashMap::from([
                    ("max-size".to_string(), "10m".to_string()),
                    ("max-file".to_string(), "1".to_string()),
                ])),
            }),
            ..Default::default()
        };

        let config = ContainerCreateBody {
            image: Some(image_name.to_string()),
            host_config: Some(host_config),
            exposed_ports: Some(vec![container_port.to_string()]),
            env: Some(env_vars),
            ..Default::default()
        };

        // 2. Create the container
        let create_res = self
            .client
            .create_container(None::<CreateContainerOptions>, config)
            .await?;

        let container_id = create_res.id;

        // 3. Start it. A container that fails to start still exists, so remove it.
        match self.start_container(&container_id, container_port).await {
            Ok(address) => Ok((container_id, address)),
            Err(e) => {
                let _ = self.stop_app(&container_id).await;
                Err(e)
            }
        }
    }

    /// Gracefully stops and forcefully removes a container.
    async fn stop_app(&self, container_id: &str) -> Result<(), AppError> {
        // 1. Give the container 2 seconds to shut down gracefully
        let stop_options = StopContainerOptions {
            t: Some(2),
            signal: None,
        };

        if let Err(e) = self
            .client
            .stop_container(container_id, Some(stop_options))
            .await
            && !is_not_found(&e)
        {
            println!("⚠️ Warning stopping container {}: {}", container_id, e);
        }

        // 2. Remove it permanently to save SSD space
        let rm_options = RemoveContainerOptions {
            force: true, // Force remove even if it didn't stop cleanly
            ..Default::default()
        };

        match self
            .client
            .remove_container(container_id, Some(rm_options))
            .await
        {
            Err(e) if !is_not_found(&e) => Err(e.into()),
            _ => Ok(()),
        }
    }

    async fn is_alive(&self, container_id: &str) -> bool {
        match self
            .client
            .inspect_container(container_id, None::<InspectContainerOptions>)
            .await
        {
            Ok(container) => container.state.and_then(|s| s.running).unwrap_or(false),
            Err(e) => !is_not_found(&e),
        }
    }

    async fn logs(&self, container_id: &str) -> Option<String> {
        // Through a shell, which merges both outputs in the order they were written
        let output = Command::new("sh")
            .args(["-c", "exec docker logs --tail 1000 \"$1\" 2>&1", "sh"])
            .arg(container_id)
            .output()
            .await
            .ok()?;
        output.status.success().then(|| clean_log(&output.stdout))
    }
}
