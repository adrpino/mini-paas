//! The CLI deploy flow with stub `nixpacks` and `docker` commands.
//! Lives in its own file with a single test because it changes PATH, which is process-wide.
mod common;

use async_trait::async_trait;
use common::{TestApp, TestUser, write_script};
use mini_paas::{
    error::AppError,
    runtime::{AppRuntime, mock::LocalMockRuntime},
    transmogrifier::transmogrify_docker_image,
};
use reqwest::StatusCode;
use std::{
    collections::HashMap,
    env::{set_var, temp_dir, var},
    fs::{create_dir, create_dir_all, read_dir, read_to_string, write},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};
use tempfile::tempdir;
use tokio::{
    join,
    runtime::{Builder, Runtime},
    time::{sleep, timeout},
};

/// Serves the source an image was built from. Source containing "crash" exits right away, and
/// "hang" never answers.
struct StubRuntime {
    images: PathBuf,
    instances: Mutex<HashMap<String, (LocalMockRuntime, String)>>,
}

impl StubRuntime {
    fn count(&self) -> usize {
        self.instances.lock().unwrap().len()
    }
}

#[async_trait]
impl AppRuntime for StubRuntime {
    async fn start_app(
        &self,
        image_name: &str,
        container_port: &str,
        memory_limit_mb: i64,
        env_vars: Vec<String>,
    ) -> Result<(String, SocketAddr), AppError> {
        let source = read_to_string(self.images.join(image_name)).unwrap();
        let runtime = LocalMockRuntime::with_response(source.as_str());
        let (id, mut address) = runtime
            .start_app(image_name, container_port, memory_limit_mb, env_vars)
            .await?;
        if source.contains("crash") || source.contains("hang") {
            address.set_port(1); // nothing listens there
        }
        let instance = (runtime, source);
        self.instances.lock().unwrap().insert(id.clone(), instance);
        Ok((id, address))
    }

    async fn stop_app(&self, instance_id: &str) -> Result<(), AppError> {
        let instance = self.instances.lock().unwrap().remove(instance_id);
        match instance {
            Some((runtime, _)) => runtime.stop_app(instance_id).await,
            None => Ok(()),
        }
    }

    async fn is_alive(&self, instance_id: &str) -> bool {
        let instances = self.instances.lock().unwrap();
        instances
            .get(instance_id)
            .is_some_and(|(_, source)| !source.contains("crash"))
    }

    async fn logs(&self, instance_id: &str) -> Option<String> {
        let instances = self.instances.lock().unwrap();
        instances
            .get(instance_id)
            .map(|(_, source)| format!("output of {source}\n"))
    }
}

#[test]
fn test_deploy_flow_with_stub_builder() {
    let temp = tempdir().unwrap();
    let bin = temp.path().join("bin");
    let images = temp.path().join("images");
    let disks = temp.path().join("disks");
    create_dir(&bin).unwrap();
    create_dir(&images).unwrap();

    // `nixpacks build <dir> --name <image>`: store the source as the image.
    write_script(
        &bin.join("nixpacks"),
        &format!(
            "if grep -q unbuildable \"$2/index.js\"; then exit 1; fi\ncp \"$2/index.js\" \"{}/$4\"\nif grep -q slow \"$2/index.js\"; then sleep 2; fi",
            images.display()
        ),
    );
    // Lists and deletes the images stored above. Disk generation fails, but is best-effort in the
    // handler.
    write_script(
        &bin.join("docker"),
        &format!(
            "cd \"{}\"\ncase \"$1 $2\" in\n'image ls') ls | grep \"^${{4##*=}}:\"; exit 0 ;;\n'image rm') rm \"$3\" ;;\n'image prune') ;;\n'image inspect') sleep 0.5; exit 1 ;;\n*) exit 1 ;;\nesac",
            images.display()
        ),
    );

    let path = format!("{}:{}", bin.display(), var("PATH").unwrap());
    // SAFETY: this is the only test in this binary and no runtime threads exist yet.
    unsafe {
        set_var("PATH", path);
        set_var("FIRECRACKER_DISKS_DIR", &disks);
    }

    let runtime = StubRuntime {
        images: images.clone(),
        instances: Mutex::default(),
    };
    Runtime::new().unwrap().block_on(async {
        let Some(app) = TestApp::start(runtime).await else {
            return;
        };
        create_sync_and_deploy(&app).await;
        rejected_deploy_leaves_the_owners_image_alone(&app, &images).await;
        similar_subdomains_do_not_share_an_image(&app).await;
        visitors_are_served_during_a_deploy(&app).await;
        failed_version_leaves_the_current_one_alone(&app, &images).await;
        failed_first_version_leaves_nothing_behind(&app, &images).await;
        simultaneous_deploys_leave_one_version(&app, &images).await;
        deleting_an_app_deletes_its_files(&app, &images, &disks).await;
        app_deleted_during_a_build_stays_deleted(&app, &images).await;
        deploy_finishes_without_its_client(&app).await;
    });

    // With a single thread, anything that blocks it stops everything else
    Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(building_a_disk_does_not_block_the_server());
}

