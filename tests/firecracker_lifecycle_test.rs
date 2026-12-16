mod common;

use axum::{Router, http::StatusCode, routing::any};
use common::{Tool, kernel_path, missing_image, missing_tools, write_script};
use mini_paas::runtime::AppRuntime;
use mini_paas::runtime::firecracker::{
    FirecrackerRuntime, find_firecracker_binary, format_kernel_boot_args, is_kvm_available,
    sanitize_disk_name,
};
use mini_paas::runtime::network::NetworkMode;
use mini_paas::transmogrifier::transmogrify_docker_image;
use reqwest::get;
use std::fs::write;
use std::path::PathBuf;
use std::time::Duration;
use tempfile::tempdir;
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::time::sleep;

#[test]
fn test_pure_format_kernel_boot_args() {
    let base = "console=ttyS0 reboot=k panic=1";
    let envs = vec![
        "NODE_ENV=production".to_string(),
        "PORT=8080".to_string(),
        "   ".to_string(), // should ignore empty
    ];
    let res = format_kernel_boot_args(base, &envs);
    assert_eq!(
        res,
        "console=ttyS0 reboot=k panic=1 NODE_ENV=production PORT=8080"
    );
}

#[test]
fn test_pure_sanitize_disk_name() {
    assert_eq!(
        sanitize_disk_name("registry.gitlab.com/user/app:v1.0.0"),
        "registry_gitlab_com_user_app_v1_0_0"
    );
    assert_eq!(sanitize_disk_name("simple-app-name"), "simple-app-name");
    assert_eq!(
        sanitize_disk_name("my/nested/image:latest"),
        "my_nested_image_latest"
    );
    assert_eq!(
        sanitize_disk_name("app@sha256:1234567890"),
        "app_sha256_1234567890"
    );
}

#[test]
fn test_format_kernel_boot_args_edge_cases() {
    let base = "console=ttyS0";
    let envs = vec![
        "KEY=VAL".to_string(),
        "".to_string(),
        "   ".to_string(),
        "URL=http://127.0.0.1:8080/api".to_string(),
    ];
    let res = format_kernel_boot_args(base, &envs);
    assert_eq!(res, "console=ttyS0 KEY=VAL URL=http://127.0.0.1:8080/api");
}

#[tokio::test]
async fn test_firecracker_missing_disk_returns_clear_error() {
    let temp = tempdir().unwrap();
    let fc_bin = PathBuf::from("/usr/bin/firecracker");
    let kernel = PathBuf::from("/tmp/vmlinux");
    let disks = temp.path().join("disks");
    let sockets = temp.path().join("sockets");

    let runtime = FirecrackerRuntime::with_config(
        fc_bin,
        kernel,
        disks,
        sockets,
        NetworkMode::UserSpaceSlirp,
    )
    .unwrap();

    // If KVM is available, this should fail because the disk file does not exist
    if is_kvm_available() {
        let result = runtime
            .start_app("missing-disk-app", "3000/tcp", 128, vec![])
            .await;
        assert!(result.is_err());
        let err = result.err().unwrap().0;
        assert!(err.contains("Rootfs disk not found") || err.contains("Transmogrify"));
    }
}

#[test]
fn test_firecracker_runtime_directory_creation() {
    let temp = tempdir().unwrap();
    let fc_bin = PathBuf::from("/usr/bin/firecracker");
    let kernel = PathBuf::from("/tmp/vmlinux");
    let disks = temp.path().join("disks");
    let sockets = temp.path().join("sockets");

    let runtime = FirecrackerRuntime::with_config(
        fc_bin,
        kernel,
        disks.clone(),
        sockets.clone(),
        NetworkMode::UserSpaceSlirp,
    );
    assert!(
        runtime.is_ok(),
        "with_config should succeed and create directories"
    );

    assert!(disks.exists(), "disks directory should be created");
    assert!(sockets.exists(), "sockets directory should be created");
}

