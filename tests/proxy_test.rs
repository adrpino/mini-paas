mod common;

use async_trait::async_trait;
use axum::{
    Router,
    body::HttpBody,
    extract::Request,
    response::Redirect,
    routing::{any, get},
    serve,
};
use common::{TestApp, Tool, example, missing_tools};
use mini_paas::{
    build::build_image,
    crypto::encrypt_secret,
    db::{add_env_var, get_instance_logs},
    error::AppError,
    lifecycle::delete_app,
    proxy::{extract_subdomain, wait_for_http},
    reaper::reap_idle_deployments,
    runtime::{AppRuntime, docker::DockerRuntime, mock::LocalMockRuntime},
};
use reqwest::{Client, Response, StatusCode};
use sqlx::{PgPool, query};
use std::{
    future::poll_fn,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy},
    join,
    net::{TcpListener, TcpStream},
    spawn,
    time::{sleep, timeout},
};

async fn visit_concurrently<R: AppRuntime + 'static>(
    app: &TestApp<R>,
    host: &str,
    count: usize,
) -> Vec<Response> {
    let requests: Vec<_> = (0..count)
        .map(|_| spawn(app.get("/").header("Host", host).send()))
        .collect();
    let mut responses = Vec::new();
    for request in requests {
        responses.push(request.await.unwrap().unwrap());
    }
    responses
}

async fn make_idle(db: &PgPool) {
    query("UPDATE deployments SET last_accessed_at = NOW() - INTERVAL '10 minutes'")
        .execute(db)
        .await
        .unwrap();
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

#[tokio::test]
async fn test_wait_for_http_timeout_on_closed_port() {
    let client = Client::new();
    let res = wait_for_http(
        &client,
        "127.0.0.1:59999".parse().unwrap(),
        Duration::from_millis(200),
    )
    .await;
    assert!(res.is_err(), "wait_for_http must time out on closed port");
}

#[tokio::test]
async fn test_cold_start_reap_and_rewake_cycle() {
    let body = "Dynamic Microservice Payload";
    let Some(app) = TestApp::start(LocalMockRuntime::with_response(body)).await else {
        return;
    };
    let host = "cycle-app.localhost";
    app.insert_sleeping_app(None, host, "test-image:v1").await;

    // Cold start
    let cold = app.visit(host).await;
    assert_eq!(cold.status(), StatusCode::OK);
    assert_eq!(cold.text().await.unwrap(), body);
    let running = app.deployment(host).await.unwrap();
    assert_eq!(running.status, "RUNNING");
    assert!(running.container_id.is_some() && running.address.is_some());

    // Warm hit reuses the instance
    assert_eq!(app.visit(host).await.status(), StatusCode::OK);
    assert_eq!(app.runtime.active_instances_count().await, 1);

    // The warm hit refreshes last_accessed_at in the background; wait for it before overriding it
    sleep(Duration::from_millis(200)).await;
    make_idle(&app.db.pool).await;
    let reaped = reap_idle_deployments(&app.state, 5).await.unwrap();
    assert_eq!(reaped, 1);
    assert_eq!(app.runtime.active_instances_count().await, 0);
    let sleeping = app.deployment(host).await.unwrap();
    assert_eq!(sleeping.status, "SLEEPING");
    assert!(sleeping.address.is_none());

    // Re-wake
    assert_eq!(app.visit(host).await.text().await.unwrap(), body);
    assert_eq!(app.runtime.active_instances_count().await, 1);
}

#[tokio::test]
async fn test_apps_boot_again_when_their_instance_is_gone() {
    let Some(app) = TestApp::start(LocalMockRuntime::with_response("up")).await else {
        return;
    };
    let host = "restart.localhost";
    app.insert_sleeping_app(None, host, "img").await;
    app.visit(host).await;

    // A crash or a server restart leaves the database saying it is running
    app.stop_instance(host).await;
    assert_eq!(app.deployment(host).await.unwrap().status, "RUNNING");
    for response in visit_concurrently(&app, host, 5).await {
        assert_eq!(response.text().await.unwrap(), "up");
    }
    assert_eq!(app.runtime.active_instances_count().await, 1);
}

/// Runs every app as an already listening server.
struct FixedAddressRuntime(SocketAddr);

#[async_trait]
impl AppRuntime for FixedAddressRuntime {
    async fn start_app(
        &self,
        image_name: &str,
        _container_port: &str,
        _memory_limit_mb: i64,
        _env_vars: Vec<String>,
    ) -> Result<(String, SocketAddr), AppError> {
        Ok((image_name.to_string(), self.0))
    }

    async fn stop_app(&self, _instance_id: &str) -> Result<(), AppError> {
        Ok(())
    }
}

/// Following them would let an app read services that only this host can reach.
#[tokio::test]
async fn test_redirects_go_to_the_visitor_instead_of_being_followed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/", get(|| async { Redirect::to("/internal") }))
        .route("/internal", get(|| async { "host-only data" }));
    spawn(async move { axum::serve(listener, router).await.unwrap() });

    let Some(app) = TestApp::start(FixedAddressRuntime(address)).await else {
        return;
    };
    let host = "redirect.localhost";
    app.insert_sleeping_app(None, host, "img").await;
    let response = app.visit(host).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()["location"], "/internal");
}

