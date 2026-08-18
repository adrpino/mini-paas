use axum::Router;
use mini_paas::{
    db::run_migrations,
    proxy::handle_proxy,
    runtime::{AppRuntime, mock::LocalMockRuntime},
    state::AppState,
};
use reqwest::Client;
use secrecy::SecretString;
use sqlx::{PgPool, Row};
use std::sync::Arc;
use tokio::net::TcpListener;
use uuid::Uuid;

async fn setup_test_db() -> PgPool {
    let database_url = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
        "postgres://paas_admin:supersecretpassword@localhost:5432/paas_state".to_string()
    });

    let db = sqlx::PgPool::connect(&database_url)
        .await
        .expect("Failed to connect to PostgreSQL for mock runtime tests");

    run_migrations(&db)
        .await
        .expect("Failed to run migrations for mock runtime tests");

    db
}

#[tokio::test]
async fn test_mock_runtime_direct_lifecycle() {
    let runtime = LocalMockRuntime::new();

    assert_eq!(runtime.active_instances_count().await, 0);

    // 1. Start a mock application instance
    let (instance_id, port) = runtime
        .start_app("mock-image:latest", "3000/tcp", 128, vec![])
        .await
        .expect("Failed to start mock app");

    assert!(port > 0, "Expected a valid assigned port");
    assert!(runtime.is_running(&instance_id).await);
    assert_eq!(runtime.active_instances_count().await, 1);

    // 2. Send an HTTP request to the running mock instance
    let client = Client::new();
    let res = client
        .get(format!("http://127.0.0.1:{}/test-path", port))
        .send()
        .await
        .expect("Failed to reach mock HTTP server");

    assert!(res.status().is_success());
    let body = res.text().await.unwrap();
    assert!(body.contains(&instance_id));
    assert!(body.contains("mock-image:latest"));

    // 3. Stop the mock instance
    runtime
        .stop_app(&instance_id)
        .await
        .expect("Failed to stop mock instance");

    assert!(!runtime.is_running(&instance_id).await);
    assert_eq!(runtime.active_instances_count().await, 0);
}

#[tokio::test]
async fn test_mock_runtime_custom_response() {
    let custom_body = "Hello from customized mock microservice!";
    let runtime = LocalMockRuntime::with_response(custom_body);

    let (instance_id, port) = runtime
        .start_app("my-custom-service:v1", "8080/tcp", 256, vec![])
        .await
        .expect("Failed to start mock app with custom response");

    let client = Client::new();
    let res = client
        .get(format!("http://127.0.0.1:{}", port))
        .send()
        .await
        .expect("Failed to reach mock instance");

    assert_eq!(res.status(), reqwest::StatusCode::OK);
    let body = res.text().await.unwrap();
    assert_eq!(body, custom_body);

    runtime.stop_app(&instance_id).await.unwrap();
}

#[tokio::test]
async fn test_mock_runtime_with_proxy_cold_start() {
    let db = setup_test_db().await;
    let mock_runtime = Arc::new(LocalMockRuntime::with_response(
        "Proxy cold-start mock response",
    ));
    let master_key = SecretString::from("01234567890123456789012345678901".to_string());

    let state = Arc::new(AppState::new_with_runtime(
        mock_runtime.clone(),
        db.clone(),
        master_key,
    ));

    // 1. Spin up the Axum proxy on a random local port
    let app = Router::new()
        .fallback(axum::routing::any(handle_proxy))
        .with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = listener.local_addr().unwrap().port();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // 2. Register a SLEEPING deployment in the database
    let subdomain = "mock-coldstart.localhost";
    let deploy_id = Uuid::new_v4().to_string();

    sqlx::query(
        "INSERT INTO deployments (id, subdomain, image_name, status, memory_limit_mb) VALUES ($1, $2, 'mock-image:v1', 'SLEEPING', 128) ON CONFLICT (subdomain) DO UPDATE SET status = 'SLEEPING', container_id = NULL, internal_port = NULL"
    )
    .bind(&deploy_id)
    .bind(subdomain)
    .execute(&db)
    .await
    .expect("Failed to insert mock deployment record");

    // 3. Send HTTP request to the proxy triggering cold start
    let client = Client::new();
    let proxy_url = format!("http://127.0.0.1:{}", proxy_port);

    let res = client
        .get(&proxy_url)
        .header("Host", subdomain)
        .send()
        .await
        .expect("Failed to send request through proxy");

    assert!(res.status().is_success());
    let body = res.text().await.unwrap();
    assert_eq!(body, "Proxy cold-start mock response");

    // 4. Verify that the deployment in DB transitioned to RUNNING
    let updated_record = sqlx::query(
        "SELECT status, container_id, internal_port FROM deployments WHERE subdomain = $1",
    )
    .bind(subdomain)
    .fetch_one(&db)
    .await
    .expect("Failed to fetch updated deployment");

    let status: String = updated_record.get("status");
    let container_id_opt: Option<String> = updated_record.get("container_id");
    let internal_port_opt: Option<i32> = updated_record.get("internal_port");

    assert_eq!(status, "RUNNING");
    assert!(container_id_opt.is_some());
    assert!(internal_port_opt.is_some());

    // 5. Teardown
    if let Some(container_id) = container_id_opt {
        let _ = mock_runtime.stop_app(&container_id).await;
    }
    let _ = sqlx::query("DELETE FROM deployments WHERE subdomain = $1")
        .bind(subdomain)
        .execute(&db)
        .await;
}
