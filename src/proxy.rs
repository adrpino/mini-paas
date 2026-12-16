use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::Response,
};
use secrecy::ExposeSecret;
use sqlx::Row;
use std::collections::HashMap;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::spawn;

use crate::crypto::decrypt_secret;
use crate::db::get_deployment_by_id;
use crate::error::AppError;
use crate::state::{AppState, ColdStart};

/// Pure function: Extracts the clean subdomain hostname from the incoming HTTP Host header.
/// Strips optional port specifications (e.g., `"my-app.localhost:8080"` -> `"my-app.localhost"`).
pub fn extract_subdomain(host_header: Option<&str>) -> &str {
    let raw = host_header.unwrap_or("unknown").trim();
    raw.split(':').next().unwrap_or(raw)
}

/// Pure function: Builds the destination target HTTP URL for proxy forwarding.
pub fn build_target_url(host_or_ip: &str, port: u16, path_and_query: Option<&str>) -> String {
    let pq = path_and_query.unwrap_or("");
    let formatted_pq = if !pq.is_empty() && !pq.starts_with('/') {
        format!("/{}", pq)
    } else {
        pq.to_string()
    };
    format!("http://{}:{}{}", host_or_ip, port, formatted_pq)
}

/// Pings the target host and port via HTTP until it starts responding or reaches timeout.
pub async fn wait_for_http(
    client: &reqwest::Client,
    host: &str,
    port: u16,
    max_duration: Duration,
) -> Result<(), AppError> {
    let url = format!("http://{}:{}", host, port);
    let start_time = std::time::Instant::now();
    let poll_interval = Duration::from_millis(50);

    while start_time.elapsed() < max_duration {
        // Send a lightweight GET request. Any HTTP status (200, 404, etc.) indicates the server is up.
        if client.get(&url).send().await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(poll_interval).await;
    }

    Err(AppError(format!(
        "Application at {}:{} did not respond to HTTP within {:?}",
        host, port, max_duration
    )))
}

/// Helper: Fetches and decrypts environment variables for a deployment from the database.
async fn fetch_and_decrypt_env_vars(state: &AppState, deployment_id: &str) -> Vec<String> {
    let mut injected_env_vars = Vec::new();
    let encrypted_rows = sqlx::query_as::<_, (String, Vec<u8>, Vec<u8>)>(
        "SELECT key_name, encrypted_value, nonce FROM environment_variables WHERE deployment_id = $1",
    )
    .bind(deployment_id)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();

    for row in encrypted_rows {
        if let Ok(secret) = decrypt_secret(&state.master_key, &row.1, &row.2) {
            injected_env_vars.push(format!("{}={}", row.0, secret.expose_secret()));
        }
    }

    injected_env_vars
}

/// Wakes a deployment and returns its port. Concurrent calls share a single boot and its result.
/// Runs in its own task, so a client that disconnects mid-boot cannot orphan the instance.
async fn wake_deployment(state: &Arc<AppState>, deployment_id: &str) -> Result<u16, AppError> {
    let state = state.clone();
    let id = deployment_id.to_string();

    spawn(async move {
        let boot = cold_starts(&state).entry(id.clone()).or_default().clone();
        let result = boot
            .get_or_init(|| async { cold_boot_deployment(&state, &id).await.map_err(|e| e.0) })
            .await
            .clone();

        // Forget this boot, but not a newer one that may have replaced it
        let mut pending = cold_starts(&state);
        if pending.get(&id).is_some_and(|p| Arc::ptr_eq(p, &boot)) {
            pending.remove(&id);
        }
        result.map_err(AppError)
    })
    .await
    .map_err(|e| AppError(format!("Cold start task failed: {}", e)))?
}

fn cold_starts(state: &AppState) -> MutexGuard<'_, HashMap<String, ColdStart>> {
    state
        .cold_starts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Helper: Performs cold boot for an asleep or unassigned deployment.
async fn cold_boot_deployment(state: &AppState, deployment_id: &str) -> Result<u16, AppError> {
    // Another request may have finished booting it since the caller looked
    let deployment = get_deployment_by_id(&state.db, deployment_id)
        .await
        .map_err(|e| AppError(e.to_string()))?;
    if let ("RUNNING", Some(port)) = (deployment.status.as_str(), deployment.internal_port) {
        return Ok(port as u16);
    }
    let memory_limit_mb = i64::from(deployment.memory_limit_mb.unwrap_or(128));

    let injected_env_vars = fetch_and_decrypt_env_vars(state, deployment_id).await;

    // Nixpacks standard default port
    let target_internal_port = "3000/tcp";

    let (instance_id, assigned_port) = state
        .runtime
        .start_app(
            &deployment.image_name,
            target_internal_port,
            memory_limit_mb,
            injected_env_vars,
        )
        .await?;

    // Probe the newly booted application
    let ready = wait_for_http(
        &state.http_client,
        "127.0.0.1",
        assigned_port,
        Duration::from_secs(5),
    )
    .await;

    // The instance is not in the database yet, so the reaper would never find it
    if let Err(e) = ready {
        if let Err(stop_err) = state.runtime.stop_app(&instance_id).await {
            println!(
                "⚠️ [ROUTER] Failed to stop unresponsive instance {}: {}",
                instance_id, stop_err
            );
        }
        return Err(e);
    }

    // Update database state to RUNNING
    sqlx::query(
        "UPDATE deployments SET status = 'RUNNING', container_id = $1, internal_port = $2, last_accessed_at = CURRENT_TIMESTAMP WHERE id = $3",
    )
    .bind(&instance_id)
    .bind(assigned_port as i32)
    .bind(deployment_id)
    .execute(&state.db)
    .await
    .map_err(|e| AppError(format!("Failed to update deployment state: {}", e)))?;

    println!(
        "🚀 [ROUTER] Deployment {} awake with instance {} on port {}",
        deployment_id, instance_id, assigned_port
    );

    Ok(assigned_port)
}

