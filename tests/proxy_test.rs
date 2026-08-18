use axum::Router;
use mini_paas::{build::build_image, proxy::handle_proxy, state::AppState};
use sqlx::Row;
use std::{path::Path, sync::Arc, time::Instant};
use tokio::net::TcpListener;
use uuid::Uuid;

async fn init_test_db(db: &sqlx::PgPool) {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS deployments (
            id TEXT PRIMARY KEY,
            subdomain TEXT UNIQUE NOT NULL,
            image_name TEXT NOT NULL,
            status TEXT NOT NULL,
            container_id TEXT,
            internal_port INTEGER,
            memory_limit_mb INTEGER DEFAULT 128,
            scale_to_zero BOOLEAN DEFAULT TRUE,
            last_accessed_at TIMESTAMPTZ DEFAULT CURRENT_TIMESTAMP
        );
        "#,
    )
    .execute(db)
    .await
    .expect("Failed to create test deployments table");

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS environment_variables (
            id UUID PRIMARY KEY,
            deployment_id TEXT REFERENCES deployments(id) ON DELETE CASCADE,
            key_name TEXT NOT NULL,
            encrypted_value BYTEA NOT NULL,
            nonce BYTEA NOT NULL
        );
        "#,
    )
    .execute(db)
    .await
    .expect("Failed to create test env_vars table");
}

// We need to spin up our actual PaaS Router and return the shared state
// so we can query the database during teardown.
async fn run_paas_router() -> (u16, Arc<AppState>) {
    let state = Arc::new(AppState::new().await.unwrap());

    // Ensure the database schema exists in the test environment!
    init_test_db(&state.db).await;

    let app = Router::new()
        .fallback(axum::routing::any(handle_proxy))
        .with_state(state.clone());

    // Bind to port 0 to get a random available port so tests don't conflict
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    (port, state)
}

/// Reusable helper to clean up dangling containers spawned during a test
async fn teardown_test_container(state: &AppState, host: &str) {
    let deployment = sqlx::query("SELECT id, container_id FROM deployments WHERE subdomain = $1")
        .bind(host)
        .fetch_optional(&state.db)
        .await
        .expect("Failed to query database for test teardown");

    if let Some(record) = deployment {
        let container_id_opt: Option<String> = record.get("container_id");
        let deployment_id: String = record.get("id");

        if let Some(container_id) = container_id_opt {
            println!("🧹 Teardown: Killing test container {}", container_id);
            let _ = state.runtime.stop_app(&container_id).await;
        }

        // Clean up the test record from the database so the Reaper doesn't trip over it
        let _ = sqlx::query("DELETE FROM deployments WHERE id = $1")
            .bind(deployment_id)
            .execute(&state.db)
            .await;
    }
}

#[tokio::test]
async fn test_proxy_cold_start_and_forwarding() {
    // 1. Start our PaaS Proxy on a random port
    let (proxy_port, state) = run_paas_router().await;
    let client = reqwest::Client::new();
    let host = "test-app.localhost";
    let proxy_url = format!("http://127.0.0.1:{}", proxy_port);

    // 2. Pre-Build and Register the Fixture manually (Simulating Phase 5)
    let image_name = "test_proxy_fixture_app";
    let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("node_app");
    build_image(&fixture_path, image_name)
        .await
        .expect("Failed to build fixture image");

    let deploy_id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO deployments (id, subdomain, image_name, status, memory_limit_mb) VALUES ($1, $2, $3, 'SLEEPING', 128)"
    )
    .bind(&deploy_id)
    .bind(host)
    .bind(image_name)
    .execute(&state.db)
    .await
    .expect("Failed to register test deployment");

    // 3. Make an HTTP request to our Proxy (Triggers Cold Start)
    println!("Sending request to proxy at {}...", proxy_url);
    let start_time = Instant::now();
    let response = client
        .get(&proxy_url)
        .header("Host", host)
        .send()
        .await
        .expect("Failed to execute request");
    let elapsed = start_time.elapsed();

    // Capture status and body before asserting so we can print them on failure
    let status = response.status();
    let body = response.text().await.unwrap();

    // 4. Assertions (Wrapped in a block so we can teardown safely)
    let test_result = std::panic::catch_unwind(|| {
        assert!(
            status.is_success(),
            "Proxy should return 200 OK, but returned {}: {}",
            status,
            body
        );
        assert!(
            body.contains("Hello from the dynamically built Node application!"),
            "Body should contain the Node fixture response, got: {}",
            body
        );

        assert!(
            elapsed.as_millis() > 100,
            "Request took {}ms, expected a noticeable delay for container boot up",
            elapsed.as_millis()
        );
    });

    // 5. Teardown GUARANTEED
    teardown_test_container(&state, host).await;

    // Re-throw panic if the assertions failed
    if let Err(e) = test_result {
        std::panic::resume_unwind(e);
    }
}
