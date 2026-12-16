mod common;

use common::{TestApp, TestUser, Tool, create_archive, example, missing_tools};
use mini_paas::lifecycle::delete_app;
use mini_paas::runtime::{
    docker::DockerRuntime,
    firecracker::{disk_path, disks_dir},
    mock::LocalMockRuntime,
};
use mini_paas::settings::AppSettings;
use reqwest::StatusCode;
use std::fs::read_to_string;

#[tokio::test]
async fn test_unauthenticated_deployment() {
    let Some(app) = TestApp::start(LocalMockRuntime::new()).await else {
        return;
    };
    let archive = create_archive(&[("index.js", "")]);

    let missing_header = app
        .post("/api/deploy/fail.localhost")
        .body(archive.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(missing_header.status(), StatusCode::UNAUTHORIZED);

    let bad_key = app
        .post("/api/deploy/fail.localhost")
        .bearer_auth("invalid-key-123")
        .body(archive)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_key.status(), StatusCode::UNAUTHORIZED);
}

/// Real Nixpacks build, real container. `deploy_test.rs` covers the same flow with stubs.
#[tokio::test]
async fn test_full_deployment_pipeline() {
    if missing_tools(&[Tool::Docker, Tool::Nixpacks, Tool::Mkfs]) {
        return;
    }
    let Some(app) = TestApp::start(DockerRuntime::new().unwrap()).await else {
        return;
    };
    let host = "api-test.localhost";
    let user = app.create_user(false).await;
    let package_json = read_to_string(example("node").join("package.json")).unwrap();
    let index_js = read_to_string(example("node").join("index.js")).unwrap();

    let deploy = app
        .deploy(
            &user,
            host,
            &[("package.json", &package_json), ("index.js", &index_js)],
        )
        .await;
    assert_eq!(
        deploy.status(),
        StatusCode::OK,
        "{}",
        deploy.text().await.unwrap()
    );

    let response = app.visit(host).await;
    let (status, body) = (response.status(), response.text().await.unwrap());

    let deployment = app.deployment(host).await.unwrap();
    let disk = disk_path(&disks_dir(), &deployment.image_name);
    let disk_created = disk.exists();
    delete_app(&app.state, &deployment.id).await.unwrap();

    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Hello from Node.js!"));
    assert!(disk_created, "no microVM disk at {}", disk.display());
    assert!(!disk.exists());
}

#[tokio::test]
async fn test_settings_api_only_serves_the_owner() {
    let Some(app) = TestApp::start(LocalMockRuntime::new()).await else {
        return;
    };
    let host = "settings.localhost";
    let (owner, other) = (app.create_user(false).await, app.create_user(false).await);
    app.insert_sleeping_app(Some(&owner), host, "img").await;
    let path = format!("/api/settings/{host}");
    let change = |user: &TestUser, body: &'static str| {
        app.post(&path)
            .bearer_auth(&user.api_key)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
    };

    let changed = change(&owner, r#"{"memory_mb": 256}"#).await.unwrap();
    assert_eq!(changed.status(), StatusCode::OK);
    let rejected = change(&owner, r#"{"memory_mb": 1}"#).await.unwrap();
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let forbidden = change(&other, r#"{"memory_mb": 512}"#).await.unwrap();
    assert!(!forbidden.status().is_success());

    let read = async |user: &TestUser| {
        let request = app.get(&path).bearer_auth(&user.api_key);
        request.send().await.unwrap()
    };
    let settings: AppSettings = read(&owner).await.json().await.unwrap();
    assert_eq!(settings.memory_mb, 256);
    assert_eq!(settings.start_timeout_secs, 5);
    assert!(!read(&other).await.status().is_success());
}
