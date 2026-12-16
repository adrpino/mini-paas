use mini_paas::runtime::{AppRuntime, mock::LocalMockRuntime};
use reqwest::Client;

#[tokio::test]
async fn test_mock_runtime_direct_lifecycle() {
    let runtime = LocalMockRuntime::new();

    assert_eq!(runtime.active_instances_count().await, 0);

    // 1. Start a mock application instance
    let (instance_id, address) = runtime
        .start_app("mock-image:latest", "3000/tcp", 128, vec![])
        .await
        .expect("Failed to start mock app");

    assert!(address.port() > 0, "Expected a valid assigned port");
    assert!(runtime.is_running(&instance_id).await);
    assert_eq!(runtime.active_instances_count().await, 1);

    // 2. Send an HTTP request to the running mock instance
    let client = Client::new();
    let res = client
        .get(format!("http://{}/test-path", address))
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

    let (instance_id, address) = runtime
        .start_app("my-custom-service:v1", "8080/tcp", 256, vec![])
        .await
        .expect("Failed to start mock app with custom response");

    let client = Client::new();
    let res = client
        .get(format!("http://{}", address))
        .send()
        .await
        .expect("Failed to reach mock instance");

    assert_eq!(res.status(), reqwest::StatusCode::OK);
    let body = res.text().await.unwrap();
    assert_eq!(body, custom_body);

    runtime.stop_app(&instance_id).await.unwrap();
}
