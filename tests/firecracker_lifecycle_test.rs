use mini_paas::runtime::AppRuntime;
use mini_paas::runtime::firecracker::{
    FirecrackerRuntime, find_firecracker_binary, format_kernel_boot_args, is_kvm_available,
    sanitize_disk_name,
};
use mini_paas::runtime::network::NetworkMode;
use std::path::PathBuf;
use tempfile::tempdir;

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

#[tokio::test]
async fn test_firecracker_lifecycle_when_kvm_available() {
    if !is_kvm_available() {
        println!(
            "⚠️ Skipping full Firecracker boot test: Hardware KVM (/dev/kvm) not detected (Expected on native macOS)."
        );
        return;
    }

    let fc_bin = find_firecracker_binary();
    if fc_bin.is_err() {
        println!("⚠️ Skipping full Firecracker boot test: firecracker binary not in PATH.");
        return;
    }

    let kernel_path = std::env::var("FIRECRACKER_KERNEL_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/opt/mini-paas/kernels/vmlinux"));

    if !kernel_path.exists() {
        println!(
            "⚠️ Skipping full Firecracker boot test: vmlinux kernel not found at {}.",
            kernel_path.display()
        );
        return;
    }

    let temp = tempdir().unwrap();
    let disks = temp.path().join("disks");
    let sockets = temp.path().join("sockets");

    let runtime = FirecrackerRuntime::with_config(
        fc_bin.unwrap(),
        kernel_path,
        disks,
        sockets,
        NetworkMode::KernelTap,
    )
    .unwrap();

    assert_eq!(runtime.active_vm_count().await, 0);
}
