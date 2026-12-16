mod common;

use common::{Tool, command_succeeds, example, missing_image, missing_tools};
use mini_paas::{
    build::build_image,
    proxy::wait_for_http,
    runtime::{AppRuntime, docker::DockerRuntime},
};
use reqwest::{Client, get};
use std::{fs::write, process::Command, time::Duration};
use tempfile::tempdir;
use tokio::time::{sleep, timeout};

/// Boots the image, fetches its index page, and removes the container.
async fn fetch_index(image: &str, container_port: &str) -> String {
    let runtime = DockerRuntime::new().unwrap();
    let (id, address) = runtime
        .start_app(image, container_port, 128, vec![])
        .await
        .unwrap();
    let ready = wait_for_http(&Client::new(), address, Duration::from_secs(10)).await;
    let body = match get(format!("http://{address}")).await {
        Ok(response) => response.text().await.unwrap_or_default(),
        Err(_) => String::new(),
    };
    runtime.stop_app(&id).await.unwrap();
    ready.unwrap();
    body
}

#[tokio::test]
async fn test_docker_lifecycle() {
    // The runtime drops all capabilities, so use an image that runs unprivileged.
    let image = "nginxinc/nginx-unprivileged:alpine";
    if missing_tools(&[Tool::Docker]) || missing_image(image) {
        return;
    }
    assert!(fetch_index(image, "8080/tcp").await.contains("nginx"));
}

#[tokio::test]
async fn test_nixpacks_build_and_boot() {
    if missing_tools(&[Tool::Docker, Tool::Nixpacks]) {
        return;
    }
    let image = "test_nixpacks_node_app";
    build_image(&example("node"), image).await.unwrap();
    assert!(
        fetch_index(image, "3000/tcp")
            .await
            .contains("Hello from Node.js!")
    );
}

/// Builds an Alpine image that runs `cmd` (in Dockerfile syntax).
fn build_alpine_image(name: &str, cmd: &str) {
    let dir = tempdir().unwrap();
    write(
        dir.path().join("Dockerfile"),
        format!("FROM alpine:latest\nCMD {cmd}\n"),
    )
    .unwrap();
    let context = dir.path().to_str().unwrap();
    assert!(command_succeeds(
        "docker",
        &["build", "-q", "-t", name, context]
    ));
}

#[tokio::test]
async fn test_container_that_cannot_start_is_removed() {
    if missing_tools(&[Tool::Docker]) || missing_image("alpine:latest") {
        return;
    }
    let image = "paas_test_bad_command";
    build_alpine_image(image, r#"["/missing"]"#);
    let runtime = DockerRuntime::new().unwrap();
    let started = runtime.start_app(image, "3000/tcp", 128, vec![]).await;
    assert!(started.is_err());

    let filter = format!("ancestor={image}");
    let containers = Command::new("docker")
        .args(["ps", "-aq", "--filter", &filter])
        .output()
        .unwrap();
    assert!(containers.status.success());
    assert_eq!(String::from_utf8_lossy(&containers.stdout), "");
}

#[tokio::test]
async fn test_crashed_container_is_noticed_and_its_logs_are_readable() {
    if missing_tools(&[Tool::Docker]) || missing_image("alpine:latest") {
        return;
    }
    let image = "paas_test_crash";
    build_alpine_image(image, "sleep 1; echo out; echo err >&2; exit 1");
    let runtime = DockerRuntime::new().unwrap();
    let (id, _) = runtime
        .start_app(image, "3000/tcp", 128, vec![])
        .await
        .unwrap();
    let crash = async {
        while runtime.is_alive(&id).await {
            sleep(Duration::from_millis(50)).await;
        }
    };
    let crashed = timeout(Duration::from_secs(10), crash).await;
    let logs = runtime.logs(&id).await;
    runtime.stop_app(&id).await.unwrap();
    crashed.expect("a crashed container still counts as running");
    let logs = logs.unwrap();
    assert!(logs.contains("out\n") && logs.contains("err\n"), "{logs}");

    // Once it is gone, stopping it again is not a failure
    runtime.stop_app(&id).await.unwrap();
    assert!(!runtime.is_alive(&id).await);
    assert_eq!(runtime.logs(&id).await, None);
}
