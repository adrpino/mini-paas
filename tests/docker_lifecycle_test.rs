mod common;

use common::{Tool, missing_image, missing_tools, node_fixture};
use mini_paas::{
    build::build_image,
    proxy::wait_for_http,
    runtime::{AppRuntime, docker::DockerRuntime},
};
use reqwest::{Client, get};
use std::time::Duration;

/// Boots the image, fetches its index page, and removes the container.
async fn fetch_index(image: &str, container_port: &str) -> String {
    let runtime = DockerRuntime::new().unwrap();
    let (id, port) = runtime
        .start_app(image, container_port, 128, vec![])
        .await
        .unwrap();
    let ready = wait_for_http(&Client::new(), "127.0.0.1", port, Duration::from_secs(10)).await;
    let body = match get(format!("http://127.0.0.1:{port}")).await {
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
    build_image(&node_fixture(), image).await.unwrap();
    assert!(
        fetch_index(image, "3000/tcp")
            .await
            .contains("Hello from the dynamically built Node application!")
    );
}
