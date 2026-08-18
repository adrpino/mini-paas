use reqwest::Client;
use std::path::Path;
use std::time::Duration;

use mini_paas::build::build_image;
use mini_paas::state::AppState;

/// Helper to wait for the container to start accepting HTTP traffic
async fn wait_for_http(client: &reqwest::Client, port: u16) {
    let url = format!("http://127.0.0.1:{}", port);
    let mut attempts = 0;

    while attempts < 100 {
        // Max 10 seconds (100 * 100ms)
        if client.get(&url).send().await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        attempts += 1;
    }
    panic!("Container did not respond to HTTP ping within 10 seconds");
}

#[tokio::test]
async fn test_nixpacks_build_and_boot() {
    let image_name = "test_nixpacks_node_app";
    let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("node_app");

    // 1. Build the image using Nixpacks
    build_image(&fixture_path, image_name)
        .await
        .expect("Failed to build image with Nixpacks");

    // 2. Initialize the platform state to use its runtime
    let state = AppState::new()
        .await
        .expect("Failed to initialize AppState");

    // Nixpacks configures standard web apps to expose port 3000 by default if PORT is not set
    let (container_id, mapped_port) = state
        .runtime
        .start_app(image_name, "3000/tcp", 128, vec![])
        .await
        .expect("Failed to start built container");

    let client = Client::new();
    wait_for_http(&client, mapped_port).await;

    // 3. Verify the application logic
    let target_url = format!("http://127.0.0.1:{}", mapped_port);
    let response = client
        .get(&target_url)
        .send()
        .await
        .expect("Failed to send request");

    assert!(response.status().is_success(), "Expected 200 OK");
    let body = response.text().await.unwrap();
    assert!(
        body.contains("Hello from the dynamically built Node application!"),
        "Body did not match expected output"
    );

    // 4. Teardown
    state
        .runtime
        .stop_app(&container_id)
        .await
        .expect("Failed to stop container");

    // Optional: We could remove the Docker image here to keep the host clean,
    // but leaving it allows subsequent test runs to cache the build layers.
}
