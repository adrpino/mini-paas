use axum::Router;
use mini_paas::{
    db::run_migrations,
    proxy::{build_target_url, extract_subdomain, handle_proxy, wait_for_http},
    reaper::reap_idle_deployments,
    runtime::{AppRuntime, mock::LocalMockRuntime},
    state::AppState,
};
use reqwest::Client;
use secrecy::SecretString;
use sqlx::{PgPool, Row};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use uuid::Uuid;

async fn setup_db() -> PgPool {
    let database_url = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
        "postgres://paas_admin:supersecretpassword@localhost:5432/paas_state".to_string()
    });

    let db = PgPool::connect(&database_url)
        .await
        .expect("Failed to connect to PostgreSQL for proxy test");

    run_migrations(&db)
        .await
        .expect("Failed to run migrations for proxy test");

    db
}

#[test]
fn test_pure_extract_subdomain() {
    assert_eq!(
        extract_subdomain(Some("myapp.localhost:8080")),
        "myapp.localhost"
    );
    assert_eq!(
        extract_subdomain(Some("myapp.localhost")),
        "myapp.localhost"
    );
    assert_eq!(extract_subdomain(None), "unknown");
}

#[test]
fn test_pure_build_target_url() {
    assert_eq!(
        build_target_url("127.0.0.1", 3000, Some("/test")),
        "http://127.0.0.1:3000/test"
    );
    assert_eq!(
        build_target_url("172.19.0.2", 8080, None),
        "http://172.19.0.2:8080"
    );
}

#[tokio::test]
async fn test_wait_for_http_timeout_on_closed_port() {
    let client = Client::new();
    let res = wait_for_http(&client, "127.0.0.1", 59999, Duration::from_millis(200)).await;
    assert!(res.is_err(), "wait_for_http must time out on closed port");
}

#[tokio::test]
async fn test_proxy_cold_start_reap_and_rewake_cycle() {
    let db = setup_db().await;
    let mock_body = "Dynamic Microservice Payload";
    let mock_runtime = Arc::new(LocalMockRuntime::with_response(mock_body));
    let master_key = SecretString::from("01234567890123456789012345678901".to_string());

    let state = Arc::new(AppState::new_with_runtime(
        mock_runtime.clone(),
        db.clone(),
        master_key,
    ));

    // 1. Spin up the Axum Router
    let app = Router::new()
        .fallback(axum::routing::any(handle_proxy))
        .with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = listener.local_addr().unwrap().port();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = Client::new();
    let proxy_url = format!("http://127.0.0.1:{}", proxy_port);
    let subdomain = "cycle-app.localhost";
    let deploy_id = Uuid::new_v4().to_string();

    // 2. Insert initial SLEEPING deployment
    sqlx::query(
        "INSERT INTO deployments (id, subdomain, image_name, status, memory_limit_mb, scale_to_zero) VALUES ($1, $2, 'test-image:v1', 'SLEEPING', 128, TRUE) ON CONFLICT (subdomain) DO UPDATE SET status = 'SLEEPING', container_id = NULL, internal_port = NULL, scale_to_zero = TRUE",
    )
    .bind(&deploy_id)
    .bind(subdomain)
    .execute(&db)
    .await
    .expect("Failed to insert deployment record");

    // 3. First request -> Triggers Cold Start
    let res1 = client
        .get(&proxy_url)
        .header("Host", subdomain)
        .send()
        .await
        .expect("Failed first request");

    assert_eq!(res1.status(), reqwest::StatusCode::OK);
    assert_eq!(res1.text().await.unwrap(), mock_body);
    assert_eq!(mock_runtime.active_instances_count().await, 1);

    // Verify DB is RUNNING
    let row_running =
        sqlx::query("SELECT status, internal_port FROM deployments WHERE subdomain = $1")
            .bind(subdomain)
            .fetch_one(&db)
            .await
            .unwrap();
    let status_1: String = row_running.get("status");
    assert_eq!(status_1, "RUNNING");

    // 4. Second request -> Warm hit
    let res2 = client
        .get(&proxy_url)
        .header("Host", subdomain)
        .send()
        .await
        .expect("Failed second request");

    assert_eq!(res2.status(), reqwest::StatusCode::OK);

    // 5. Trigger Reaper Sweep with 0 minutes idle timeout (immediate reap)
    // First artificially set last_accessed_at into the past
    sqlx::query("UPDATE deployments SET last_accessed_at = NOW() - INTERVAL '10 minutes' WHERE subdomain = $1")
        .bind(subdomain)
        .execute(&db)
        .await
        .unwrap();

    let reaped = reap_idle_deployments(&db, mock_runtime.as_ref(), 5)
        .await
        .expect("Failed reap sweep");

    assert_eq!(reaped, 1, "Expected exactly 1 deployment to be reaped");
    assert_eq!(mock_runtime.active_instances_count().await, 0);

    // Verify DB transitioned back to SLEEPING
    let row_sleeping =
        sqlx::query("SELECT status, internal_port FROM deployments WHERE subdomain = $1")
            .bind(subdomain)
            .fetch_one(&db)
            .await
            .unwrap();
    let status_2: String = row_sleeping.get("status");
    let port_2: Option<i32> = row_sleeping.get("internal_port");
    assert_eq!(status_2, "SLEEPING");
    assert!(port_2.is_none());

    // 6. Third request -> Re-wakes from sleep seamlessly
    let res3 = client
        .get(&proxy_url)
        .header("Host", subdomain)
        .send()
        .await
        .expect("Failed third re-wake request");

    assert_eq!(res3.status(), reqwest::StatusCode::OK);
    assert_eq!(res3.text().await.unwrap(), mock_body);
    assert_eq!(mock_runtime.active_instances_count().await, 1);

    // 7. Cleanup
    let _ = sqlx::query("DELETE FROM deployments WHERE subdomain = $1")
        .bind(subdomain)
        .execute(&db)
        .await;
}

