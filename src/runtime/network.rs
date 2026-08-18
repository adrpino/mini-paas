use sha2::{Digest, Sha256};
use std::process::Command;

use crate::error::AppError;

/// Maximum allowed length for Linux network interface names (`IFNAMSIZ - 1`).
pub const MAX_IFACE_NAME_LEN: usize = 15;

/// Operating mode for microVM network isolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NetworkMode {
    /// Zero-root user-space network stack (ideal for local testing).
    #[default]
    UserSpaceSlirp,
    /// Production Linux kernel TAP device with point-to-point /30 subnet routing.
    KernelTap,
    /// Disabled / offline microVM.
    Disabled,
}

/// Network configuration allocated to a single microVM instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicroVmNetworkConfig {
    pub iface_id: String,
    pub host_dev_name: String,
    pub guest_mac: String,
    pub host_ip: String,
    pub guest_ip: String,
    pub netmask: String,
    pub mode: NetworkMode,
}

impl MicroVmNetworkConfig {
    /// Generates the standard Linux kernel network boot argument string for the guest.
    /// Format: `ip=<client-ip>::<gateway-ip>:<netmask>::<device>:off`
    pub fn to_kernel_ip_boot_arg(&self) -> String {
        format!(
            "ip={}::{}:{}::eth0:off",
            self.guest_ip, self.host_ip, self.netmask
        )
    }
}

/// Pure function: Generates a deterministic, locally administered unicast MAC address from an instance seed.
/// Guarantees that the first octet has LAA bit set (bit 1 = 1) and Unicast bit clear (bit 0 = 0).
pub fn generate_deterministic_mac(instance_seed: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(instance_seed.as_bytes());
    let hash = hasher.finalize();

    // 0x06 = 0000 0110 in binary -> Unicast (bit 0 = 0), Locally Administered (bit 1 = 1)
    format!(
        "06:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        hash[0], hash[1], hash[2], hash[3], hash[4]
    )
}

/// Pure function: Formats a safe Linux TAP device name that strictly adheres to the 15-character kernel limit.
pub fn format_tap_device_name(instance_id: &str) -> String {
    let sanitized: String = instance_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();

    let prefix = "tap-";
    let max_suffix_len = MAX_IFACE_NAME_LEN.saturating_sub(prefix.len());

    let suffix = if sanitized.len() > max_suffix_len {
        &sanitized[..max_suffix_len]
    } else {
        &sanitized
    };

    let result = format!("{}{}", prefix, suffix);
    if result.len() > MAX_IFACE_NAME_LEN {
        result[..MAX_IFACE_NAME_LEN].to_string()
    } else {
        result
    }
}

/// Pure function: Allocates a dedicated `/30` point-to-point subnet pair inside the `172.19.0.0/16` range.
/// Returns `(host_gateway_ip, guest_microvm_ip, netmask)`.
/// Supports slot indices from 0 to 16,383 (65,536 / 4).
pub fn allocate_subnet_pair(slot_index: u32) -> (String, String, String) {
    let bounded_slot = slot_index % 16384;
    let octet3 = (bounded_slot / 64) as u8;
    let base_octet4 = ((bounded_slot % 64) * 4) as u8;

    let host_ip = format!("172.19.{}.{}", octet3, base_octet4 + 1);
    let guest_ip = format!("172.19.{}.{}", octet3, base_octet4 + 2);
    let netmask = "255.255.255.252".to_string();

    (host_ip, guest_ip, netmask)
}

/// Creates a complete network configuration for a microVM instance given its ID and slot index.
pub fn create_microvm_network_config(
    instance_id: &str,
    slot_index: u32,
    mode: NetworkMode,
) -> MicroVmNetworkConfig {
    let host_dev_name = format_tap_device_name(instance_id);
    let guest_mac = generate_deterministic_mac(instance_id);
    let (host_ip, guest_ip, netmask) = allocate_subnet_pair(slot_index);

    MicroVmNetworkConfig {
        iface_id: "net1".to_string(),
        host_dev_name,
        guest_mac,
        host_ip,
        guest_ip,
        netmask,
        mode,
    }
}

/// RAII Guard managing the lifecycle of a host-level Linux TAP device.
/// Automatically cleans up the interface on drop.
#[derive(Debug)]
pub struct TapDeviceGuard {
    pub dev_name: String,
    pub is_active: bool,
}

