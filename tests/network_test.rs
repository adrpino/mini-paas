use mini_paas::runtime::network::{
    MAX_IFACE_NAME_LEN, NetworkMode, allocate_subnet_pair, create_microvm_network_config,
    format_tap_device_name, generate_deterministic_mac,
};

#[test]
fn test_deterministic_mac_generation() {
    let mac1 = generate_deterministic_mac("deployment-prod-123");
    let mac2 = generate_deterministic_mac("deployment-prod-123");
    let mac3 = generate_deterministic_mac("deployment-staging-456");

    assert_eq!(mac1, mac2, "MAC must be deterministic for identical inputs");
    assert_ne!(mac1, mac3, "MAC must differ for different inputs");

    let octets: Vec<&str> = mac1.split(':').collect();
    assert_eq!(octets.len(), 6, "MAC must have 6 octets");
    assert_eq!(octets[0], "06", "First octet must be 06 (LAA Unicast)");

    for octet in octets {
        assert_eq!(octet.len(), 2, "Each octet must be 2 hex chars");
        assert!(
            u8::from_str_radix(octet, 16).is_ok(),
            "Octet must be valid hex"
        );
    }
}

#[test]
fn test_tap_device_name_sanitization_and_length() {
    let cases = [
        ("short", "tap-short"),
        ("app-123", "tap-app123"),
        (
            "very-long-instance-name-with-many-characters-1234567890",
            "tap-verylongins",
        ),
        ("with symbols!@#$%^&*()_+", "tap-withsymbols"),
        ("", "tap-"),
    ];

    for (input, expected_prefix) in cases {
        let name = format_tap_device_name(input);
        assert!(
            name.len() <= MAX_IFACE_NAME_LEN,
            "Name '{}' exceeds max length {}",
            name,
            MAX_IFACE_NAME_LEN
        );
        assert!(
            name.starts_with(expected_prefix),
            "Expected '{}' to start with '{}'",
            name,
            expected_prefix
        );
    }
}

#[test]
fn test_subnet_allocation_math_and_boundaries() {
    // Slot 0 (172.19.0.0/30)
    let (h0, g0, m0) = allocate_subnet_pair(0);
    assert_eq!(h0, "172.19.0.1");
    assert_eq!(g0, "172.19.0.2");
    assert_eq!(m0, "255.255.255.252");

    // Slot 1 (172.19.0.4/30)
    let (h1, g1, _) = allocate_subnet_pair(1);
    assert_eq!(h1, "172.19.0.5");
    assert_eq!(g1, "172.19.0.6");

    // Slot 63 (172.19.0.252/30 -> last subnet in 172.19.0.0/24)
    let (h63, g63, _) = allocate_subnet_pair(63);
    assert_eq!(h63, "172.19.0.253");
    assert_eq!(g63, "172.19.0.254");

    // Slot 64 (172.19.1.0/30 -> rolls over into next /24)
    let (h64, g64, _) = allocate_subnet_pair(64);
    assert_eq!(h64, "172.19.1.1");
    assert_eq!(g64, "172.19.1.2");

    // Slot 16383 (172.19.255.252/30 -> final subnet in /16)
    let (h_last, g_last, _) = allocate_subnet_pair(16383);
    assert_eq!(h_last, "172.19.255.253");
    assert_eq!(g_last, "172.19.255.254");
}

#[test]
fn test_microvm_network_config_full_lifecycle() {
    let config = create_microvm_network_config("fc-app-production", 42, NetworkMode::KernelTap);

    assert_eq!(config.iface_id, "net1");
    assert!(config.host_dev_name.starts_with("tap-"));
    assert!(config.host_dev_name.len() <= 15);
    assert!(config.guest_mac.starts_with("06:"));
    assert_eq!(config.mode, NetworkMode::KernelTap);

    let boot_arg = config.to_kernel_ip_boot_arg();
    assert!(boot_arg.starts_with("ip=172.19."));
    assert!(boot_arg.ends_with("::eth0:off"));
    assert!(boot_arg.contains(":255.255.255.252:"));
}

#[test]
fn test_disabled_network_mode() {
    let config = create_microvm_network_config("offline-job", 0, NetworkMode::Disabled);
    assert_eq!(config.mode, NetworkMode::Disabled);
}

#[test]
fn test_mac_uniqueness_across_1000_different_instances() {
    use std::collections::HashSet;
    let mut mac_set = HashSet::new();

    for i in 0..1000 {
        let mac = generate_deterministic_mac(&format!("instance-seed-{}", i));
        assert!(mac_set.insert(mac), "MAC collision detected at index {}", i);
    }
}

#[test]
fn test_subnet_allocation_never_produces_duplicate_host_guest_ips() {
    use std::collections::HashSet;
    let mut ip_set = HashSet::new();

    for slot in 0..256 {
        let (host, guest, _) = allocate_subnet_pair(slot);
        assert_ne!(
            host, guest,
            "Host and guest IP must not be identical in slot {}",
            slot
        );
        assert!(ip_set.insert(host), "Host IP duplicate in slot {}", slot);
        assert!(ip_set.insert(guest), "Guest IP duplicate in slot {}", slot);
    }
}

#[test]
fn test_subnet_allocation_rollover_above_16384() {
    let (h0, g0, _) = allocate_subnet_pair(0);
    let (h_overflow, g_overflow, _) = allocate_subnet_pair(16384);

    assert_eq!(
        h0, h_overflow,
        "Slot 16384 should safely roll over to slot 0"
    );
    assert_eq!(g0, g_overflow);
}
