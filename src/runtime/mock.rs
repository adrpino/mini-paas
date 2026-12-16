use async_trait::async_trait;
use axum::{Router, routing::any};
use std::{collections::HashMap, net::SocketAddr, sync::Arc};
use tokio::{
    net::TcpListener,
    sync::{Mutex, oneshot},
};
use uuid::Uuid;

use super::AppRuntime;
use crate::error::AppError;

#[derive(Debug)]
struct RunningMockInstance {
    shutdown_tx: Option<oneshot::Sender<()>>,
}

/// A lightweight, in-process mock runtime for local development and testing on macOS/Linux.
/// Binds real local TCP ports and responds to HTTP requests without requiring Docker or Linux KVM.
#[derive(Clone, Default)]
pub struct LocalMockRuntime {
    instances: Arc<Mutex<HashMap<String, RunningMockInstance>>>,
    custom_response_body: Option<String>,
}

impl LocalMockRuntime {
    /// Creates a new LocalMockRuntime with default JSON response.
    pub fn new() -> Self {
        Self {
            instances: Arc::new(Mutex::new(HashMap::new())),
            custom_response_body: None,
        }
    }

    /// Creates a LocalMockRuntime with a customized response body.
    #[allow(dead_code)]
    pub fn with_response(body: impl Into<String>) -> Self {
        Self {
            instances: Arc::new(Mutex::new(HashMap::new())),
            custom_response_body: Some(body.into()),
        }
    }

    /// Returns the number of currently active mock instances.
    #[allow(dead_code)]
    pub async fn active_instances_count(&self) -> usize {
        let guard = self.instances.lock().await;
        guard.len()
    }

    /// Checks if a specific mock instance is currently running.
    #[allow(dead_code)]
    pub async fn is_running(&self, instance_id: &str) -> bool {
        let guard = self.instances.lock().await;
        guard.contains_key(instance_id)
    }
}

#[async_trait]
impl AppRuntime for LocalMockRuntime {
    async fn start_app(
        &self,
        image_name: &str,
        _container_port: &str,
        _memory_limit_mb: i64,
        _env_vars: Vec<String>,
    ) -> Result<(String, SocketAddr), AppError> {
        let instance_id = format!("mock-{}", Uuid::new_v4());

        // Bind to a free local port
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| AppError(format!("Failed to bind mock TCP port: {}", e)))?;

        let address = listener
            .local_addr()
            .map_err(|e| AppError(format!("Failed to get local address: {}", e)))?;

        let response_body = self.custom_response_body.clone().unwrap_or_else(|| {
            format!(
                r#"{{"status":"ok","mock_instance":"{}","image":"{}"}}"#,
                instance_id, image_name
            )
        });

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        // Build a lightweight router for the mock instance
        let app = Router::new().fallback(any(move || {
            let body = response_body.clone();
            async move { body }
        }));

        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });

        let mut guard = self.instances.lock().await;
        guard.insert(
            instance_id.clone(),
            RunningMockInstance {
                shutdown_tx: Some(shutdown_tx),
            },
        );

        println!(
            "🧪 [MOCK RUNTIME] Started mock instance {} on {}",
            instance_id, address
        );

        Ok((instance_id, address))
    }

    async fn stop_app(&self, instance_id: &str) -> Result<(), AppError> {
        let mut guard = self.instances.lock().await;
        if let Some(mut instance) = guard.remove(instance_id) {
            if let Some(tx) = instance.shutdown_tx.take() {
                let _ = tx.send(());
            }
            println!("🧪 [MOCK RUNTIME] Stopped mock instance {}", instance_id);
        }
        Ok(())
    }

    async fn is_alive(&self, instance_id: &str) -> bool {
        self.is_running(instance_id).await
    }

    async fn logs(&self, instance_id: &str) -> Option<String> {
        self.is_running(instance_id)
            .await
            .then(|| format!("Output of <{instance_id}>\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::Client;

    #[tokio::test]
    async fn test_mock_multiple_concurrent_instances() {
        let runtime = LocalMockRuntime::new();
        let client = Client::new();

        let (id1, address1) = runtime
            .start_app("img1", "3000", 128, vec![])
            .await
            .unwrap();
        let (id2, address2) = runtime
            .start_app("img2", "3000", 128, vec![])
            .await
            .unwrap();

        assert_ne!(
            address1, address2,
            "Different instances must receive distinct addresses"
        );
        assert_eq!(runtime.active_instances_count().await, 2);

        let res1 = client
            .get(format!("http://{}", address1))
            .send()
            .await
            .unwrap();
        let res2 = client
            .get(format!("http://{}", address2))
            .send()
            .await
            .unwrap();

        assert_eq!(res1.status(), reqwest::StatusCode::OK);
        assert_eq!(res2.status(), reqwest::StatusCode::OK);

        runtime.stop_app(&id1).await.unwrap();
        assert_eq!(runtime.active_instances_count().await, 1);
        assert!(!runtime.is_running(&id1).await);
        assert!(runtime.is_running(&id2).await);

        runtime.stop_app(&id2).await.unwrap();
        assert_eq!(runtime.active_instances_count().await, 0);
    }

    #[tokio::test]
    async fn test_mock_stop_unknown_instance_is_ok() {
        let runtime = LocalMockRuntime::new();
        let res = runtime.stop_app("non_existent_id").await;
        assert!(
            res.is_ok(),
            "Stopping an unknown instance should return Ok(()) gracefully"
        );
    }

    #[tokio::test]
    async fn test_mock_custom_html_response() {
        let html = "<h1>Welcome to Mocked Microservice</h1>";
        let runtime = LocalMockRuntime::with_response(html);
        let client = Client::new();

        let (id, address) = runtime
            .start_app("web-app", "80", 64, vec![])
            .await
            .unwrap();
        let res = client
            .get(format!("http://{}", address))
            .send()
            .await
            .unwrap();

        assert_eq!(res.text().await.unwrap(), html);
        runtime.stop_app(&id).await.unwrap();
    }
}