impl TapDeviceGuard {
    /// Creates and activates a Linux TAP device with the specified host IP.
    pub fn create(dev_name: &str, host_ip: &str) -> Result<Self, AppError> {
        let dev = dev_name.to_string();

        // 1. Create TAP interface: `ip tuntap add <dev> mode tap`
        let add_out = Command::new("ip")
            .args(["tuntap", "add", &dev, "mode", "tap"])
            .output()
            .map_err(|e| AppError(format!("Failed to execute 'ip tuntap add': {}", e)))?;

        if !add_out.status.success() {
            let err = String::from_utf8_lossy(&add_out.stderr);
            return Err(AppError(format!(
                "Failed to create TAP device {}: {}",
                dev,
                err.trim()
            )));
        }

        // 2. Assign IP: `ip addr add <host_ip>/30 dev <dev>`
        let addr_out = Command::new("ip")
            .args(["addr", "add", &format!("{}/30", host_ip), "dev", &dev])
            .output()
            .map_err(|e| AppError(format!("Failed to assign IP to TAP device: {}", e)))?;

        if !addr_out.status.success() {
            let _ = Command::new("ip").args(["link", "delete", &dev]).output();
            let err = String::from_utf8_lossy(&addr_out.stderr);
            return Err(AppError(format!(
                "Failed to set IP on TAP device {}: {}",
                dev,
                err.trim()
            )));
        }

        // 3. Bring UP: `ip link set <dev> up`
        let up_out = Command::new("ip")
            .args(["link", "set", &dev, "up"])
            .output()
            .map_err(|e| AppError(format!("Failed to bring up TAP device: {}", e)))?;

        if !up_out.status.success() {
            let _ = Command::new("ip").args(["link", "delete", &dev]).output();
            let err = String::from_utf8_lossy(&up_out.stderr);
            return Err(AppError(format!(
                "Failed to bring up TAP device {}: {}",
                dev,
                err.trim()
            )));
        }

        Ok(Self {
            dev_name: dev,
            is_active: true,
        })
    }

    /// Manually deletes the TAP device.
    pub fn cleanup(&mut self) {
        if self.is_active {
            let _ = Command::new("ip")
                .args(["link", "delete", &self.dev_name])
                .output();
            self.is_active = false;
        }
    }
}

impl Drop for TapDeviceGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_deterministic_mac_format_and_properties() {
        let mac1 = generate_deterministic_mac("vm-instance-1");
        let mac2 = generate_deterministic_mac("vm-instance-2");
        let mac1_repeat = generate_deterministic_mac("vm-instance-1");

        assert_eq!(mac1, mac1_repeat, "MAC generation must be deterministic");
        assert_ne!(
            mac1, mac2,
            "Different instance IDs must produce different MACs"
        );

        // Format check: 6 colon-separated pairs
        let parts: Vec<&str> = mac1.split(':').collect();
        assert_eq!(parts.len(), 6);

        // First octet check (06 -> Unicast + Locally Administered)
        assert_eq!(parts[0], "06");
    }

    #[test]
    fn test_format_tap_device_name_length_limit() {
        let long_id = "fc-very-long-unique-instance-id-123456789-abcdef";
        let dev_name = format_tap_device_name(long_id);

        assert!(
            dev_name.len() <= MAX_IFACE_NAME_LEN,
            "Interface name '{}' exceeds {} chars (len: {})",
            dev_name,
            MAX_IFACE_NAME_LEN,
            dev_name.len()
        );
        assert!(dev_name.starts_with("tap-"));
    }

    #[test]
    fn test_allocate_subnet_pair_math() {
        // Slot 0 -> 172.19.0.1 (host) and 172.19.0.2 (guest)
        let (host0, guest0, netmask0) = allocate_subnet_pair(0);
        assert_eq!(host0, "172.19.0.1");
        assert_eq!(guest0, "172.19.0.2");
        assert_eq!(netmask0, "255.255.255.252");

        // Slot 1 -> 172.19.0.5 (host) and 172.19.0.6 (guest)
        let (host1, guest1, _) = allocate_subnet_pair(1);
        assert_eq!(host1, "172.19.0.5");
        assert_eq!(guest1, "172.19.0.6");

        // Slot 64 -> advances octet 3: 172.19.1.1 (host) and 172.19.1.2 (guest)
        let (host64, guest64, _) = allocate_subnet_pair(64);
        assert_eq!(host64, "172.19.1.1");
        assert_eq!(guest64, "172.19.1.2");
    }

    #[test]
    fn test_microvm_network_config_boot_arg() {
        let config = create_microvm_network_config("app-alpha", 0, NetworkMode::KernelTap);
        let boot_arg = config.to_kernel_ip_boot_arg();

        assert_eq!(
            boot_arg,
            "ip=172.19.0.2::172.19.0.1:255.255.255.252::eth0:off"
        );
    }
}
