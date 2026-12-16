#!/usr/bin/env bash
# Creates the network devices Firecracker microVMs use, so the server itself needs no root.
#
#   sudo scripts/setup_network.sh up     Create devices and firewall rules (safe to repeat)
#   sudo scripts/setup_network.sh down   Remove them
#
# PAAS_TAP_COUNT  How many microVMs can run at once (default 32)
# PAAS_USER       User that runs the server (default: the user calling sudo)
#
# Devices do not survive a reboot. scripts/setup_firecracker.sh installs a service that runs this
# at boot. Addresses must match NetworkSlot in src/runtime/network.rs.
set -euo pipefail

COUNT="${PAAS_TAP_COUNT:-32}"
OWNER="${PAAS_USER:-${SUDO_USER:-root}}"
NETWORK="10.231.0.0/16"
TAPS="paas-tap+"

fw() { iptables -w "$@"; } # -w: wait if Docker is changing rules at the same time

# Creates (or empties) a chain and makes it the first one consulted by its parent.
hook_chain() { # table parent chain
    fw -t "$1" -N "$3" 2>/dev/null || fw -t "$1" -F "$3"
    while fw -t "$1" -D "$2" -j "$3" 2>/dev/null; do :; done
    fw -t "$1" -I "$2" 1 -j "$3"
}

unhook_chain() { # table parent chain
    while fw -t "$1" -D "$2" -j "$3" 2>/dev/null; do :; done
    fw -t "$1" -F "$3" 2>/dev/null || true
    fw -t "$1" -X "$3" 2>/dev/null || true
}

up_firewall() {
    # Guests may only answer the host (the proxy), never open connections to its services.
    hook_chain filter INPUT PAAS-INPUT
    fw -A PAAS-INPUT -i "$TAPS" -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
    fw -A PAAS-INPUT -i "$TAPS" -j DROP

    # Guests may reach the internet, but not each other, containers, the LAN or cloud metadata.
    hook_chain filter FORWARD PAAS-FORWARD
    fw -A PAAS-FORWARD -o "$TAPS" -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
    fw -A PAAS-FORWARD -o "$TAPS" -j DROP
    for private in 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8 169.254.0.0/16 172.16.0.0/12 192.168.0.0/16; do
        fw -A PAAS-FORWARD -i "$TAPS" -d "$private" -j DROP
    done
    fw -A PAAS-FORWARD -i "$TAPS" -s "$NETWORK" -j ACCEPT
    fw -A PAAS-FORWARD -i "$TAPS" -j DROP

    hook_chain nat POSTROUTING PAAS-NAT
    fw -t nat -A PAAS-NAT -s "$NETWORK" ! -o "$TAPS" -j MASQUERADE
}

up_devices() {
    for ((slot = 0; slot < COUNT; slot++)); do
        local tap="paas-tap$slot" base=$((slot * 4))
        local net="10.231.$((base / 256))" last=$((base % 256))
        local guest="$net.$((last + 2))" mac
        mac=$(printf '06:00:0a:e7:%02x:%02x' $((base / 256)) $((last + 2)))

        [ -e "/sys/class/net/$tap" ] || ip tuntap add dev "$tap" mode tap user "$OWNER"
        ip link set dev "$tap" addrgenmode none # no IPv6 address, so no way around the firewall
        ip addr replace "$net.$((last + 1))/30" dev "$tap"
        ip link set dev "$tap" up
        # Known in advance, so a cold start does not wait for address resolution
        ip neigh replace "$guest" lladdr "$mac" dev "$tap" nud permanent
    done
}

case "${1:-}" in
up)
    if ((COUNT < 1 || COUNT > 16384)); then
        echo "PAAS_TAP_COUNT must be between 1 and 16384" >&2
        exit 1
    fi
    [ "$(cat /proc/sys/net/ipv4/ip_forward)" = 1 ] || echo 1 >/proc/sys/net/ipv4/ip_forward
    up_firewall # before the devices, so guests are never unfiltered
    up_devices
    echo "✅ $COUNT microVM network devices ready for user $OWNER"
    ;;
down)
    for path in /sys/class/net/paas-tap*; do
        [ -e "$path" ] && ip link delete "$(basename "$path")"
    done
    unhook_chain filter INPUT PAAS-INPUT
    unhook_chain filter FORWARD PAAS-FORWARD
    unhook_chain nat POSTROUTING PAAS-NAT
    echo "✅ microVM network devices removed"
    ;;
*)
    echo "Usage: sudo $0 up|down" >&2
    exit 1
    ;;
esac
