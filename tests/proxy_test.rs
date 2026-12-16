mod common;

use async_trait::async_trait;
use axum::{Router, response::Redirect, routing::get};
use common::{TestApp, Tool, missing_tools, node_fixture};
use mini_paas::{
    build::build_image,
    error::AppError,
    proxy::{extract_subdomain, wait_for_http},
    reaper::reap_idle_deployments,
    runtime::{AppRuntime, docker::DockerRuntime, mock::LocalMockRuntime},
};
use reqwest::{Client, Response, StatusCode};
use sqlx::{PgPool, query};
use std::{
    net::SocketAddr,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::{
    net::TcpListener,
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
    let reaped = reap_idle_deployments(&app.db.pool, app.runtime.as_ref(), 5)
        .await
        .unwrap();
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
    let reaped = reap_idle_deployments(&app.db.pool, app.runtime.as_ref(), 5)
        .await
        .unwrap();
    assert_eq!(reaped, 0);

    // Idle, but opted out of scale-to-zero
    make_idle(&app.db.pool).await;
    query("UPDATE deployments SET scale_to_zero = FALSE")
        .execute(&app.db.pool)
        .await
        .unwrap();
    let reaped = reap_idle_deployments(&app.db.pool, app.runtime.as_ref(), 5)
        .await
        .unwrap();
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
}

#[tokio::test]
async fn test_failed_cold_start_stops_the_instance() {
    let Some(app) = TestApp::start(UnresponsiveRuntime::default()).await else {
        return;
    };
    let host = "unresponsive.localhost";
    app.insert_sleeping_app(None, host, "img").await;
    assert!(app.visit(host).await.status().is_server_error());
    assert_eq!(app.runtime.running.load(Ordering::SeqCst), 0);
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
    build_image(&node_fixture(), image).await.unwrap();
    let host = "test-app.localhost";
    app.insert_sleeping_app(None, host, image).await;

    let response = app.visit(host).await;
    let (status, body) = (response.status(), response.text().await.unwrap());
    app.stop_instance(host).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Hello from the dynamically built Node application!"));
}