#[tokio::test]
async fn test_proxy_404_for_unregistered_domain() {
    let db = setup_db().await;
    let mock_runtime = Arc::new(LocalMockRuntime::new());
    let master_key = SecretString::from("01234567890123456789012345678901".to_string());

    let state = Arc::new(AppState::new_with_runtime(mock_runtime, db, master_key));

    let app = Router::new()
        .fallback(axum::routing::any(handle_proxy))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = listener.local_addr().unwrap().port();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = Client::new();
    let res = client
        .get(format!("http://127.0.0.1:{}", proxy_port))
        .header("Host", "non-existent-subdomain.localhost")
        .send()
        .await
        .expect("Request failed");

    assert_eq!(res.status(), reqwest::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_reap_zero_idle_deployments() {
    let db = setup_db().await;
    let mock_runtime = LocalMockRuntime::new();

    let reaped = reap_idle_deployments(&db, &mock_runtime, 100)
        .await
        .expect("Reap sweep should succeed when no apps are idle");

    assert_eq!(reaped, 0);
}

#[tokio::test]
async fn test_reaper_ignores_scale_to_zero_false() {
    let db = setup_db().await;
    let mock_runtime = LocalMockRuntime::new();
    let subdomain = "always-on.localhost";
    let deploy_id = Uuid::new_v4().to_string();

    let (instance_id, port) = mock_runtime
        .start_app("img", "3000", 128, vec![])
        .await
        .unwrap();

    // Insert deployment with scale_to_zero = FALSE
    sqlx::query(
        "INSERT INTO deployments (id, subdomain, image_name, status, container_id, internal_port, memory_limit_mb, scale_to_zero, last_accessed_at) VALUES ($1, $2, 'img', 'RUNNING', $3, $4, 128, FALSE, NOW() - INTERVAL '30 minutes') ON CONFLICT (subdomain) DO UPDATE SET status = 'RUNNING', scale_to_zero = FALSE, last_accessed_at = NOW() - INTERVAL '30 minutes'"
    )
    .bind(&deploy_id)
    .bind(subdomain)
    .bind(&instance_id)
    .bind(port as i32)
    .execute(&db)
    .await
    .unwrap();

    let reaped = reap_idle_deployments(&db, &mock_runtime, 5).await.unwrap();
    assert_eq!(
        reaped, 0,
        "Reaper must ignore deployments where scale_to_zero is FALSE"
    );

    // Cleanup
    mock_runtime.stop_app(&instance_id).await.unwrap();
    let _ = sqlx::query("DELETE FROM deployments WHERE subdomain = $1")
        .bind(subdomain)
        .execute(&db)
        .await;
}
