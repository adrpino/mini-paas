//! The CLI deploy flow with stub `nixpacks` and `docker` commands.
//! Lives in its own file with a single test because it changes PATH, which is process-wide.
mod common;

use common::{TestApp, TestUser, write_script};
use mini_paas::runtime::mock::LocalMockRuntime;
use reqwest::StatusCode;
use std::{
    env::{set_var, temp_dir, var},
    fs::{create_dir, create_dir_all, read_dir, read_to_string, write},
    path::Path,
    time::Duration,
};
use tempfile::tempdir;
use tokio::{
    join,
    runtime::Runtime,
    time::{sleep, timeout},
};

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
    // Deletes the images stored above. Disk generation fails, but is best-effort in the handler.
    write_script(
        &bin.join("docker"),
        &format!(
            "case \"$1 $2\" in\n'image rm') rm \"{}/$3\" ;;\n'image prune') ;;\n*) exit 1 ;;\nesac",
            images.display()
        ),
    );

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
        deleting_an_app_deletes_its_files(&app, &images, &temp.path().join("disks")).await;
        app_deleted_during_a_build_stays_deleted(&app, &images).await;
        deploy_finishes_without_its_client(&app).await;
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

async fn delete(app: &TestApp<LocalMockRuntime>, user: &TestUser, host: &str) -> StatusCode {
    let id = app.deployment(host).await.unwrap().id;
    let path = format!("/panel/deployments/{id}/delete");
    app.submit(user, &path, "").await.status()
}

async fn deleting_an_app_deletes_its_files(
    app: &TestApp<LocalMockRuntime>,
    images: &Path,
    disks: &Path,
) {
    let user = app.create_user(false).await;
    let host = "delete.localhost";
    app.deploy(&user, host, &[("index.js", "v1")]).await;
    assert_eq!(app.visit(host).await.status(), StatusCode::OK);
    let instances = app.runtime.active_instances_count().await;
    let image = app.deployment(host).await.unwrap().image_name;
    create_dir_all(disks).unwrap();
    write(disks.join(format!("{image}.ext4")), "").unwrap();

    assert_eq!(delete(app, &user, host).await, StatusCode::OK);
    assert!(app.deployment(host).await.is_none());
    assert!(!images.join(image).exists());
    assert_eq!(read_dir(disks).unwrap().count(), 0);
    assert_eq!(app.runtime.active_instances_count().await, instances - 1);
}

async fn app_deleted_during_a_build_stays_deleted(app: &TestApp<LocalMockRuntime>, images: &Path) {
    let user = app.create_user(false).await;
    let host = "gone.localhost";
    let before = read_dir(images).unwrap().count();
    let (deployed, _) = join!(app.deploy(&user, host, &[("index.js", "slow v1")]), async {
        sleep(Duration::from_millis(500)).await;
        assert_eq!(delete(app, &user, host).await, StatusCode::OK);
    });
    assert!(!deployed.status().is_success());
    assert!(app.deployment(host).await.is_none());
    assert_eq!(read_dir(images).unwrap().count(), before);
}

async fn deploy_finishes_without_its_client(app: &TestApp<LocalMockRuntime>) {
    let user = app.create_user(false).await;
    let host = "offline.localhost";
    let files = [("index.js", "slow marker-of-the-offline-test")];
    let deploy = app.deploy(&user, host, &files);
    assert!(timeout(Duration::from_millis(500), deploy).await.is_err());
    assert_eq!(uploads_containing("marker-of-the-offline-test"), 1);

    sleep(Duration::from_secs(3)).await;
    assert_ne!(app.deployment(host).await.unwrap().image_name, "none");
    assert_eq!(uploads_containing("marker-of-the-offline-test"), 0);
}

/// Counts the temporary deploy directories with this text, as other servers may have their own.
fn uploads_containing(text: &str) -> usize {
    read_dir(temp_dir())
        .unwrap()
        .flatten()
        .filter(|entry| {
            read_to_string(entry.path().join("source/index.js")).is_ok_and(|s| s.contains(text))
        })
        .count()
}