#[tokio::test]
async fn test_firecracker_start_fails_gracefully_when_kvm_missing() {
    if is_kvm_available() {
        println!("ℹ️ KVM is available on this host; skipping missing KVM test.");
        return;
    }

    let temp = tempdir().unwrap();
    let fc_bin = PathBuf::from("/usr/bin/firecracker");
    let kernel = PathBuf::from("/tmp/vmlinux");
    let disks = temp.path().join("disks");
    let sockets = temp.path().join("sockets");

    let runtime = FirecrackerRuntime::with_config(
        fc_bin,
        kernel,
        disks,
        sockets,
        NetworkMode::UserSpaceSlirp,
    )
    .unwrap();

    let result = runtime.start_app("my-app", "3000/tcp", 128, vec![]).await;
    assert!(
        result.is_err(),
        "start_app must return an error when KVM is not available"
    );

    let err_msg = result.err().unwrap().0;
    assert!(
        err_msg.contains("/dev/kvm") || err_msg.contains("virtualization"),
        "Error message should mention KVM: {}",
        err_msg
    );
}

/// Boots an app image the way a deploy does and checks that the guest is still alive afterwards.
/// A guest that panics makes Firecracker exit, which closes its API socket.
async fn assert_app_image_boots(network_mode: NetworkMode) {
    let image = "alpine:latest";
    if missing_tools(&[Tool::Docker, Tool::Mkfs, Tool::Kvm, Tool::Firecracker])
        || missing_image(image)
    {
        return;
    }
    let temp = tempdir().unwrap();
    let disks = temp.path().join("disks");
    let sockets = temp.path().join("sockets");
    let runtime = FirecrackerRuntime::with_config(
        find_firecracker_binary().unwrap(),
        kernel_path(),
        disks.clone(),
        sockets.clone(),
        network_mode,
    )
    .unwrap();
    let disk = disks.join(format!("{}.ext4", sanitize_disk_name(image)));
    transmogrify_docker_image(image, &disk).await.unwrap();

    let (id, _) = runtime
        .start_app(image, "3000/tcp", 128, vec![])
        .await
        .unwrap();
    sleep(Duration::from_secs(5)).await;
    let alive = UnixStream::connect(sockets.join(format!("{id}.socket")))
        .await
        .is_ok();
    runtime.stop_app(&id).await.unwrap();
    assert!(alive, "the microVM shut down right after booting");
}

#[tokio::test]
#[ignore = "known bug: boots with init=/init, but app disks have no /init, so the kernel panics"]
async fn test_app_image_boots() {
    assert_app_image_boots(NetworkMode::Disabled).await;
}

#[tokio::test]
#[ignore = "known bug: the default slirp mode never creates the network device it attaches"]
async fn test_app_image_boots_with_default_network() {
    assert_app_image_boots(NetworkMode::default()).await;
}

/// The proxy forwards to 127.0.0.1:<returned port>, so that port must belong to the microVM.
#[tokio::test]
#[ignore = "known bug: returns the guest's port number, which is not reachable on the host"]
async fn test_returned_port_is_not_another_host_service() {
    if missing_tools(&[Tool::Kvm]) {
        return;
    }
    let temp = tempdir().unwrap();

    // Stub Firecracker: the test serves the API socket and accepts every call.
    let api_socket = temp.path().join("api.sock");
    let api = UnixListener::bind(&api_socket).unwrap();
    let api_app = Router::new().fallback(any(|| async { StatusCode::NO_CONTENT }));
    tokio::spawn(async move { axum::serve(api, api_app).await.unwrap() });
    let binary = temp.path().join("firecracker");
    write_script(
        &binary,
        &format!("ln -s '{}' \"$2\"\nexec sleep 30", api_socket.display()),
    );

    // An unrelated host service that happens to use the guest app's port number.
    let unrelated = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let guest_port = unrelated.local_addr().unwrap().port();
    let unrelated_app = Router::new().fallback(any(|| async { "unrelated host service" }));
    tokio::spawn(async move { axum::serve(unrelated, unrelated_app).await.unwrap() });

    let disks = temp.path().join("disks");
    let runtime = FirecrackerRuntime::with_config(
        binary,
        temp.path().join("vmlinux"),
        disks.clone(),
        temp.path().join("sockets"),
        NetworkMode::Disabled,
    )
    .unwrap();
    write(disks.join("img.ext4"), "").unwrap();
    let (id, port) = runtime
        .start_app("img", &format!("{guest_port}/tcp"), 128, vec![])
        .await
        .unwrap();
    runtime.stop_app(&id).await.unwrap();

    let body = match get(format!("http://127.0.0.1:{port}")).await {
        Ok(response) => response.text().await.unwrap(),
        Err(_) => String::new(),
    };
    assert_ne!(body, "unrelated host service");
}
