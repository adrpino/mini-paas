use async_trait::async_trait;
use firecracker_client::api::types::{
    BootSource, Drive, DriveCacheType, DriveIoEngine, MachineConfiguration, NetworkInterface,
};
use firecracker_client::sdk::VmBuilder;
use std::collections::HashMap;
use std::fs::{create_dir_all, remove_file};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tokio::process::Child;
use tokio::sync::Mutex;
use tokio::time::sleep;
use uuid::Uuid;

use super::AppRuntime;
use super::network::{
    MicroVmNetworkConfig, NetworkMode, TapDeviceGuard, create_microvm_network_config,
};
use crate::error::AppError;

/// Pure function: Checks whether Linux KVM hardware virtualization (/dev/kvm) is present and accessible.
pub fn is_kvm_available() -> bool {
    Path::new("/dev/kvm").exists()
}

/// Pure function: Formats kernel boot parameters with guest environment variables and init configuration.
pub fn format_kernel_boot_args(base_args: &str, env_vars: &[String]) -> String {
    let mut args = base_args.trim().to_string();
    for var in env_vars {
        if !var.trim().is_empty() {
            args.push(' ');
            args.push_str(var.trim());
        }
    }
    args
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

#[derive(Debug)]
struct ActiveMicroVm {
    #[allow(dead_code)]
    instance_id: String,
    socket_path: PathBuf,
    child_process: Option<Child>,
    #[allow(dead_code)]
    assigned_port: u16,
    #[allow(dead_code)]
    network_config: Option<MicroVmNetworkConfig>,
    #[allow(dead_code)]
    tap_guard: Option<TapDeviceGuard>,
}

/// Firecracker microVM execution engine managing isolated guest Linux kernels over UNIX domain sockets.
pub struct FirecrackerRuntime {
    firecracker_bin: PathBuf,
    kernel_path: PathBuf,
    disks_dir: PathBuf,
    sockets_dir: PathBuf,
    network_mode: NetworkMode,
    next_subnet_slot: AtomicU32,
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

        let disks_dir = std::env::var("FIRECRACKER_DISKS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("mini-paas").join("disks"));

        let sockets_dir = std::env::var("FIRECRACKER_SOCKETS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("mini-paas").join("sockets"));

        let network_mode = match std::env::var("FIRECRACKER_NET_MODE")
            .unwrap_or_default()
            .to_lowercase()
            .as_str()
        {
            "tap" | "kernel_tap" => NetworkMode::KernelTap,
            "disabled" | "none" => NetworkMode::Disabled,
            _ => NetworkMode::UserSpaceSlirp,
        };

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
            network_mode,
            next_subnet_slot: AtomicU32::new(0),
            active_vms: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Creates a FirecrackerRuntime with custom explicit paths and network mode (useful for tests).
    #[allow(dead_code)]
    pub fn with_config(
        firecracker_bin: PathBuf,
        kernel_path: PathBuf,
        disks_dir: PathBuf,
        sockets_dir: PathBuf,
        network_mode: NetworkMode,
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
            network_mode,
            next_subnet_slot: AtomicU32::new(0),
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
    ) -> Result<(String, u16), AppError> {
        // 1. Check KVM hardware virtualization
        if !is_kvm_available() {
            return Err(AppError(
                "Hardware virtualization (/dev/kvm) is not available on this host. \
                Firecracker requires a Linux host with KVM enabled."
                    .to_string(),
            ));
        }

        let instance_id = format!("fc-{}", Uuid::new_v4());
        let socket_path = self.sockets_dir.join(format!("{}.socket", instance_id));

        // Clean up socket file if dangling
        if socket_path.exists() {
            let _ = remove_file(&socket_path);
        }

        // 2. Locate the ext4 rootfs disk
        let safe_name = sanitize_disk_name(image_name);
        let disk_path = self.disks_dir.join(format!("{}.ext4", safe_name));

        if !disk_path.exists() {
            return Err(AppError(format!(
                "Rootfs disk not found for image '{}' at {}. Transmogrify the image first.",
                image_name,
                disk_path.display()
            )));
        }

        // 3. Spawn the Firecracker process
        let child = tokio::process::Command::new(&self.firecracker_bin)
            .arg("--api-sock")
            .arg(&socket_path)
            .kill_on_drop(true) // Do not orphan the process if a later boot step fails
            .spawn()
            .map_err(|e| AppError(format!("Failed to spawn firecracker process: {}", e)))?;

        // 4. Wait for the UNIX domain socket to be ready
        let mut ready = false;
        for _ in 0..20 {
            if socket_path.exists() {
                ready = true;
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }

        if !ready {
            return Err(AppError(format!(
                "Firecracker daemon did not create socket at {} within 1 second",
                socket_path.display()
            )));
        }

        // 5. Calculate networking parameters
        let slot = self.next_subnet_slot.fetch_add(1, Ordering::SeqCst);
        let net_config = if self.network_mode != NetworkMode::Disabled {
            Some(create_microvm_network_config(
                &instance_id,
                slot,
                self.network_mode,
            ))
        } else {
            None
        };

        // 6. Configure Boot Source, Drives, Machine Limits, and Network via SDK
        let base_boot = if let Some(ref net) = net_config {
            format!(
                "console=ttyS0 reboot=k panic=1 pci=off init=/init {}",
                net.to_kernel_ip_boot_arg()
            )
        } else {
            "console=ttyS0 reboot=k panic=1 pci=off init=/init".to_string()
        };

        let boot_args = format_kernel_boot_args(&base_boot, &env_vars);

        let mut vm_builder = VmBuilder::new(&socket_path)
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
            .drive(Drive {
                drive_id: "rootfs".into(),
                path_on_host: Some(disk_path.to_string_lossy().to_string()),
                is_root_device: true,
                is_read_only: Some(false),
                partuuid: None,
                rate_limiter: None,
                cache_type: DriveCacheType::Unsafe,
                io_engine: DriveIoEngine::Sync,
                socket: None,
            });

        // 7. Attach Network Interface & Guard if applicable
        let mut tap_guard = None;
        if let Some(ref net) = net_config {
            if net.mode == NetworkMode::KernelTap {
                tap_guard = Some(TapDeviceGuard::create(&net.host_dev_name, &net.host_ip)?);
            }

            vm_builder = vm_builder.network_interface(NetworkInterface {
                iface_id: net.iface_id.clone(),
                host_dev_name: net.host_dev_name.clone(),
                guest_mac: Some(net.guest_mac.clone()),
                rx_rate_limiter: None,
                tx_rate_limiter: None,
            });
        }

        // 8. Boot the MicroVM instance
        vm_builder.start().await.map_err(|e| {
            AppError(format!(
                "Failed to configure and boot Firecracker microVM: {}",
                e
            ))
        })?;

        // Parse target port from container_port string (e.g. "3000/tcp" -> 3000)
        let guest_port = container_port
            .split('/')
            .next()
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(3000);

        let mut guard = self.active_vms.lock().await;
        guard.insert(
            instance_id.clone(),
            ActiveMicroVm {
                instance_id: instance_id.clone(),
                socket_path,
                child_process: Some(child),
                assigned_port: guest_port,
                network_config: net_config,
                tap_guard,
            },
        );

        println!(
            "🚀 [FIRECRACKER RUNTIME] Booted microVM {} on guest port {}",
            instance_id, guest_port
        );

        Ok((instance_id, guest_port))
    }

    async fn stop_app(&self, instance_id: &str) -> Result<(), AppError> {
        let mut guard = self.active_vms.lock().await;
        if let Some(mut vm) = guard.remove(instance_id) {
            if let Some(mut child) = vm.child_process.take() {
                let _ = child.kill().await;
            }
            if vm.socket_path.exists() {
                let _ = remove_file(&vm.socket_path);
            }
            println!("🛑 [FIRECRACKER RUNTIME] Destroyed microVM {}", instance_id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_kernel_boot_args() {
        let base = "console=ttyS0 reboot=k panic=1";
        let envs = vec!["PORT=3000".to_string(), "NODE_ENV=production".to_string()];
        let formatted = format_kernel_boot_args(base, &envs);
        assert_eq!(
            formatted,
            "console=ttyS0 reboot=k panic=1 PORT=3000 NODE_ENV=production"
        );
    }

    #[test]
    fn test_sanitize_disk_name() {
        assert_eq!(sanitize_disk_name("paas/my_app:v1.0"), "paas_my_app_v1_0");
        assert_eq!(sanitize_disk_name("test-node-app"), "test-node-app");
    }

    #[test]
    fn test_is_kvm_available_does_not_panic() {
        let _ = is_kvm_available();
    }
}
