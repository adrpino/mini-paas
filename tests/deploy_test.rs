//! The CLI deploy flow with stub `nixpacks` and `docker` commands.
//! Lives in its own file with a single test because it changes PATH, which is process-wide.
mod common;

use common::{TestApp, write_script};
use mini_paas::runtime::mock::LocalMockRuntime;
use reqwest::StatusCode;
use std::{
    env::{set_var, var},
    fs::{create_dir, read_to_string},
    path::Path,
    time::Duration,
};
use tempfile::tempdir;
use tokio::{join, runtime::Runtime, time::sleep};

#[test]
fn test_deploy_flow_with_stub_builder() {
    let temp = tempdir().unwrap();
    let bin = temp.path().join("bin");
    let images = temp.path().join("images");
    create_dir(&bin).unwrap();
    create_dir(&images).unwrap();

    // `nixpacks build <dir> --name <image>`: store the source as the image, like a tag update.
    write_script(
        &bin.join("nixpacks"),
        &format!(
            "cp \"$2/index.js\" \"{}/$4\"\nif grep -q slow \"$2/index.js\"; then sleep 2; fi",
            images.display()
        ),
    );
    // Disk generation is best-effort in the handler, so failing here keeps Docker out of the test.
    write_script(&bin.join("docker"), "exit 1");

    let path = format!("{}:{}", bin.display(), var("PATH").unwrap());
    // SAFETY: this is the only test in this binary and no runtime threads exist yet.
    unsafe {
        set_var("PATH", path);
        set_var("FIRECRACKER_DISKS_DIR", temp.path().join("disks"));
    }

    Runtime::new().unwrap().block_on(async {
        let Some(app) = TestApp::start(LocalMockRuntime::with_response("app is up")).await else {
            return;
        };
        create_sync_and_deploy(&app).await;
        rejected_deploy_leaves_the_owners_image_alone(&app, &images).await;
        similar_subdomains_do_not_share_an_image(&app).await;
        app_started_during_a_build_is_stopped(&app).await;
    });
}

async fn create_sync_and_deploy(app: &TestApp<LocalMockRuntime>) {
    let user = app.create_user(false).await;
    let host = "flow.localhost";

    let created = app
        .post(&format!("/api/apps/{host}"))
        .bearer_auth(&user.api_key)
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);

    let synced = app
        .post(&format!("/api/env/{host}"))
        .bearer_auth(&user.api_key)
        .header("Content-Type", "application/json")
        .body(r#"{"variables":{"TOKEN":"secret"}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(synced.status(), StatusCode::OK);

    let deployed = app.deploy(&user, host, &[("index.js", "v1")]).await;
    assert_eq!(deployed.status(), StatusCode::OK);
    assert_eq!(app.visit(host).await.text().await.unwrap(), "app is up");
    assert_eq!(app.runtime.active_instances_count().await, 1);

    // Redeploying stops the old version
    let redeployed = app.deploy(&user, host, &[("index.js", "v2")]).await;
    assert_eq!(redeployed.status(), StatusCode::OK);
    assert_eq!(app.runtime.active_instances_count().await, 0);
}

async fn rejected_deploy_leaves_the_owners_image_alone(
    app: &TestApp<LocalMockRuntime>,
    images: &Path,
) {
    let owner = app.create_user(false).await;
    let other = app.create_user(false).await;
    let host = "owned.localhost";

    let deployed = app
        .deploy(&owner, host, &[("index.js", "owner code")])
        .await;
    assert_eq!(deployed.status(), StatusCode::OK);
    let image = images.join(app.deployment(host).await.unwrap().image_name);
    assert_eq!(read_to_string(&image).unwrap(), "owner code");

    let rejected = app
        .deploy(&other, host, &[("index.js", "attacker code")])
        .await;
    assert!(!rejected.status().is_success());
    assert_eq!(read_to_string(&image).unwrap(), "owner code");
}

async fn similar_subdomains_do_not_share_an_image(app: &TestApp<LocalMockRuntime>) {
    let user = app.create_user(false).await;
    let mut images = Vec::new();
    for host in ["my.app", "my_app"] {
        let deployed = app.deploy(&user, host, &[("index.js", host)]).await;
        assert_eq!(deployed.status(), StatusCode::OK);
        images.push(app.deployment(host).await.unwrap().image_name);
    }
    assert_ne!(images[0], images[1]);
}

async fn app_started_during_a_build_is_stopped(app: &TestApp<LocalMockRuntime>) {
    let user = app.create_user(false).await;
    let host = "race.localhost";
    app.deploy(&user, host, &[("index.js", "v1")]).await;
    let before = app.runtime.active_instances_count().await;

    let (deployed, _) = join!(app.deploy(&user, host, &[("index.js", "slow v2")]), async {
        sleep(Duration::from_millis(500)).await;
        assert_eq!(app.visit(host).await.status(), StatusCode::OK);
        assert_eq!(app.runtime.active_instances_count().await, before + 1);
    });
    assert_eq!(deployed.status(), StatusCode::OK);
    assert_eq!(app.runtime.active_instances_count().await, before);
}
