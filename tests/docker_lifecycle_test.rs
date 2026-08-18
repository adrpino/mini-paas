use mini_paas::state::AppState;

#[tokio::test]
async fn test_docker_lifecycle() {
    // 1. Initialize State to get the configured runtime
    let state = AppState::new().await.expect("Failed to initialize state");

    // 2. Start a lightweight container mapping its internal port 80 to a random host port
    let image = "nginx:alpine";
    println!("Pulling/starting {}...", image);

    let (container_id, mapped_port) = state
        .runtime
        .start_app(image, "80/tcp", 128, vec![])
        .await
        .expect("Failed to start app");

    println!("✅ Container started successfully!");
    println!("ID: {}", container_id);
    println!("Mapped Port: {}", mapped_port);

    // 3. Verify it's actually running and returning a valid port
    assert!(
        mapped_port > 0,
        "Docker should have assigned a valid high port"
    );

    // 4. Teardown: Stop and remove the container
    println!("Tearing down container...");
    state
        .runtime
        .stop_app(&container_id)
        .await
        .expect("Failed to gracefully stop and remove app");

    println!("✅ Container destroyed successfully.");
}
