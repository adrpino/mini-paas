#!/usr/bin/env bash
set -euo pipefail

# -------------------------------------------------------------------
# Mini-PaaS: Automated Lima KVM Provisioner for Apple Silicon (M3/M4)
# -------------------------------------------------------------------

VM_NAME="fc-dev"
SCRIPTS="$(cd "$(dirname "$0")" && pwd)"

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
limactl copy "${SCRIPTS}/setup_firecracker.sh" "${SCRIPTS}/setup_network.sh" "${VM_NAME}:/tmp/"
limactl shell "${VM_NAME}" bash -s <<'GUEST'
set -euo pipefail
sudo apt-get update -qq
sudo apt-get install -y -qq curl e2fsprogs jq iproute2 iptables
sudo /tmp/setup_firecracker.sh
GUEST

echo "✨ [4/4] Verifying Firecracker version inside VM..."
limactl shell "${VM_NAME}" firecracker --version

echo ""
echo "🎉 Lima VM '${VM_NAME}' is ready for native Firecracker development!"
echo "👉 Shell into VM: make vm-shell"
