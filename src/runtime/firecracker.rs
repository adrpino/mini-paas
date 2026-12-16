use async_trait::async_trait;
use firecracker_client::api::types::{
    BootSource, Drive, DriveCacheType, DriveIoEngine, MachineConfiguration, NetworkInterface,
};
use firecracker_client::sdk::VmBuilder;
use std::collections::HashMap;
use std::fs::{create_dir_all, read_dir, remove_file};
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Child;
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use super::AppRuntime;
use super::guest::{INIT_PATH, write_env_disk};
use super::network::{NetworkLease, NetworkPool};
use crate::error::AppError;
use crate::logs::{LogBuffer, without_exit_report};

/// Pure function: Checks whether Linux KVM hardware virtualization (/dev/kvm) is present and accessible.
pub fn is_kvm_available() -> bool {
    Path::new("/dev/kvm").exists()
}

/// Pure function: Sanitizes an OCI image name into a safe, flat filename for `.ext4` rootfs disks.
pub fn sanitize_disk_name(image_name: &str) -> String {
    image_name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Where the disks that microVMs boot from are stored.
pub fn disks_dir() -> PathBuf {
    std::env::var("FIRECRACKER_DISKS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("mini-paas").join("disks"))
}

/// Pure function: Locates the disk generated from an image.
pub fn disk_path(disks_dir: &Path, image_name: &str) -> PathBuf {
    disks_dir.join(format!("{}.ext4", sanitize_disk_name(image_name)))
}

/// Deletes the disks generated from any version of an image, including unfinished ones from
/// interrupted deploys, except that of the version to keep.
pub fn remove_disks(
    disks_dir: &Path,
    image_repository: &str,
    keep: Option<&str>,
) -> Result<(), AppError> {
    let repository = sanitize_disk_name(image_repository);
    let kept_path = keep.map(|image| disk_path(disks_dir, image));
    let is_unused = |path: &Path| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let rest = name.strip_prefix(&repository);
        rest.is_some_and(|rest| rest.starts_with(['.', '_'])) && kept_path.as_deref() != Some(path)
    };
    let entries = match read_dir(disks_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(AppError(format!(
                "Failed to read {}: {e}",
                disks_dir.display()
            )));
        }
    };
    for entry in entries.flatten() {
        if is_unused(&entry.path())
            && let Err(e) = remove_file(entry.path())
            && e.kind() != ErrorKind::NotFound
        {
            return Err(AppError(format!(
                "Failed to delete {}: {e}",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

/// Searches for the `firecracker` binary across system PATH and custom environment variables.
pub fn find_firecracker_binary() -> Result<PathBuf, AppError> {
    if let Ok(custom_path) = std::env::var("FIRECRACKER_BIN") {
        let path = PathBuf::from(custom_path);
        if path.is_file() {
            return Ok(path);
        }
    }

    let candidates = [
        "firecracker",
        "/usr/local/bin/firecracker",
        "/usr/bin/firecracker",
        "/opt/firecracker/firecracker",
    ];

    for candidate in candidates {
        let path = PathBuf::from(candidate);
        if path.is_absolute() && path.is_file() {
            return Ok(path);
        }

        if !candidate.contains('/') {
            let output = Command::new("which").arg(candidate).output();
            if let Ok(out) = output
                && out.status.success()
            {
                let resolved = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !resolved.is_empty() {
                    return Ok(PathBuf::from(resolved));
                }
            }
        }
    }

    Err(AppError(
        "Could not find 'firecracker' binary in PATH. \
        Ensure Firecracker is installed or set FIRECRACKER_BIN."
            .to_string(),
    ))
}

/// Files a microVM needs while it exists. Deleted on drop, including when a boot step fails.
#[derive(Debug)]
struct InstanceFiles {
    socket: PathBuf,
    env_disk: PathBuf,
}

impl Drop for InstanceFiles {
    fn drop(&mut self) {
        let _ = remove_file(&self.socket);
        let _ = remove_file(&self.env_disk);
    }
}

#[derive(Debug)]
struct ActiveMicroVm {
    process: Child,
    logs: LogBuffer,
    _files: InstanceFiles,
    /// Declared after the process, so the device is only offered again once the VM is gone.
    _network: NetworkLease,
}

/// Pure function: Describes a virtio disk backed by a file on the host.
fn drive(id: &str, path: &Path, is_root_device: bool, is_read_only: bool) -> Drive {
    Drive {
        drive_id: id.into(),
        path_on_host: Some(path.to_string_lossy().to_string()),
        is_root_device,
        is_read_only: Some(is_read_only),
        partuuid: None,
        rate_limiter: None,
        cache_type: DriveCacheType::Unsafe,
        io_engine: DriveIoEngine::Sync,
        socket: None,
    }
}

/// Firecracker microVM execution engine managing isolated guest Linux kernels over UNIX domain sockets.
pub struct FirecrackerRuntime {
    firecracker_bin: PathBuf,
    kernel_path: PathBuf,
    disks_dir: PathBuf,
    sockets_dir: PathBuf,
    network: NetworkPool,
    active_vms: Arc<Mutex<HashMap<String, ActiveMicroVm>>>,
}

impl FirecrackerRuntime {
    /// Creates a new FirecrackerRuntime with auto-discovered paths or environment overrides.
    pub fn new() -> Result<Self, AppError> {
        let firecracker_bin =
            find_firecracker_binary().unwrap_or_else(|_| PathBuf::from("firecracker"));

        let kernel_path = std::env::var("FIRECRACKER_KERNEL_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/opt/mini-paas/kernels/vmlinux"));

        let sockets_dir = std::env::var("FIRECRACKER_SOCKETS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("mini-paas").join("sockets"));

        Self::with_config(
            firecracker_bin,
            kernel_path,
            disks_dir(),
            sockets_dir,
            NetworkPool::default(),
        )
    }

    /// Creates a FirecrackerRuntime with custom explicit paths (useful for tests).
    #[allow(dead_code)]
    pub fn with_config(
        firecracker_bin: PathBuf,
        kernel_path: PathBuf,
        disks_dir: PathBuf,
        sockets_dir: PathBuf,
        network: NetworkPool,
    ) -> Result<Self, AppError> {
        create_dir_all(&disks_dir).map_err(|e| {
            AppError(format!(
                "Failed to create disks directory {}: {}",
                disks_dir.display(),
                e
            ))
        })?;

        create_dir_all(&sockets_dir).map_err(|e| {
            AppError(format!(
                "Failed to create sockets directory {}: {}",
                sockets_dir.display(),
                e
            ))
        })?;

        Ok(Self {
            firecracker_bin,
            kernel_path,
            disks_dir,
            sockets_dir,
            network,
            active_vms: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Returns the number of currently active microVM instances.
    #[allow(dead_code)]
    pub async fn active_vm_count(&self) -> usize {
        let guard = self.active_vms.lock().await;
        guard.len()
    }
}

#[async_trait]
impl AppRuntime for FirecrackerRuntime {
    async fn start_app(
        &self,
        image_name: &str,
        container_port: &str,
        memory_limit_mb: i64,
        env_vars: Vec<String>,
    ) -> Result<(String, SocketAddr), AppError> {
        // 1. Check KVM hardware virtualization
        if !is_kvm_available() {
            return Err(AppError(
                "Hardware virtualization (/dev/kvm) is not available on this host. \
                Firecracker requires a Linux host with KVM enabled."
                    .to_string(),
            ));
        }

        let guest_port: u16 = container_port
            .split('/')
            .next()
            .and_then(|port| port.parse().ok())
            .ok_or_else(|| AppError(format!("Invalid container port: {container_port}")))?;

        let instance_id = format!("fc-{}", Uuid::new_v4());

        // 2. Locate the ext4 rootfs disk
        let disk_path = disk_path(&self.disks_dir, image_name);

        if !disk_path.exists() {
            return Err(AppError(format!(
                "Rootfs disk not found for image '{}' at {}. Transmogrify the image first.",
                image_name,
                disk_path.display()
            )));
        }

        // 3. Reserve a network device and hand over the environment
        let network = self.network.lease()?;
        let slot = network.slot;
        let files = InstanceFiles {
            socket: self.sockets_dir.join(format!("{instance_id}.socket")),
            env_disk: self.sockets_dir.join(format!("{instance_id}.env")),
        };
        write_env_disk(&files.env_disk, &env_vars)?;

        // 4. Spawn the Firecracker process. Its output is the guest's console.
        let mut process = tokio::process::Command::new(&self.firecracker_bin)
            .arg("--api-sock")
            .arg(&files.socket)
            .args(["--level", "Error"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true) // Do not orphan the process if a later boot step fails
            .spawn()
            .map_err(|e| AppError(format!("Failed to spawn firecracker process: {}", e)))?;
        let logs = LogBuffer::default();
        if let Some(stdout) = process.stdout.take() {
            logs.capture(stdout);
        }
        if let Some(stderr) = process.stderr.take() {
            logs.capture(stderr);
        }

        // 5. Wait for the UNIX domain socket to be ready
        let wait_for_socket = async {
            while !files.socket.exists() {
                sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(Duration::from_secs(1), wait_for_socket)
            .await
            .map_err(|_| {
                AppError(format!(
                    "Firecracker daemon did not create socket at {} within 1 second",
                    files.socket.display()
                ))
            })?;

        // 6. Configure and boot the microVM via SDK
        // The kernel stays silent until the init script lets its errors, such as running out of
        // memory, into the app's log
        let boot_args = format!(
            "console=ttyS0 loglevel=1 reboot=k panic=-1 pci=off i8042.noaux i8042.nomux i8042.dumbkbd \
            init={INIT_PATH} {}",
            slot.kernel_ip_arg()
        );
        VmBuilder::new(&files.socket)
            .boot_source(BootSource {
                kernel_image_path: self.kernel_path.to_string_lossy().to_string(),
                boot_args: Some(boot_args),
                initrd_path: None,
            })
            .machine_config(MachineConfiguration {
                vcpu_count: NonZeroU64::new(1).expect("1 is non-zero"),
                mem_size_mib: memory_limit_mb,
                smt: false,
                track_dirty_pages: false,
                cpu_template: None,
                huge_pages: None,
            })
            .drive(drive("rootfs", &disk_path, true, false))
            .drive(drive("env", &files.env_disk, false, true))
            .network_interface(NetworkInterface {
                iface_id: "eth0".to_string(),
                host_dev_name: slot.tap_name(),
                guest_mac: Some(slot.guest_mac()),
                rx_rate_limiter: None,
                tx_rate_limiter: None,
            })
            .start()
            .await
            .map_err(|e| {
                AppError(format!(
                    "Failed to configure and boot Firecracker microVM: {}",
                    e
                ))
            })?;

        // Firecracker has it open by now, so the secrets need not stay on the host's disk
        let _ = remove_file(&files.env_disk);

        self.active_vms.lock().await.insert(
            instance_id.clone(),
            ActiveMicroVm {
                process,
                logs,
                _files: files,
                _network: network,
            },
        );

        let address = SocketAddr::from((slot.guest_ip(), guest_port));
        println!("🚀 [FIRECRACKER RUNTIME] Booted microVM {instance_id} at {address}");
        Ok((instance_id, address))
    }

    async fn stop_app(&self, instance_id: &str) -> Result<(), AppError> {
        let vm = self.active_vms.lock().await.remove(instance_id);
        if let Some(mut vm) = vm {
            let _ = vm.process.kill().await;
            println!("🛑 [FIRECRACKER RUNTIME] Destroyed microVM {}", instance_id);
        }
        Ok(())
    }

    /// A microVM shuts down when its app exits, and none survive a restart of the server.
    async fn is_alive(&self, instance_id: &str) -> bool {
        let mut vms = self.active_vms.lock().await;
        vms.get_mut(instance_id)
            .is_some_and(|vm| matches!(vm.process.try_wait(), Ok(None)))
    }

    async fn logs(&self, instance_id: &str) -> Option<String> {
        let vms = self.active_vms.lock().await;
        vms.get(instance_id)
            .map(|vm| without_exit_report(&vm.logs.text()).to_string())
    }

    fn boots_from_disk(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::write;
    use tempfile::tempdir;

    #[test]
    fn test_sanitize_disk_name() {
        assert_eq!(sanitize_disk_name("paas/my_app:v1.0"), "paas_my_app_v1_0");
        assert_eq!(sanitize_disk_name("test-node-app"), "test-node-app");
    }

    #[test]
    fn test_remove_disks_only_touches_that_image() {
        let dir = tempdir().unwrap();
        for name in [
            "app.ext4",
            "app_v1.ext4",
            "app_v2.ext4",
            "app_v2.x.partial",
            "app2.ext4",
        ] {
            write(dir.path().join(name), "").unwrap();
        }
        let left = || {
            let files = read_dir(dir.path()).unwrap().flatten();
            let mut names: Vec<_> = files
                .map(|f| f.file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        remove_disks(dir.path(), "app", Some("app:v2")).unwrap();
        assert_eq!(left(), ["app2.ext4", "app_v2.ext4"]);
        remove_disks(dir.path(), "app", None).unwrap();
        assert_eq!(left(), ["app2.ext4"]);
        remove_disks(&dir.path().join("missing"), "app", None).unwrap();
    }

    #[test]
    fn test_is_kvm_available_does_not_panic() {
        let _ = is_kvm_available();
    }
}
