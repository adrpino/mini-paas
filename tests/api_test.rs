mod common;

use common::{TestApp, Tool, create_archive, missing_tools, node_fixture};
use mini_paas::runtime::{docker::DockerRuntime, mock::LocalMockRuntime};
use reqwest::StatusCode;
use std::{
    env::{temp_dir, var},
    fs::{read_to_string, remove_file},
    path::PathBuf,
};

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
    let package_json = read_to_string(node_fixture().join("package.json")).unwrap();
    let index_js = read_to_string(node_fixture().join("index.js")).unwrap();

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
    app.stop_instance(host).await;

    let image = app.deployment(host).await.unwrap().image_name;
    let disks = var("FIRECRACKER_DISKS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| temp_dir().join("mini-paas").join("disks"));
    let disk = disks.join(format!("{image}.ext4"));
    let disk_created = disk.exists();
    let _ = remove_file(&disk);

    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Hello from the dynamically built Node application!"));
    assert!(disk_created, "no microVM disk at {}", disk.display());
}