async fn building_a_disk_does_not_block_the_server() {
    let start = Instant::now();
    let disk = temp_dir().join("never-created.ext4");
    let (_, waited) = join!(transmogrify_docker_image("slow", &disk), async {
        sleep(Duration::from_millis(50)).await;
        start.elapsed()
    });
    assert!(start.elapsed() >= Duration::from_millis(500));
    assert!(waited < Duration::from_millis(400), "{waited:?}");
}

async fn body(app: &TestApp<StubRuntime>, host: &str) -> String {
    app.visit(host).await.text().await.unwrap()
}

async fn put_to_sleep(app: &TestApp<StubRuntime>, user: &TestUser, host: &str) {
    let id = app.deployment(host).await.unwrap().id;
    let path = format!("/panel/deployments/{id}/stop");
    assert!(app.submit(user, &path, "").await.status().is_success());
}

async fn create_sync_and_deploy(app: &TestApp<StubRuntime>) {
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
    assert_eq!(body(app, host).await, "v1");
    assert_eq!(app.runtime.count(), 1);

    // Redeploying stops the old version
    let redeployed = app.deploy(&user, host, &[("index.js", "v2")]).await;
    assert_eq!(redeployed.status(), StatusCode::OK);
    assert_eq!(app.runtime.count(), 1);
    assert_eq!(body(app, host).await, "v2");
}