#[tokio::test]
async fn test_404_for_unregistered_domain() {
    let Some(app) = TestApp::start(LocalMockRuntime::new()).await else {
        return;
    };
    let response = app.visit("non-existent-subdomain.localhost").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_reaper_only_stops_idle_scale_to_zero_apps() {
    let Some(app) = TestApp::start(LocalMockRuntime::new()).await else {
        return;
    };
    let host = "always-on.localhost";
    app.insert_sleeping_app(None, host, "img").await;
    app.visit(host).await;

    // Recently used
    let reaped = reap_idle_deployments(&app.state, 5).await.unwrap();
    assert_eq!(reaped, 0);

    // Idle, but opted out of scale-to-zero
    make_idle(&app.db.pool).await;
    query("UPDATE deployments SET scale_to_zero = FALSE")
        .execute(&app.db.pool)
        .await
        .unwrap();
    let reaped = reap_idle_deployments(&app.state, 5).await.unwrap();
    assert_eq!(reaped, 0);
    assert_eq!(app.runtime.active_instances_count().await, 1);
}

/// Starts instances that never listen on their port.
#[derive(Default)]
struct UnresponsiveRuntime {
    started: AtomicUsize,
    running: AtomicUsize,
}

#[async_trait]
impl AppRuntime for UnresponsiveRuntime {
    async fn start_app(
        &self,
        image_name: &str,
        _container_port: &str,
        _memory_limit_mb: i64,
        _env_vars: Vec<String>,
    ) -> Result<(String, SocketAddr), AppError> {
        self.started.fetch_add(1, Ordering::SeqCst);
        self.running.fetch_add(1, Ordering::SeqCst);
        Ok((image_name.to_string(), ([127, 0, 0, 1], 1).into())) // nothing listens on port 1
    }

    async fn stop_app(&self, _instance_id: &str) -> Result<(), AppError> {
        self.running.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    }

    async fn logs(&self, _instance_id: &str) -> Option<String> {
        Some("why it failed".to_string())
    }
}

#[tokio::test]
async fn test_failed_cold_start_stops_the_instance() {
    let Some(app) = TestApp::start(UnresponsiveRuntime::default()).await else {
        return;
    };
    let host = "unresponsive.localhost";
    let id = app.insert_sleeping_app(None, host, "img").await;
    assert!(app.visit(host).await.status().is_server_error());
    assert_eq!(app.runtime.running.load(Ordering::SeqCst), 0);
    let logs = get_instance_logs(&app.db.pool, &id).await.unwrap();
    assert_eq!(logs.unwrap().content, "why it failed");
}

#[tokio::test]
async fn test_concurrent_cold_starts_boot_one_instance() {
    let Some(app) = TestApp::start(LocalMockRuntime::new()).await else {
        return;
    };
    let host = "busy.localhost";
    app.insert_sleeping_app(None, host, "img").await;
    for response in visit_concurrently(&app, host, 20).await {
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert_eq!(app.runtime.active_instances_count().await, 1);
}

#[tokio::test]
async fn test_concurrent_requests_share_a_failed_cold_start() {
    let Some(app) = TestApp::start(UnresponsiveRuntime::default()).await else {
        return;
    };
    let host = "broken.localhost";
    app.insert_sleeping_app(None, host, "img").await;
    for response in visit_concurrently(&app, host, 5).await {
        assert!(response.status().is_server_error());
    }
    assert_eq!(app.runtime.started.load(Ordering::SeqCst), 1);

    // The failure is not remembered: the next request tries again
    app.visit(host).await;
    assert_eq!(app.runtime.started.load(Ordering::SeqCst), 2);
    assert_eq!(app.runtime.running.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn test_client_disconnect_during_cold_start_does_not_orphan_the_instance() {
    let Some(app) = TestApp::start(UnresponsiveRuntime::default()).await else {
        return;
    };
    let host = "impatient.localhost";
    app.insert_sleeping_app(None, host, "img").await;
    let visit = timeout(Duration::from_secs(1), app.visit(host)).await;
    assert!(visit.is_err(), "the boot should outlast the client");
    assert_eq!(app.runtime.running.load(Ordering::SeqCst), 1);

    // The boot times out after 5 seconds and must still clean up
    sleep(Duration::from_secs(6)).await;
    assert_eq!(app.runtime.running.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn test_cold_start_of_nixpacks_image_in_docker() {
    if missing_tools(&[Tool::Docker, Tool::Nixpacks]) {
        return;
    }
    let Some(app) = TestApp::start(DockerRuntime::new().unwrap()).await else {
        return;
    };
    let image = "test_proxy_fixture_app";
    build_image(&example("node"), image).await.unwrap();
    let host = "test-app.localhost";
    app.insert_sleeping_app(None, host, image).await;

    let response = app.visit(host).await;
    let (status, body) = (response.status(), response.text().await.unwrap());
    app.stop_instance(host).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Hello from Node.js!"));
}

/// Runs a server that reports how it was started and what it receives.
#[derive(Default)]
struct EchoRuntime {
    env_vars: Mutex<Vec<String>>,
    received: Arc<AtomicUsize>,
}

#[async_trait]
impl AppRuntime for EchoRuntime {
    async fn start_app(
        &self,
        _image_name: &str,
        _container_port: &str,
        _memory_limit_mb: i64,
        env_vars: Vec<String>,
    ) -> Result<(String, SocketAddr), AppError> {
        *self.env_vars.lock().unwrap() = env_vars;
        let received = self.received.clone();
        let router = Router::new().fallback(any(move |request: Request| async move {
            let has_length = request.headers().contains_key("content-length");
            let chunked = request.headers().contains_key("transfer-encoding");
            let mut body = request.into_body();
            while let Some(Ok(frame)) = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
                let length = frame.into_data().map_or(0, |data| data.len());
                received.fetch_add(length, Ordering::SeqCst);
            }
            format!("length={has_length} chunked={chunked}")
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        spawn(async move { serve(listener, router).await.unwrap() });
        Ok(("echo".to_string(), address))
    }

    async fn stop_app(&self, _instance_id: &str) -> Result<(), AppError> {
        Ok(())
    }
}

#[tokio::test]
async fn test_apps_are_told_which_port_to_use() {
    let Some(app) = TestApp::start(EchoRuntime::default()).await else {
        return;
    };
    let host = "port.localhost";
    let id = app.insert_sleeping_app(None, host, "img").await;
    for (name, value) in [("PORT", "80"), ("PORTAL", "x")] {
        let (secret, nonce) = encrypt_secret(&app.state.master_key, value).unwrap();
        add_env_var(&app.db.pool, &id, name, &secret, &nonce)
            .await
            .unwrap();
    }
    assert_eq!(app.visit(host).await.status(), StatusCode::OK);
    assert_eq!(
        *app.runtime.env_vars.lock().unwrap(),
        ["PORTAL=x", "PORT=3000"]
    );
}

#[tokio::test]
async fn test_uploads_are_streamed_to_the_app() {
    let Some(app) = TestApp::start(EchoRuntime::default()).await else {
        return;
    };
    let host = "upload.localhost";
    app.insert_sleeping_app(None, host, "img").await;
    // A request without a body must not turn into one with a body
    let visit = app.visit(host).await.text().await.unwrap();
    assert_eq!(visit, "length=false chunked=false");

    let mut client = TcpStream::connect(app.addr).await.unwrap();
    let head = format!(
        "POST / HTTP/1.1\r\nHost: {host}\r\nContent-Length: 10\r\nConnection: close\r\n\r\n"
    );
    client.write_all(head.as_bytes()).await.unwrap();
    client.write_all(b"first").await.unwrap();
    let first_half_arrives = async {
        while app.runtime.received.load(Ordering::SeqCst) < 5 {
            sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(Duration::from_secs(5), first_half_arrives)
        .await
        .expect("the proxy waited for the whole upload");

    client.write_all(b"other").await.unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).await.unwrap();
    assert!(response.contains("length=true chunked=false"), "{response}");
    assert_eq!(app.runtime.received.load(Ordering::SeqCst), 10);
}

/// Takes a moment to boot.
#[derive(Default)]
struct SlowRuntime(LocalMockRuntime);

#[async_trait]
impl AppRuntime for SlowRuntime {
    async fn start_app(
        &self,
        image_name: &str,
        container_port: &str,
        memory_limit_mb: i64,
        env_vars: Vec<String>,
    ) -> Result<(String, SocketAddr), AppError> {
        sleep(Duration::from_millis(500)).await;
        self.0
            .start_app(image_name, container_port, memory_limit_mb, env_vars)
            .await
    }

    async fn stop_app(&self, instance_id: &str) -> Result<(), AppError> {
        self.0.stop_app(instance_id).await
    }
}

#[tokio::test]
async fn test_app_deleted_while_it_boots_leaves_no_instance() {
    let Some(app) = TestApp::start(SlowRuntime::default()).await else {
        return;
    };
    let host = "deleted.localhost";
    let id = app.insert_sleeping_app(None, host, "img").await;
    join!(app.visit(host), async {
        sleep(Duration::from_millis(200)).await;
        delete_app(&app.state, &id).await.unwrap();
    });
    assert!(app.deployment(host).await.is_none());
    assert_eq!(app.runtime.0.active_instances_count().await, 0);
}

#[tokio::test]
async fn test_readiness_check_works_with_one_connection_at_a_time() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    spawn(async move {
        loop {
            let (mut connection, _) = listener.accept().await.unwrap();
            // Like Python's http.server: nobody else is served until this one is done
            if connection.read(&mut [0; 1024]).await.unwrap_or(0) > 0 {
                let response = b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n";
                connection.write_all(response).await.unwrap();
            }
        }
    });
    wait_for_http(&Client::new(), address, Duration::from_secs(2))
        .await
        .unwrap();
}

/// Starts a server that switches protocols when asked to, then sends back whatever it receives.
async fn start_upgrading_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    spawn(async move {
        loop {
            let (mut connection, _) = listener.accept().await.unwrap();
            spawn(async move {
                let request = read_head(&mut connection).await;
                if !request.contains("upgrade: websocket") {
                    let response = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
                    let _ = connection.write_all(response).await;
                    return;
                }
                let response = b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n\
                    Upgrade: websocket\r\nSec-WebSocket-Accept: test\r\n\r\nhello";
                connection.write_all(response).await.unwrap();
                let (mut reader, mut writer) = connection.split();
                let _ = copy(&mut reader, &mut writer).await;
            });
        }
    });
    address
}

/// Reads until the end of the HTTP headers. Returns an empty text if the connection closes first.
async fn read_head(connection: &mut TcpStream) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        match connection.read_u8().await {
            Ok(byte) => head.push(byte),
            Err(_) => return String::new(),
        }
    }
    String::from_utf8(head).unwrap().to_lowercase()
}

async fn receive(connection: &mut TcpStream, expected: &[u8]) {
    let mut received = vec![0; expected.len()];
    timeout(Duration::from_secs(5), connection.read_exact(&mut received))
        .await
        .expect("nothing arrived")
        .unwrap();
    assert_eq!(received, expected);
}

#[tokio::test]
async fn test_websockets_reach_the_app_until_it_stops() {
    let runtime = FixedAddressRuntime(start_upgrading_server().await);
    let Some(app) = TestApp::start(runtime).await else {
        return;
    };
    let host = "chat.localhost";
    let id = app.insert_sleeping_app(None, host, "chat").await;
    let connect = async || {
        let mut socket = TcpStream::connect(app.addr).await.unwrap();
        let request = format!(
            "GET /ws HTTP/1.1\r\nHost: {host}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
            Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGVzdA==\r\n\r\n"
        );
        socket.write_all(request.as_bytes()).await.unwrap();
        let head = read_head(&mut socket).await;
        assert!(head.starts_with("http/1.1 101 "), "{head}");
        assert!(head.contains("sec-websocket-accept: test"), "{head}");
        socket
    };

    // The first one also wakes the app up
    let (mut first, mut second) = (connect().await, connect().await);
    for socket in [&mut first, &mut second] {
        receive(socket, b"hello").await;
        socket.write_all(b"\x00\xffdata").await.unwrap();
        receive(socket, b"\x00\xffdata").await;
    }

    // One visitor leaving does not affect the other
    drop(first);
    second.write_all(b"still here").await.unwrap();
    receive(&mut second, b"still here").await;

    // This app's server keeps its side open, like a microVM that just disappears
    delete_app(&app.state, &id).await.unwrap();
    let closed = timeout(Duration::from_secs(5), second.read(&mut [0; 16])).await;
    assert!(matches!(closed, Ok(Ok(0) | Err(_))), "{closed:?}");
    let all_closed = async {
        while app.state.stopped.receiver_count() > 0 {
            sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(Duration::from_secs(5), all_closed)
        .await
        .expect("a closed connection is still remembered");
}