pub async fn handle_proxy(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
) -> Result<Response<Body>, AppError> {
    let host_header = req.headers().get("Host").and_then(|h| h.to_str().ok());
    let subdomain = extract_subdomain(host_header);

    println!("➡️ [ROUTER] Incoming request for subdomain: {}", subdomain);

    // 1. LOOKUP DEPLOYMENT STATE IN POSTGRESQL
    let deployment = sqlx::query(
        "SELECT id, status, internal_port, memory_limit_mb FROM deployments WHERE subdomain = $1",
    )
    .bind(subdomain)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError(e.to_string()))?;

    // 2. ORCHESTRATE RUNTIME LIFECYCLE
    let mapped_port = if let Some(record) = deployment {
        let status: String = record.get("status");
        let internal_port: Option<i32> = record.get("internal_port");
        let record_id: String = record.get("id");
        let memory_limit_mb: i32 = record.get("memory_limit_mb");

        if status == "RUNNING" {
            if let Some(port) = internal_port {
                let port = port as u16;
                println!("⚡ [ROUTER] App is already running on port {}.", port);

                // Update timestamp asynchronously for the Reaper
                let db = state.db.clone();
                let dep_id = record_id.clone();
                tokio::spawn(async move {
                    let _ = sqlx::query(
                        "UPDATE deployments SET last_accessed_at = CURRENT_TIMESTAMP WHERE id = $1",
                    )
                    .bind(dep_id)
                    .execute(&db)
                    .await;
                });

                port
            } else {
                // RUNNING without port: trigger cold-start recovery
                println!("⚠️ [ROUTER] Status is RUNNING but no internal port found. Rebooting...");
                wake_deployment(&state, &record_id).await?
            }
        } else {
            // SLEEPING: Trigger cold-start
            println!(
                "⏳ [ROUTER] App is asleep. Cold booting instance with {}MB RAM...",
                memory_limit_mb
            );
            wake_deployment(&state, &record_id).await?
        }
    } else {
        // NOT FOUND: Return 404
        println!(
            "🌱 [ROUTER] Subdomain '{}' not found. Returning 404.",
            subdomain
        );
        return Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from(
                "404 Not Found: Subdomain not registered in PaaS",
            ))
            .unwrap());
    };

    // 3. FORWARD THE REQUEST TO THE TARGET INSTANCE
    let path_and_query = req.uri().path_and_query().map(|x| x.as_str());
    let target_url = build_target_url("127.0.0.1", mapped_port, path_and_query);

    let method = req.method().clone();
    let headers = req.headers().clone();

    let body_bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    let proxy_res = state
        .http_client
        .request(method, &target_url)
        .headers(headers)
        .body(body_bytes)
        .send()
        .await?;

    // 4. STREAM RESPONSE BACK TO CLIENT
    let mut response_builder = Response::builder().status(proxy_res.status());

    for (name, value) in proxy_res.headers() {
        response_builder = response_builder.header(name, value);
    }

    let stream = proxy_res.bytes_stream();
    let body = Body::from_stream(stream);

    Ok(response_builder.body(body).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_subdomain_variations() {
        assert_eq!(
            extract_subdomain(Some("my-app.localhost:8080")),
            "my-app.localhost"
        );
        assert_eq!(extract_subdomain(Some("api.domain.com")), "api.domain.com");
        assert_eq!(
            extract_subdomain(Some("  trimmed.app.com:443  ")),
            "trimmed.app.com"
        );
        assert_eq!(extract_subdomain(None), "unknown");
    }

    #[test]
    fn test_build_target_url_variations() {
        assert_eq!(
            build_target_url("127.0.0.1", 3000, Some("/api/users?page=1")),
            "http://127.0.0.1:3000/api/users?page=1"
        );
        assert_eq!(
            build_target_url("172.19.0.2", 8080, Some("health")),
            "http://172.19.0.2:8080/health"
        );
        assert_eq!(
            build_target_url("127.0.0.1", 4000, None),
            "http://127.0.0.1:4000"
        );
    }
}
