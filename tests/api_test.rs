mod common;
use common::{create_test_archive, run_full_router, teardown_test_container};

#[tokio::test]
async fn test_unauthenticated_deployment() {
    let (port, _) = run_full_router().await;
    let subdomain = "fail.localhost";
    let client = reqwest::Client::new();
    let archive_bytes = create_test_archive();
    let deploy_url = format!("http://127.0.0.1:{}/api/deploy/{}", port, subdomain);

    // 1. Missing Header
    let deploy_response = client
        .post(&deploy_url)
        .body(archive_bytes.clone())
        .send()
        .await
        .expect("Failed to send deploy request");

    assert_eq!(
        deploy_response.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "Missing header did not return 401"
    );

    // 2. Bad Key
    let deploy_response_bad_key = client
        .post(&deploy_url)
        .header("Authorization", "Bearer invalid-key-123")
        .body(archive_bytes)
        .send()
        .await
        .expect("Failed to send deploy request");

    assert_eq!(
        deploy_response_bad_key.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "Bad key did not return 401"
    );
}

#[tokio::test]
async fn test_full_deployment_pipeline() {
    let (port, state) = run_full_router().await;
    let subdomain = "api-test.localhost";
    let client = reqwest::Client::new();

    // 1. Upload Archive
    let archive_bytes = create_test_archive();
    let deploy_url = format!("http://127.0.0.1:{}/api/deploy/{}", port, subdomain);
    println!("🚀 Uploading code to {}", deploy_url);

    let deploy_response = client
        .post(&deploy_url)
        .header("Authorization", "Bearer test-api-key")
        .body(archive_bytes)
        .send()
        .await
        .expect("Failed to send deploy request");

    let deploy_status = deploy_response.status();
    let deploy_body = deploy_response.text().await.unwrap();
    assert!(
        deploy_status.is_success(),
        "Deploy failed: {} - {}",
        deploy_status,
        deploy_body
    );
    println!("✅ Deploy succeeded!");

    // 2. Query the App (Triggers Cold Start)
    let app_url = format!("http://127.0.0.1:{}/", port);
    println!("🌐 Querying app at {} with Host: {}", app_url, subdomain);

    let app_response = client
        .get(&app_url)
        .header("Host", subdomain)
        .send()
        .await
        .expect("Failed to query app");

    let app_status = app_response.status();
    let app_body = app_response.text().await.unwrap();

    // 3. Assertions (Wrapped in a block so we can teardown safely)
    let test_result = std::panic::catch_unwind(|| {
        assert!(app_status.is_success(), "App query failed: {}", app_status);
        assert!(
            app_body.contains("Hello from automated API test!"),
            "App body mismatch: {}",
            app_body
        );
    });

    // 4. Teardown GUARANTEED
    teardown_test_container(&state, subdomain).await;

    // Re-throw panic if the assertions failed
    if let Err(e) = test_result {
        std::panic::resume_unwind(e);
    }

    println!("🎉 End-to-end deployment pipeline test passed!");
}
