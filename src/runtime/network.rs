use std::collections::HashSet;
use std::fs::read_to_string;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use crate::error::AppError;

/// Network devices created by `scripts/setup_network.sh` are named with this prefix and their slot.
pub const TAP_PREFIX: &str = "paas-tap";

/// Number of `/30` subnets that fit in the microVM network.
pub const MAX_SLOTS: u32 = 16_384;

const NETMASK: &str = "255.255.255.252";

/// A TAP device and its private `/30` subnet inside `10.231.0.0/16`, shared by the host and one
/// guest. Must match the addresses `scripts/setup_network.sh` assigns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NetworkSlot(u32);

impl NetworkSlot {
    pub fn new(index: u32) -> Option<Self> {
        (index < MAX_SLOTS).then_some(Self(index))
    }

    pub fn tap_name(self) -> String {
        format!("{TAP_PREFIX}{}", self.0)
    }

    pub fn host_ip(self) -> Ipv4Addr {
        self.address(1)
    }

    pub fn guest_ip(self) -> Ipv4Addr {
        self.address(2)
    }

    /// Derived from the guest IP, so the host can know it before the guest boots. `06` marks it as
    /// a locally administered unicast address.
    pub fn guest_mac(self) -> String {
        let [a, b, c, d] = self.guest_ip().octets();
        format!("06:00:{a:02x}:{b:02x}:{c:02x}:{d:02x}")
    }

    /// Kernel argument that configures the guest's network: `ip=<guest>::<gateway>:<mask>::eth0:off`
    pub fn kernel_ip_arg(self) -> String {
        format!(
            "ip={}::{}:{NETMASK}::eth0:off",
            self.guest_ip(),
            self.host_ip()
        )
    }

    fn address(self, host_part: u32) -> Ipv4Addr {
        let [_, _, c, d] = (self.0 * 4 + host_part).to_be_bytes();
        Ipv4Addr::new(10, 231, c, d)
    }
}

#[derive(Debug, Default)]
struct Leases {
    active: HashSet<NetworkSlot>,
    /// Where the next search starts. Rotating keeps a stopped app's address unused for as long as
    /// possible, so a late request for that app does not reach another one.
    next: usize,
}

/// Hands out the pre-created TAP devices, one per running microVM.
#[derive(Debug, Clone)]
pub struct NetworkPool {
    sys_class_net: PathBuf,
    leases: Arc<Mutex<Leases>>,
}

impl Default for NetworkPool {
    fn default() -> Self {
        Self::new(PathBuf::from("/sys/class/net"))
    }
}

impl NetworkPool {
    /// `sys_class_net` is `/sys/class/net`, except in tests.
    pub fn new(sys_class_net: PathBuf) -> Self {
        Self {
            sys_class_net,
            leases: Arc::default(),
        }
    }

    /// Leases a free device until the returned value is dropped.
    pub fn lease(&self) -> Result<NetworkLease, AppError> {
        let mut leases = self.leases.lock().unwrap_or_else(PoisonError::into_inner);
        let slots: Vec<_> = (0..MAX_SLOTS)
            .map(NetworkSlot)
            .take_while(|slot| self.device(*slot).exists())
            .collect();
        let device_count = slots.len();

        for offset in 0..device_count {
            let index = (leases.next + offset) % device_count;
            let slot = slots[index];
            if !leases.active.contains(&slot) && is_unused(&self.device(slot)) {
                leases.active.insert(slot);
                leases.next = index + 1;
                return Ok(NetworkLease {
                    slot,
                    leases: self.leases.clone(),
                });
            }
        }

        Err(AppError(if device_count == 0 {
            format!(
                "No {TAP_PREFIX} network devices found. Create them with: sudo scripts/setup_network.sh up"
            )
        } else {
            format!(
                "All {device_count} microVM network devices are in use. \
                Add more with: sudo PAAS_TAP_COUNT=<n> scripts/setup_network.sh up"
            )
        }))
    }

    fn device(&self, slot: NetworkSlot) -> PathBuf {
        self.sys_class_net.join(slot.tap_name())
    }
}

/// A TAP device has a carrier only while a process (such as another server's VM) is attached to it.
/// Reading it fails while the device is down, which makes it unusable as well.
fn is_unused(device: &Path) -> bool {
    read_to_string(device.join("carrier")).is_ok_and(|carrier| carrier.trim() == "0")
}

#[derive(Debug)]
pub struct NetworkLease {
    pub slot: NetworkSlot,
    leases: Arc<Mutex<Leases>>,
}

impl Drop for NetworkLease {
    fn drop(&mut self) {
        self.leases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active
            .remove(&self.slot);
    }
}
