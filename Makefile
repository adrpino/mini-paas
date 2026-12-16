# Settings: exported variables win, then .env, then these defaults
dotenv = $(shell sed -n 's/^$(1)=//p' .env 2>/dev/null | sed 's/[[:space:]].*//' | tr -d "\"'")
PAAS_PORT ?= $(or $(call dotenv,PAAS_PORT),18080)
PAAS_DB_PORT ?= $(or $(call dotenv,PAAS_DB_PORT),55439)
FIRECRACKER_DISKS_DIR ?= $(or $(call dotenv,FIRECRACKER_DISKS_DIR),$(HOME)/.mini-paas/disks)
# Use microVMs if this machine was prepared with `make setup-firecracker`, otherwise Docker
PAAS_RUNTIME ?= $(or $(call dotenv,PAAS_RUNTIME),$(if $(wildcard /sys/class/net/paas-tap0),firecracker,docker))
export PAAS_PORT PAAS_DB_PORT FIRECRACKER_DISKS_DIR PAAS_RUNTIME

.PHONY: help up down db-up db-down db-reset test test-mock test-disk test-fc test-net test-proxy lint fmt dev demo clean setup-firecracker vm-up vm-down vm-shell vm-provision

# Default target
help:
	@echo "Mini-PaaS Development & Testing Automation"
	@echo "=========================================="
	@echo "  make up           - Start PostgreSQL database container in background"
	@echo "  make down         - Stop PostgreSQL database container"
	@echo "  make db-reset     - Wipe DB volume and restart a fresh instance"
	@echo "  make test         - Run entire unit, integration, and transmogrifier test suite"
	@echo "  make test-mock    - Run fast in-process mock runtime tests (<100ms)"
	@echo "  make test-disk    - Run rootless ext4 transmogrifier tests"
	@echo "  make test-fc      - Run Firecracker lifecycle tests"
	@echo "  make test-net     - Run microVM networking and IP allocation tests"
	@echo "  make test-proxy   - Run proxy cold-start and reaper lifecycle tests"
	@echo "  make setup-firecracker - Prepare this Linux host to run apps in microVMs (uses sudo)"
	@echo "  make vm-provision - Automatically provision Lima VM with kernel, Firecracker & KVM"
	@echo "  make vm-up        - Start local Linux VM with nested KVM (Apple Silicon / Lima)"
	@echo "  make vm-down      - Stop local Lima development VM"
	@echo "  make vm-shell     - Open shell inside local Lima development VM"
	@echo "  make lint         - Run cargo fmt check and clippy with -D warnings"
	@echo "  make fmt          - Format all Rust code"
	@echo "  make dev          - Start the database and run the mini-paas server locally"
	@echo "  make demo         - Deploy the apps in examples/ to the running server"
	@echo "  make clean        - Clean target/ artifacts and temporary disk files"

up: db-up
down: db-down

db-up:
	docker compose up -d --wait db

db-down:
	docker compose down

db-reset:
	docker compose down -v
	docker compose up -d --wait db

setup-firecracker:
	sudo scripts/setup_firecracker.sh

# Apple Silicon Lima VM with hardware nested KVM
vm-provision:
	./scripts/setup_lima.sh

vm-up:
	limactl start --name=fc-dev --vm-type=vz --nested-virt=true template://ubuntu || true

vm-down:
	limactl stop fc-dev

vm-shell:
	limactl shell fc-dev

test:
	cargo test -- --nocapture

test-mock:
	cargo test --test mock_runtime_test -- --nocapture

test-disk:
	cargo test --test transmogrifier_test -- --nocapture

test-fc:
	cargo test --test firecracker_lifecycle_test -- --nocapture

test-net:
	cargo test --test network_test -- --nocapture

test-proxy:
	cargo test --test proxy_test -- --nocapture

lint:
	cargo fmt --check
	cargo clippy --all-targets --all-features -- -D warnings

fmt:
	cargo fmt

# A DATABASE_URL means you bring your own database
dev: $(if $(or $(DATABASE_URL),$(call dotenv,DATABASE_URL)),,db-up)
	@echo "Dashboard: http://localhost:$(PAAS_PORT)/panel (apps run in $(PAAS_RUNTIME))"
	cargo run --bin mini-paas

# The server must be running (`make dev`)
demo: export PAAS_SERVER_URL ?= http://localhost:$(PAAS_PORT)
demo: export ADMIN_EMAIL ?= $(or $(call dotenv,ADMIN_EMAIL),admin@example.com)
demo: export ADMIN_PASSWORD ?= $(or $(call dotenv,ADMIN_PASSWORD),admin)
demo:
	cargo build --quiet --bin paas
	scripts/demo.sh target/debug/paas

clean:
	cargo clean
	rm -rf /tmp/paas-* /tmp/test_disk*.ext4
