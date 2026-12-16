use mini_paas::runtime::network::{MAX_SLOTS, NetworkPool, NetworkSlot};
use std::{
    collections::HashSet,
    fs::{create_dir, write},
    path::Path,
};
use tempfile::tempdir;

fn slot(index: u32) -> NetworkSlot {
    NetworkSlot::new(index).unwrap()
}

/// Imitates `/sys/class/net/<device>`.
fn add_device(sys: &Path, index: u32, carrier: &str) {
    let device = sys.join(slot(index).tap_name());
    create_dir(&device).unwrap();
    write(device.join("carrier"), carrier).unwrap();
}

#[test]
fn test_slot_addresses() {
    for (index, host, guest) in [
        (0, "10.231.0.1", "10.231.0.2"),
        (1, "10.231.0.5", "10.231.0.6"),
        (63, "10.231.0.253", "10.231.0.254"),
        (64, "10.231.1.1", "10.231.1.2"),
        (MAX_SLOTS - 1, "10.231.255.253", "10.231.255.254"),
    ] {
        assert_eq!(slot(index).host_ip().to_string(), host);
        assert_eq!(slot(index).guest_ip().to_string(), guest);
    }
    assert!(NetworkSlot::new(MAX_SLOTS).is_none());
}

#[test]
fn test_slots_never_share_an_address_or_mac() {
    let mut seen = HashSet::new();
    for index in 0..MAX_SLOTS {
        assert!(seen.insert(slot(index).host_ip().to_string()));
        assert!(seen.insert(slot(index).guest_ip().to_string()));
        assert!(seen.insert(slot(index).guest_mac()));
    }
}

#[test]
fn test_slot_device_settings() {
    // Linux limits interface names to 15 characters
    assert!(slot(MAX_SLOTS - 1).tap_name().len() <= 15);
    assert_eq!(slot(65).guest_mac(), "06:00:0a:e7:01:06");
    assert_eq!(
        slot(0).kernel_ip_arg(),
        "ip=10.231.0.2::10.231.0.1:255.255.255.252::eth0:off"
    );
}

#[test]
fn test_pool_leases_each_device_once_and_takes_it_back() {
    let sys = tempdir().unwrap();
    add_device(sys.path(), 0, "0\n");
    add_device(sys.path(), 1, "0\n");
    let pool = NetworkPool::new(sys.path().to_path_buf());

    let first = pool.lease().unwrap();
    let second = pool.lease().unwrap();
    assert_eq!((first.slot, second.slot), (slot(0), slot(1)));
    assert!(pool.lease().unwrap_err().0.contains("All 2"));

    drop(first);
    assert_eq!(pool.lease().unwrap().slot, slot(0));
}

#[test]
fn test_pool_does_not_reuse_an_address_right_away() {
    let sys = tempdir().unwrap();
    for index in 0..3 {
        add_device(sys.path(), index, "0\n");
    }
    let pool = NetworkPool::new(sys.path().to_path_buf());
    let slots: Vec<_> = (0..4).map(|_| pool.lease().unwrap().slot).collect();
    assert_eq!(slots, [slot(0), slot(1), slot(2), slot(0)]);
}

#[test]
fn test_pool_skips_devices_used_by_another_process() {
    let sys = tempdir().unwrap();
    add_device(sys.path(), 0, "1\n");
    add_device(sys.path(), 1, "0\n");
    let pool = NetworkPool::new(sys.path().to_path_buf());
    assert_eq!(pool.lease().unwrap().slot, slot(1));
}

#[test]
fn test_pool_without_devices_explains_the_setup() {
    let sys = tempdir().unwrap();
    let error = NetworkPool::new(sys.path().to_path_buf())
        .lease()
        .unwrap_err();
    assert!(error.0.contains("setup_network.sh"), "{}", error.0);
}