async fn rejected_deploy_leaves_the_owners_image_alone(app: &TestApp<StubRuntime>, images: &Path) {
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

async fn similar_subdomains_do_not_share_an_image(app: &TestApp<StubRuntime>) {
    let user = app.create_user(false).await;
    let mut images = Vec::new();
    for host in ["my.app", "my_app"] {
        let deployed = app.deploy(&user, host, &[("index.js", host)]).await;
        assert_eq!(deployed.status(), StatusCode::OK);
        images.push(app.deployment(host).await.unwrap().image_name);
    }
    assert_ne!(images[0], images[1]);
}

async fn visitors_are_served_during_a_deploy(app: &TestApp<StubRuntime>) {
    let user = app.create_user(false).await;
    let host = "race.localhost";
    app.deploy(&user, host, &[("index.js", "v1")]).await;
    let count = app.runtime.count();
    put_to_sleep(app, &user, host).await;

    // The old version wakes up during the build, and serves until the new one has taken over
    let (deployed, _) = join!(app.deploy(&user, host, &[("index.js", "slow v2")]), async {
        sleep(Duration::from_millis(500)).await;
        assert_eq!(body(app, host).await, "v1");
        let deadline = Instant::now() + Duration::from_secs(10);
        while body(app, host).await == "v1" {
            assert!(Instant::now() < deadline, "v2 never took over");
            sleep(Duration::from_millis(5)).await;
        }
    });
    assert_eq!(deployed.status(), StatusCode::OK);
    assert_eq!(body(app, host).await, "slow v2");
    assert_eq!(app.runtime.count(), count);
}

async fn failed_version_leaves_the_current_one_alone(app: &TestApp<StubRuntime>, images: &Path) {
    let user = app.create_user(false).await;
    let host = "failing.localhost";
    app.deploy(&user, host, &[("index.js", "good")]).await;
    let settings = app
        .post(&format!("/api/settings/{host}"))
        .bearer_auth(&user.api_key)
        .json(&HashMap::from([("start_timeout_secs", 1)]))
        .send()
        .await
        .unwrap();
    assert_eq!(settings.status(), StatusCode::OK);
    let before = app.deployment(host).await.unwrap();
    let (instances, files) = (app.runtime.count(), read_dir(images).unwrap().count());

    for (source, reason) in [
        ("crash", "stopped before it answered"),
        ("hang", "did not respond"),
        ("unbuildable", "build failed"),
    ] {
        let failed = app.deploy(&user, host, &[("index.js", source)]).await;
        assert!(!failed.status().is_success(), "{source}");
        let message = failed.text().await.unwrap();
        assert!(message.contains(reason), "{message}");
        if source != "unbuildable" {
            assert!(
                message.contains(&format!("output of {source}")),
                "{message}"
            );
            assert!(message.contains("previous version stays"), "{message}");
        }

        let after = app.deployment(host).await.unwrap();
        assert_eq!(after.container_id, before.container_id, "{source}");
        assert_eq!(after.image_name, before.image_name, "{source}");
        assert_eq!(body(app, host).await, "good");
        assert_eq!(app.runtime.count(), instances, "{source}");
        assert_eq!(read_dir(images).unwrap().count(), files, "{source}");
    }

    // It can still start again, too
    put_to_sleep(app, &user, host).await;
    assert_eq!(body(app, host).await, "good");
}

async fn failed_first_version_leaves_nothing_behind(app: &TestApp<StubRuntime>, images: &Path) {
    let user = app.create_user(false).await;
    let host = "first.localhost";
    let (instances, files) = (app.runtime.count(), read_dir(images).unwrap().count());
    let failed = app.deploy(&user, host, &[("index.js", "crash")]).await;
    let message = failed.text().await.unwrap();
    assert!(!message.contains("previous version"), "{message}");
    assert_eq!(app.deployment(host).await.unwrap().status, "PENDING");
    assert_eq!(app.runtime.count(), instances);
    assert_eq!(read_dir(images).unwrap().count(), files);

    let fixed = app.deploy(&user, host, &[("index.js", "fixed")]).await;
    assert_eq!(fixed.status(), StatusCode::OK);
    assert_eq!(body(app, host).await, "fixed");
}

async fn simultaneous_deploys_leave_one_version(app: &TestApp<StubRuntime>, images: &Path) {
    let user = app.create_user(false).await;
    let host = "twice.localhost";
    let (instances, files) = (app.runtime.count(), read_dir(images).unwrap().count());
    let (first, second) = join!(
        app.deploy(&user, host, &[("index.js", "slow one")]),
        app.deploy(&user, host, &[("index.js", "slow two")])
    );
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(second.status(), StatusCode::OK);
    assert!(body(app, host).await.starts_with("slow"));
    assert_eq!(app.runtime.count(), instances + 1);
    assert_eq!(read_dir(images).unwrap().count(), files + 1);
}

async fn delete(app: &TestApp<StubRuntime>, user: &TestUser, host: &str) -> StatusCode {
    let id = app.deployment(host).await.unwrap().id;
    let path = format!("/panel/deployments/{id}/delete");
    app.submit(user, &path, "").await.status()
}

async fn deleting_an_app_deletes_its_files(
    app: &TestApp<StubRuntime>,
    images: &Path,
    disks: &Path,
) {
    let user = app.create_user(false).await;
    let host = "delete.localhost";
    app.deploy(&user, host, &[("index.js", "v1")]).await;
    assert_eq!(app.visit(host).await.status(), StatusCode::OK);
    let instances = app.runtime.count();
    let image = app.deployment(host).await.unwrap().image_name;
    create_dir_all(disks).unwrap();
    write(disks.join(format!("{}.ext4", image.replace(':', "_"))), "").unwrap();

    assert_eq!(delete(app, &user, host).await, StatusCode::OK);
    assert!(app.deployment(host).await.is_none());
    assert!(!images.join(image).exists());
    assert_eq!(read_dir(disks).unwrap().count(), 0);
    assert_eq!(app.runtime.count(), instances - 1);
}

async fn app_deleted_during_a_build_stays_deleted(app: &TestApp<StubRuntime>, images: &Path) {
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

async fn deploy_finishes_without_its_client(app: &TestApp<StubRuntime>) {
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
