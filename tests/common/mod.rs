//! Shared integration-test harness.
//!
//! Tests declare what they need and skip with a message when it is missing, so the suite runs on
//! any machine (including macOS). Set `PAAS_TEST_STRICT=1` to turn every skip into a failure.
#![allow(dead_code)] // each test binary uses a different subset

use argon2::{
    Argon2,
    password_hash::{PasswordHasher, SaltString, rand_core::OsRng},
};
use mini_paas::{
    crypto::encode_hex,
    db::{Deployment, create_api_key, run_migrations},
    router::build_router,
    runtime::{AppRuntime, firecracker::find_firecracker_binary, network::NetworkPool},
    state::{AppState, database_url},
    transmogrifier::find_mkfs_binary,
};
use reqwest::{Client, RequestBuilder, Response, redirect::Policy};
use secrecy::SecretString;
use sha2::{Digest, Sha256};
use sqlx::{
    ConnectOptions, Connection, Error as SqlxError, PgConnection, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::{
    env::var,
    fs::{File, Permissions, set_permissions, write},
    net::SocketAddr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    str::FromStr,
    sync::Arc,
    thread,
};
use tar::{Builder, Header};
use tokio::{net::TcpListener, runtime::Runtime};
use uuid::Uuid;
use zstd::stream::encode_all;

// --- Optional tooling ---

/// Reports a skipped test, or fails it when `PAAS_TEST_STRICT=1`.
pub fn skip(reason: &str) {
    if var("PAAS_TEST_STRICT").is_ok_and(|v| v == "1") {
        panic!("PAAS_TEST_STRICT=1 and {reason}");
    }
    eprintln!("⚠️ Skipping test: {reason}");
}

#[derive(Clone, Copy, Debug)]
pub enum Tool {
    /// A reachable Docker daemon.
    Docker,
    /// The `nixpacks` CLI.
    Nixpacks,
    /// `mkfs.ext4` from e2fsprogs.
    Mkfs,
    /// `/dev/kvm`, which only exists on Linux.
    Kvm,
    /// A `firecracker` binary, a guest kernel and a free network device.
    Firecracker,
}

impl Tool {
    fn is_available(self) -> bool {
        match self {
            Self::Docker => command_succeeds("docker", &["info"]),
            Self::Nixpacks => command_succeeds("nixpacks", &["--version"]),
            Self::Mkfs => find_mkfs_binary().is_ok(),
            Self::Kvm => File::options()
                .read(true)
                .write(true)
                .open("/dev/kvm")
                .is_ok(),
            Self::Firecracker => {
                find_firecracker_binary().is_ok()
                    && kernel_path().is_file()
                    && NetworkPool::default().lease().is_ok()
            }
        }
    }
}

/// Returns true (after reporting the skip) if any of the tools is unavailable.
pub fn missing_tools(tools: &[Tool]) -> bool {
    let missing: Vec<_> = tools.iter().filter(|t| !t.is_available()).collect();
    if !missing.is_empty() {
        skip(&format!("{missing:?} not available"));
    }
    !missing.is_empty()
}

/// Returns true (after reporting the skip) if the image is neither present nor pullable.
pub fn missing_image(image: &str) -> bool {
    let available = command_succeeds("docker", &["image", "inspect", image])
        || command_succeeds("docker", &["pull", image]);
    if !available {
        skip(&format!("Docker image {image} could not be pulled"));
    }
    !available
}

pub fn command_succeeds(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success())
}

pub fn kernel_path() -> PathBuf {
    var("FIRECRACKER_KERNEL_PATH")
        .unwrap_or_else(|_| "/opt/mini-paas/kernels/vmlinux".to_string())
        .into()
}

// --- Fixtures ---

/// One of the apps in `examples/`.
pub fn example(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join(name)
}

pub fn write_script(path: &Path, body: &str) {
    write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    set_permissions(path, Permissions::from_mode(0o755)).unwrap();
}

/// Builds an in-memory `.tar.zst` upload.
pub fn create_archive(files: &[(&str, &str)]) -> Vec<u8> {
    let mut tar = Builder::new(Vec::new());
    for (name, content) in files {
        let mut header = Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, name, content.as_bytes())
            .unwrap();
    }
    encode_all(tar.into_inner().unwrap().as_slice(), 3).unwrap()
}

// --- Database ---

/// A migrated, private database that is dropped with this value, even if the test panics.
pub struct TestDb {
    pub pool: PgPool,
    name: String,
    server: PgConnectOptions,
}

