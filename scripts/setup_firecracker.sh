#!/usr/bin/env bash
# Prepares a Linux host to run apps in Firecracker microVMs: sudo scripts/setup_firecracker.sh
#
# Installs the firecracker binary and a guest kernel, gives the server's user access to /dev/kvm,
# and installs a service that creates the network devices at every boot.
# Accepts the settings documented in setup_network.sh, which must be in the same directory.
set -euo pipefail

FC_VERSION="v1.12.1"
KERNEL_VERSION="6.1.128"
PREFIX="/opt/mini-paas"
OWNER="${PAAS_USER:-${SUDO_USER:-root}}"
COUNT="${PAAS_TAP_COUNT:-32}"
SCRIPTS="$(cd "$(dirname "$0")" && pwd)"

ARCH="$(uname -m)"
case "$ARCH" in
x86_64)
    FC_SHA256="0a75e67ef6e4c540a2cf248b06822b0be9820cbba9fe19f9e0321200fe76ff6b"
    KERNEL_SHA256="27a8310b9a727517e9eb02044524b6ceb77de5728e3491b6974d5c846227ecc8"
    ;;
aarch64)
    FC_SHA256="785bc9d30756bff0c03fb275baac957363f9ba98f78a2272405dcb6929ebb953"
    KERNEL_SHA256="cb1291c66bca75bc11cb9c8357fcef9965bb1786dffcb42a60923c3e0e49f319"
    ;;
*)
    echo "❌ Firecracker does not support $ARCH" >&2
    exit 1
    ;;
esac

if [ "$(id -u)" != 0 ]; then
    echo "❌ Run this with sudo" >&2
    exit 1
fi
if [ ! -e /dev/kvm ]; then
    echo "❌ /dev/kvm not found: enable virtualization (or nested virtualization) on this machine" >&2
    exit 1
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

download() { # url sha256 file
    curl -fsSL -o "$3" "$1"
    echo "$2  $3" | sha256sum --check --quiet
}

echo "⬇️ Installing Firecracker $FC_VERSION and guest kernel $KERNEL_VERSION"
download "https://github.com/firecracker-microvm/firecracker/releases/download/$FC_VERSION/firecracker-$FC_VERSION-$ARCH.tgz" \
    "$FC_SHA256" "$TMP/firecracker.tgz"
tar -xzf "$TMP/firecracker.tgz" -C "$TMP"
install -m 755 "$TMP/release-$FC_VERSION-$ARCH/firecracker-$FC_VERSION-$ARCH" /usr/local/bin/firecracker

download "https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/v1.12/$ARCH/vmlinux-$KERNEL_VERSION" \
    "$KERNEL_SHA256" "$TMP/vmlinux"
install -D -m 644 "$TMP/vmlinux" "$PREFIX/kernels/vmlinux"

if [ "$OWNER" != root ]; then
    usermod -aG kvm "$OWNER"
fi

install -D -m 755 "$SCRIPTS/setup_network.sh" "$PREFIX/setup_network.sh"
cat >/etc/systemd/system/mini-paas-network.service <<UNIT
[Unit]
Description=Network devices for Mini-PaaS microVMs
After=network.target docker.service

[Service]
Type=oneshot
RemainAfterExit=yes
Environment=PAAS_USER=$OWNER PAAS_TAP_COUNT=$COUNT
ExecStart=$PREFIX/setup_network.sh up
ExecStop=$PREFIX/setup_network.sh down

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable mini-paas-network.service
systemctl restart mini-paas-network.service

echo "✅ Ready. Log in again if $OWNER was just added to the kvm group, then start the server with"
echo "   PAAS_RUNTIME=firecracker"
