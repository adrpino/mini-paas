use axum::{
    body::Body,
    extract::{Request, State},
    response::Response,
};
use secrecy::ExposeSecret;
use sqlx::Row;
use std::sync::Arc;
use std::time::Duration;

use crate::crypto;
use crate::error::AppError;
use crate::state::AppState;

/// Pings the port via HTTP until it responds, indicating the app inside has fully booted.
async fn wait_for_http(client: &reqwest::Client, port: u16) -> Result<(), AppError> {
    let url = format!("http://127.0.0.1:{}", port);
    let mut attempts = 0;

    while attempts < 50 {
        // Max 5 seconds (50 * 100ms)
        // Send a lightweight GET request. We don't care about the status code (even 404 is fine),
        // we just care that the HTTP transport layer didn't fail.
        if client.get(&url).send().await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        attempts += 1;
    }

    Err(AppError(format!(
        "Container app at port {} did not start responding to HTTP within 5 seconds",
        port
    )))
}

pub async fn handle_proxy(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
) -> Result<Response<Body>, AppError> {
    let raw_host = req
        .headers()
        .get("Host")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("unknown");

    // Strip port if present (e.g. "my-app.localhost:8080" -> "my-app.localhost")
    let host = raw_host.split(':').next().unwrap_or(raw_host);

    println!(
        "➡️ [ROUTER] Incoming request for host: {} (Raw: {})",
        host, raw_host
    );

    // 1. LOOKUP DEPLOYMENT STATE IN POSTGRESQL (Runtime evaluation)
    let deployment = sqlx::query(
        "SELECT id, image_name, status, internal_port, memory_limit_mb FROM deployments WHERE subdomain = $1"
    )
    .bind(host)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError(e.to_string()))?;

    // 2. ORCHESTRATE LIFECYCLE
    let mapped_port = if let Some(record) = deployment {
        let status: String = record.get("status");
        let internal_port: Option<i32> = record.get("internal_port");
        let record_id: String = record.get("id");
        let image_name: String = record.get("image_name");
        let memory_limit_mb: i32 = record.get("memory_limit_mb");

        if status == "RUNNING" {
            if let Some(internal_port) = internal_port {
                let port = internal_port as u16;
                println!("⚡ [ROUTER] App is already running on port {}.", port);

                // Background timestamp update for the Reaper
                let db = state.db.clone();
                tokio::spawn(async move {
                    let _ = sqlx::query(
                        "UPDATE deployments SET last_accessed_at = CURRENT_TIMESTAMP WHERE id = $1",
                    )
                    .bind(record_id)
                    .execute(&db)
                    .await;
                });

                port
            } else {
                // Should not happen if status is RUNNING, but fallback to boot
                println!("⚠️ [ROUTER] Status is RUNNING but no internal port found. Rebooting...");

                // Fetch and decrypt secrets
                let mut injected_env_vars = Vec::new();
                let encrypted_rows = sqlx::query_as::<_, (String, Vec<u8>, Vec<u8>)>("SELECT key_name, encrypted_value, nonce FROM environment_variables WHERE deployment_id = $1")
                    .bind(&record_id)
                    .fetch_all(&state.db).await.unwrap_or_default();

                for row in encrypted_rows {
                    if let Ok(secret) = crypto::decrypt_secret(&state.master_key, &row.1, &row.2) {
                        injected_env_vars.push(format!("{}={}", row.0, secret.expose_secret()));
                    }
                }

                let target_internal_port = "3000/tcp";
                let (container_id, port) = state
                    .runtime
                    .start_app(
                        &image_name,
                        target_internal_port,
                        memory_limit_mb as i64,
                        injected_env_vars,
                    )
                    .await?;
                wait_for_http(&state.http_client, port).await?;

                sqlx::query(
                    "UPDATE deployments SET status = 'RUNNING', container_id = $1, internal_port = $2, last_accessed_at = CURRENT_TIMESTAMP WHERE id = $3"
                )
                .bind(container_id.clone())
                .bind(port as i32)
                .bind(&record_id)
                .execute(&state.db).await.map_err(|e| AppError(e.to_string()))?;

                println!(
                    "🚀 [ROUTER] Container {} awake on port {}",
                    container_id, port
                );
                port
            }
        } else {
            // SLEEPING
            println!(
                "⏳ [ROUTER] App is asleep. Booting container with {}MB RAM...",
                memory_limit_mb
            );

            // Fetch and decrypt secrets
            let mut injected_env_vars = Vec::new();
            let encrypted_rows = sqlx::query_as::<_, (String, Vec<u8>, Vec<u8>)>("SELECT key_name, encrypted_value, nonce FROM environment_variables WHERE deployment_id = $1")
                .bind(&record_id)
                .fetch_all(&state.db).await.unwrap_or_default();

            for row in encrypted_rows {
                if let Ok(secret) = crypto::decrypt_secret(&state.master_key, &row.1, &row.2) {
                    injected_env_vars.push(format!("{}={}", row.0, secret.expose_secret()));
                }
            }

            // Nixpacks defaults to port 3000 for user apps
            let target_internal_port = "3000/tcp";

            let (container_id, port) = state
                .runtime
                .start_app(
                    &image_name,
                    target_internal_port,
                    memory_limit_mb as i64,
                    injected_env_vars,
                )
                .await?;
            wait_for_http(&state.http_client, port).await?;

            sqlx::query(
                "UPDATE deployments SET status = 'RUNNING', container_id = $1, internal_port = $2, last_accessed_at = CURRENT_TIMESTAMP WHERE id = $3"
            )
            .bind(container_id.clone())
            .bind(port as i32)
            .bind(&record_id)
            .execute(&state.db).await.map_err(|e| AppError(e.to_string()))?;

            println!(
                "🚀 [ROUTER] Container {} awake on port {}",
                container_id, port
            );
            port
        }
    } else {
        // NOT FOUND: Return a 404
        println!("🌱 [ROUTER] Subdomain '{}' not found. Returning 404.", host);
        return Ok(Response::builder()
            .status(axum::http::StatusCode::NOT_FOUND)
            .body(Body::from(
                "404 Not Found: Subdomain not registered in PaaS",
            ))
            .unwrap());
    };

    // 3. FORWARD THE REQUEST
    let target_url = format!(
        "http://127.0.0.1:{}{}",
        mapped_port,
        req.uri().path_and_query().map(|x| x.as_str()).unwrap_or("")
    );

    let method = req.method().clone();
    let headers = req.headers().clone();

    // Read body (Warning: holding in memory, switch to streams for large files later)
    let body_bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    // 4. EXECUTE PROXY
    let proxy_res = state
        .http_client
        .request(method, &target_url)
        .headers(headers)
        .body(body_bytes)
        .send()
        .await?;

    // 5. STREAM RESPONSE BACK
    let mut response_builder = Response::builder().status(proxy_res.status());

    for (name, value) in proxy_res.headers() {
        response_builder = response_builder.header(name, value);
    }

    let stream = proxy_res.bytes_stream();
    let body = Body::from_stream(stream);

    Ok(response_builder.body(body).unwrap())
}