impl TestDb {
    /// Returns None (after reporting the skip) if no PostgreSQL server is reachable.
    pub async fn create() -> Option<Self> {
        let server = PgConnectOptions::from_str(&database_url()).expect("Invalid DATABASE_URL");
        let mut connection = match PgConnection::connect_with(&server).await {
            Ok(connection) => connection,
            Err(SqlxError::Io(e)) => {
                skip(&format!("PostgreSQL is not reachable ({e}); run `make up`"));
                return None;
            }
            Err(e) => panic!("PostgreSQL refused the test connection: {e}"),
        };

        let name = format!("paas_test_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&mut connection)
            .await
            .expect("Failed to create test database");

        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect_lazy_with(server.clone().database(&name));
        let db = Self { pool, name, server };
        run_migrations(&db.pool).await.unwrap();
        Some(db)
    }

    pub fn url(&self) -> String {
        self.server
            .clone()
            .database(&self.name)
            .to_url_lossy()
            .to_string()
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let server = self.server.clone();
        let query = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name);
        // Drop cannot await, and the test's own runtime may be shutting down.
        let _ = thread::spawn(move || {
            Runtime::new().unwrap().block_on(async {
                if let Ok(mut connection) = PgConnection::connect_with(&server).await {
                    let _ = sqlx::query(&query).execute(&mut connection).await;
                }
            })
        })
        .join();
    }
}

// --- Application ---

pub struct TestUser {
    pub id: Uuid,
    pub api_key: String,
    /// Session cookie of a real dashboard login.
    pub cookie: String,
}

/// The real application router on a random port, backed by a private database.
pub struct TestApp<R> {
    pub runtime: Arc<R>,
    pub state: Arc<AppState>,
    pub db: TestDb,
    pub addr: SocketAddr,
    client: Client,
}

impl<R: AppRuntime + 'static> TestApp<R> {
    /// Returns None (after reporting the skip) if no PostgreSQL server is reachable.
    pub async fn start(runtime: R) -> Option<Self> {
        let db = TestDb::create().await?;
        let runtime = Arc::new(runtime);
        let state = Arc::new(AppState::new_with_runtime(
            runtime.clone(),
            db.pool.clone(),
            SecretString::from("01234567890123456789012345678901".to_string()),
        ));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        Some(Self {
            runtime,
            state,
            db,
            addr,
            client: Client::builder().redirect(Policy::none()).build().unwrap(),
        })
    }

    pub fn post(&self, path: &str) -> RequestBuilder {
        self.client.post(format!("http://{}{path}", self.addr))
    }

    pub fn get(&self, path: &str) -> RequestBuilder {
        self.client.get(format!("http://{}{path}", self.addr))
    }

    /// Requests a deployed app through the proxy.
    pub async fn visit(&self, host: &str) -> Response {
        self.get("/").header("Host", host).send().await.unwrap()
    }

    /// Submits a dashboard form as the given user.
    pub async fn submit(&self, user: &TestUser, path: &str, form: &str) -> Response {
        self.post(path)
            .header("Cookie", &user.cookie)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form.to_string())
            .send()
            .await
            .unwrap()
    }

    pub async fn deploy(&self, user: &TestUser, host: &str, files: &[(&str, &str)]) -> Response {
        self.post(&format!("/api/deploy/{host}"))
            .bearer_auth(&user.api_key)
            .body(create_archive(files))
            .send()
            .await
            .unwrap()
    }

    /// Creates a user with an API key and logs them in to the dashboard.
    pub async fn create_user(&self, is_admin: bool) -> TestUser {
        let id = Uuid::new_v4();
        let salt = SaltString::generate(&mut OsRng);
        let hash = Argon2::default().hash_password(b"pw", &salt).unwrap();
        sqlx::query(
            "INSERT INTO users (id, email, password_hash, is_admin) VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(format!("{id}@test.local"))
        .bind(hash.to_string())
        .bind(is_admin)
        .execute(&self.db.pool)
        .await
        .unwrap();

        let api_key = format!("key-{id}");
        let key_hash = encode_hex(&Sha256::digest(api_key.as_bytes()));
        create_api_key(&self.db.pool, id, "test", &key_hash)
            .await
            .unwrap();

        let mut user = TestUser {
            id,
            api_key,
            cookie: String::new(),
        };
        let form = format!("email={id}%40test.local&password=pw");
        let login = self.submit(&user, "/panel/login", &form).await;
        assert_eq!(login.status(), 303, "dashboard login failed");
        let cookie = login.headers()["set-cookie"].to_str().unwrap();
        user.cookie = cookie.split(';').next().unwrap().to_string();
        user
    }

    /// Registers an app that will cold start on its first request.
    pub async fn insert_sleeping_app(
        &self,
        owner: Option<&TestUser>,
        host: &str,
        image: &str,
    ) -> String {
        let id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO deployments (id, user_id, subdomain, image_name, status, start_timeout_secs) VALUES ($1, $2, $3, $4, 'SLEEPING', 5)")
            .bind(&id)
            .bind(owner.map(|o| o.id))
            .bind(host)
            .bind(image)
            .execute(&self.db.pool)
            .await
            .unwrap();
        id
    }

    pub async fn deployment(&self, host: &str) -> Option<Deployment> {
        sqlx::query_as("SELECT * FROM deployments WHERE subdomain = $1")
            .bind(host)
            .fetch_optional(&self.db.pool)
            .await
            .unwrap()
    }

    /// Stops whatever instance is running for the app. Call before asserting in tests that use
    /// real containers, so a failed assertion does not leak them.
    pub async fn stop_instance(&self, host: &str) {
        if let Some(id) = self.deployment(host).await.and_then(|d| d.container_id) {
            self.runtime.stop_app(&id).await.unwrap();
        }
    }
}
