use axum::{
    Router,
    extract::DefaultBodyLimit,
    routing::{any, post},
};
use mini_paas::{
    api::deploy_handler, crypto::encode_hex, db::run_migrations, proxy::handle_proxy,
    state::AppState,
};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use std::{io::Cursor, sync::Arc};
use tokio::net::TcpListener;
use tokio::sync::OnceCell;
use uuid::Uuid;

static DB_INIT: OnceCell<()> = OnceCell::const_new();

// ---------------------------------------------------------
// Helper: Create an Archive file entirely in memory
// ---------------------------------------------------------
pub fn create_test_archive() -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let encoder = zstd::stream::Encoder::new(Cursor::new(&mut buf), 3).unwrap();
        let mut tar = tar::Builder::new(encoder);

        let mut header = tar::Header::new_gnu();
        let pkg_content = b"{\"name\":\"test-api\",\"main\":\"index.js\",\"scripts\":{\"start\":\"node index.js\"}}";
        header.set_size(pkg_content.len() as u64);
        header.set_cksum();
        tar.append_data(&mut header, "package.json", pkg_content.as_ref())
            .unwrap();

        let mut header2 = tar::Header::new_gnu();
        let js_content = b"
            const http = require('http');
            const server = http.createServer((req, res) => {
                res.statusCode = 200;
                res.setHeader('Content-Type', 'text/plain');
                res.end('Hello from automated API test!');
            });
            server.listen(process.env.PORT || 3000);
        ";
        header2.set_size(js_content.len() as u64);
        header2.set_cksum();
        tar.append_data(&mut header2, "index.js", js_content.as_ref())
            .unwrap();

        let encoder = tar.into_inner().unwrap();
        encoder.finish().unwrap();
    }
    buf
}

// ---------------------------------------------------------
// Helper: DB Init and Router Setup
// ---------------------------------------------------------
pub async fn init_test_db(db: &PgPool) {
    DB_INIT
        .get_or_init(|| async {
            run_migrations(db)
                .await
                .expect("Failed to run migrations in test setup");

            // Insert test user and API Key
            let user_id = Uuid::new_v4();
            sqlx::query("INSERT INTO users (id, email, password_hash) VALUES ($1, 'test@test.com', 'hash') ON CONFLICT DO NOTHING")
                .bind(user_id)
                .execute(db).await.unwrap();

            // The raw key is "test-api-key"
            let mut hasher = Sha256::new();
            hasher.update(b"test-api-key");
            let key_hash = encode_hex(&hasher.finalize());

            sqlx::query("INSERT INTO api_keys (id, user_id, key_hash, name) VALUES ($1, $2, $3, 'test') ON CONFLICT DO NOTHING")
                .bind(Uuid::new_v4())
                .bind(user_id)
                .bind(key_hash)
                .execute(db).await.unwrap();
        })
        .await;
}

pub async fn run_full_router() -> (u16, Arc<AppState>) {
    let state = Arc::new(AppState::new().await.unwrap());
    init_test_db(&state.db).await;

    let api_routes = Router::new()
        .route("/deploy/{subdomain}", post(deploy_handler))
        .layer(DefaultBodyLimit::max(50 * 1024 * 1024));

    let app = Router::new()
        .nest("/api", api_routes)
        .fallback(any(handle_proxy))
        .with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    (port, state)
}

pub async fn teardown_test_container(state: &AppState, host: &str) {
    let deployment = sqlx::query("SELECT id, container_id FROM deployments WHERE subdomain = $1")
        .bind(host)
        .fetch_optional(&state.db)
        .await
        .expect("Failed to query database for test teardown");

    if let Some(record) = deployment {
        if let Some(container_id) = record.get::<Option<String>, _>("container_id") {
            println!("🧹 Teardown: Killing test container {}", container_id);
            let _ = state.runtime.stop_app(&container_id).await;
        }

        let deployment_id: String = record.get("id");
        let _ = sqlx::query("DELETE FROM deployments WHERE id = $1")
            .bind(deployment_id)
            .execute(&state.db)
            .await;
    }
}
