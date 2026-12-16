use axum::{
    body::{Body, HttpBody},
    extract::{Request, State},
    http::{StatusCode, header::UPGRADE},
    response::Response,
};
use reqwest::{Body as RequestBody, Client};
use sqlx::Row;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::{
    net::TcpStream,
    spawn,
    time::{sleep, timeout},
};

use crate::db::{get_deployment_by_id, record_visit};
use crate::error::AppError;
use crate::lifecycle::{start_instance, stop_instance};
use crate::state::{AppState, ColdStart, Instance};
use crate::tunnel::{ClientSide, open_tunnel};

const CONNECT_TIMEOUT: Duration = Duration::from_millis(100);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Pure function: Extracts the clean subdomain hostname from the incoming HTTP Host header.
/// Strips optional port specifications (e.g., `"my-app.localhost:8080"` -> `"my-app.localhost"`).
pub fn extract_subdomain(host_header: Option<&str>) -> &str {
    let raw = host_header.unwrap_or("unknown").trim();
    raw.split(':').next().unwrap_or(raw)
}

/// Pure function: Builds the destination target HTTP URL for proxy forwarding.
pub fn build_target_url(address: SocketAddr, path_and_query: Option<&str>) -> String {
    let pq = path_and_query.unwrap_or("");
    let separator = if pq.is_empty() || pq.starts_with('/') {
        ""
    } else {
        "/"
    };
    format!("http://{address}{separator}{pq}")
}

/// Polls the address via HTTP until it starts responding or reaches the timeout.
pub async fn wait_for_http(
    client: &Client,
    address: SocketAddr,
    max_duration: Duration,
) -> Result<(), AppError> {
    let url = build_target_url(address, None);
    let poll = async {
        loop {
            // A booting microVM drops packets instead of refusing them, so give up on each
            // connection quickly rather than waiting for TCP to retry. Close it before the request:
            // an app that serves one connection at a time would wait for this one forever.
            let connected = timeout(CONNECT_TIMEOUT, TcpStream::connect(address))
                .await
                .is_ok_and(|connection| connection.is_ok());
            // Any HTTP status (200, 404, etc.) indicates the server is up.
            if connected && client.get(&url).send().await.is_ok() {
                return;
            }
            sleep(POLL_INTERVAL).await;
        }
    };
    timeout(max_duration, poll).await.map_err(|_| {
        AppError(format!(
            "Application at {address} did not respond to HTTP within {max_duration:?}"
        ))
    })
}

/// Wakes a deployment and returns its instance. Concurrent calls share a single boot and its result.
/// Runs in its own task, so a client that disconnects mid-boot cannot orphan the instance.
async fn wake_deployment(state: &Arc<AppState>, deployment_id: &str) -> Result<Instance, AppError> {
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
async fn cold_boot_deployment(state: &AppState, deployment_id: &str) -> Result<Instance, AppError> {
    let _lock = state.locks.lock(deployment_id).await;
    // Another request may have finished booting it since the caller looked
    let deployment = get_deployment_by_id(&state.db, deployment_id)
        .await
        .map_err(|e| AppError(e.to_string()))?;
    if let Some(instance_id) = &deployment.container_id
        && deployment.status == "RUNNING"
    {
        if let Some(address) = &deployment.address
            && state.runtime.is_alive(instance_id).await
        {
            return Ok(Instance {
                id: instance_id.clone(),
                address: parse_address(address)?,
            });
        }
        // It crashed or lost its address: free what it still holds before replacing it
        if let Err(e) = stop_instance(state, deployment_id, instance_id).await {
            println!("⚠️ [ROUTER] Failed to clean up instance {instance_id}: {e}");
        }
    }

    let instance = start_instance(state, &deployment, &deployment.image_name)
        .await
        .map_err(|failure| failure.error)?;
    println!(
        "🚀 [ROUTER] Deployment {deployment_id} awake with instance {} on {}",
        instance.id, instance.address
    );
    Ok(instance)
}

fn parse_address(address: &str) -> Result<SocketAddr, AppError> {
    address
        .parse()
        .map_err(|_| AppError(format!("Invalid instance address in database: {address}")))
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
        "SELECT id, status, container_id, address, memory_limit_mb FROM deployments WHERE subdomain = $1",
    )
    .bind(subdomain)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError(e.to_string()))?;

    // 2. ORCHESTRATE RUNTIME LIFECYCLE
    let (record_id, instance) = if let Some(record) = deployment {
        let status: String = record.get("status");
        let address: Option<String> = record.get("address");
        let record_id: String = record.get("id");
        let memory_limit_mb: i32 = record.get("memory_limit_mb");

        let instance = if status == "RUNNING" {
            let instance_id: Option<String> = record.get("container_id");
            let alive = match &instance_id {
                Some(id) => state.runtime.is_alive(id).await,
                None => false,
            };
            if let (Some(id), Some(address), true) = (instance_id, address, alive) {
                println!("⚡ [ROUTER] App is already running on {}.", address);

                // Update timestamp asynchronously for the Reaper
                let db = state.db.clone();
                let dep_id = record_id.clone();
                spawn(async move {
                    let _ = record_visit(&db, &dep_id).await;
                });

                Instance {
                    id,
                    address: parse_address(&address)?,
                }
            } else {
                // The app exited, or the server restarted: trigger cold-start recovery
                println!(
                    "⚠️ [ROUTER] App is marked as running but its instance is gone. Rebooting..."
                );
                wake_deployment(&state, &record_id).await?
            }
        } else {
            // SLEEPING: Trigger cold-start
            println!(
                "⏳ [ROUTER] App is asleep. Cold booting instance with {}MB RAM...",
                memory_limit_mb
            );
            wake_deployment(&state, &record_id).await?
        };
        (record_id, instance)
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
    let target_url = build_target_url(instance.address, path_and_query);

    let method = req.method().clone();
    let headers = req.headers().clone();

    // Subscribed first, so stopping the app is noticed from here on
    let wants_tunnel = headers.contains_key(UPGRADE);
    let stopped = wants_tunnel.then(|| state.stopped.subscribe());
    let (parts, body) = req.into_parts();

    // Passed on as it arrives: an upload held in memory could exhaust it
    let mut proxy_req = state
        .http_client
        .request(method, &target_url)
        .headers(headers);
    if !body.is_end_stream() {
        proxy_req = proxy_req.body(RequestBody::wrap_stream(body.into_data_stream()));
    }
    let proxy_res = proxy_req.send().await?;

    // 4. STREAM RESPONSE BACK TO CLIENT
    let mut response_builder = Response::builder().status(proxy_res.status());

    for (name, value) in proxy_res.headers() {
        response_builder = response_builder.header(name, value);
    }

    // WebSockets and the like: the connection now belongs to the visitor and the app
    if let Some(stopped) = stopped
        && proxy_res.status() == StatusCode::SWITCHING_PROTOCOLS
    {
        let client = ClientSide::new(parts.extensions);
        open_tunnel(state, record_id, instance, client, proxy_res, stopped);
        return Ok(response_builder.body(Body::empty()).unwrap());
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
        let address = "10.231.0.2:3000".parse().unwrap();
        for (path, expected) in [
            (Some("/api?page=1"), "http://10.231.0.2:3000/api?page=1"),
            (Some("health"), "http://10.231.0.2:3000/health"),
            (None, "http://10.231.0.2:3000"),
        ] {
            assert_eq!(build_target_url(address, path), expected);
        }
    }
}
