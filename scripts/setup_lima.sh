#!/usr/bin/env bash
set -euo pipefail

# -------------------------------------------------------------------
# Mini-PaaS: Automated Lima KVM Provisioner for Apple Silicon (M3/M4)
# -------------------------------------------------------------------

VM_NAME="fc-dev"
FC_VERSION="v1.12.1"
KERNEL_URL="https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/v1.12/aarch64/vmlinux-6.1.102"
FC_TGZ_URL="https://github.com/firecracker-microvm/firecracker/releases/download/${FC_VERSION}/firecracker-${FC_VERSION}-aarch64.tgz"

echo "🚀 [1/4] Checking Lima installation on host..."
if ! command -v limactl &> /dev/null; then
    echo "❌ Lima is not installed. Please run: brew install lima"
    exit 1
fi

echo "🟢 [2/4] Booting Lima VM '${VM_NAME}' with nested virtualization..."
if ! limactl list --quiet | grep -q "^${VM_NAME}$"; then
    limactl start --name="${VM_NAME}" --vm-type=vz --nested-virt=true template://ubuntu
else
    limactl start "${VM_NAME}" || true
fi

echo "📦 [3/4] Provisioning Firecracker and Kernel inside ${VM_NAME}..."
limactl shell "${VM_NAME}" sudo bash -s <<EOF
set -euo pipefail

# 1. Update and install packages
apt-get update -qq
apt-get install -y -qq curl e2fsprogs jq iproute2 iptables

# 2. Setup directory tree
mkdir -p /opt/mini-paas/kernels /opt/mini-paas/disks /opt/mini-paas/sockets
chmod 777 /opt/mini-paas/disks /opt/mini-paas/sockets

# 3. Download ARM64 Linux Kernel (vmlinux)
if [ ! -f /opt/mini-paas/kernels/vmlinux ]; then
    echo "⬇️ Downloading ARM64 vmlinux kernel..."
    curl -fsSL -o /opt/mini-paas/kernels/vmlinux "${KERNEL_URL}"
    chmod +r /opt/mini-paas/kernels/vmlinux
fi

# 4. Download and install Firecracker binary
if ! command -v firecracker &> /dev/null; then
    echo "⬇️ Downloading Firecracker ${FC_VERSION} binary..."
    curl -fsSL -o /tmp/fc.tgz "${FC_TGZ_URL}"
    tar -xzf /tmp/fc.tgz -C /tmp
    mv /tmp/release-${FC_VERSION}-aarch64/firecracker-${FC_VERSION}-aarch64 /usr/local/bin/firecracker
    mv /tmp/release-${FC_VERSION}-aarch64/jailer-${FC_VERSION}-aarch64 /usr/local/bin/jailer || true
    chmod +x /usr/local/bin/firecracker
    rm -rf /tmp/fc.tgz /tmp/release-*
fi

# 5. Fix KVM permissions for non-root users
if [ -e /dev/kvm ]; then
    chmod 666 /dev/kvm
    echo "✅ Hardware KVM (/dev/kvm) is ACTIVE and accessible!"
else
    echo "⚠️ Warning: /dev/kvm not found inside VM. Ensure macOS 15+ and M3/M4 chip."
fi
EOF

echo "✨ [4/4] Verifying Firecracker version inside VM..."
limactl shell "${VM_NAME}" firecracker --version

echo ""
echo "🎉 Lima VM '${VM_NAME}' is ready for native Firecracker development!"
echo "👉 Shell into VM: make vm-shell"
