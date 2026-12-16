# Mini-PaaS

A self-hosted Platform-as-a-Service (PaaS) built in Rust. It automates the full lifecycle of web applications using **Nixpacks** zero-config builds, sandboxed **Docker** containers, and an asynchronous reverse proxy with transparent **scale-to-zero** and cold starts on demand.

> **Status:** Docker is the default and only engine that runs real apps today. Hardware-isolated **Firecracker MicroVMs** are in development and [cannot run apps yet](#firecracker-status).

---

## Architecture Overview

```
[ Developer CLI / Web UI ]
            │ (1. Deploy code tarball)
            ▼
   [ Nixpacks Builder ] ──> [ OCI Container Image ] ──> [ Rootfs Disk: app.ext4 ]
                                   │                     (for Firecracker, experimental)
                                   ▼ (2. Cold start on first request)
[ Incoming Request ] ──► [ Axum Reverse Proxy ] ──► [ Docker Container :3000 ]
                                   │
                                   ▼ (3. Idle for >5 mins)
                           [ Reaper Daemon ] (Scale to Zero)
```

---

## Key Features

* **Multi-Engine Execution (`AppRuntime`):**
  * **Docker Runtime (`src/runtime/docker.rs`, default):** Containers with dropped capabilities, no privilege escalation, and memory and process limits.
  * **Local Mock Runtime (`src/runtime/mock.rs`):** Ultra-fast, in-process TCP runtime for sub-50ms local development on macOS without Docker or KVM.
  * **Firecracker Runtime (`src/runtime/firecracker.rs`, experimental):** Isolates each app inside its own Linux guest kernel via KVM.
* **The Image Transmogrifier (`src/transmogrifier.rs`):** Automatically converts OCI/Docker images into `ext4` MicroVM disks, without root, using `mkfs.ext4 -d`.
* **MicroVM Networking (`src/runtime/network.rs`, experimental):** Point-to-point `/30` subnets (`172.19.0.0/16`), deterministic MAC generation (`06:xx:...`), and automated RAII TAP device lifecycle guards.
* **Dynamic Routing & Scale-to-Zero (`src/proxy.rs` & `src/reaper.rs`):** Subdomain-based proxying with automatic cold-starts on incoming requests and automatic teardown of idle instances.
* **Zero-Config Builds (Nixpacks):** Automated language and runtime detection (Node.js, Python, Rust, Go, etc.) without requiring Dockerfiles.
* **Military-Grade Secret Encryption (`src/crypto.rs`):** Environment variables encrypted at rest with **ChaCha20-Poly1305** and protected in RAM with zeroizing `SecretString`.
* **Developer CLI (`paas`):** Terminal client to initialize projects, synchronize `.env` variables, and deploy code in one command.

---

## Prerequisites

* **Rust:** Latest stable toolchain (`rustup update`).
* **PostgreSQL:** Version 14+ (or start instantly with `make up`).
* **`e2fsprogs`:** Used for `mkfs.ext4` microVM disk generation (deploys to Docker work without it):
  * **macOS:** `brew install e2fsprogs`
  * **Linux:** `sudo apt-get install e2fsprogs`
* **Docker / Rancher Desktop:** Used by Nixpacks to build images and by the default runtime to run apps.
* **Nixpacks:** Install via `cargo install nixpacks` or `brew install nixpacks`.
* **Lima (Optional for Apple Silicon Macs):** `brew install lima` (for testing real nested KVM microVMs on macOS).

---

## Quickstart & Local Setup

### 1. Start Database & Run Migrations
```bash
# Start local PostgreSQL container in background
make up

# Run the server (migrations and admin user are seeded automatically)
make dev
```
The server listens on `http://0.0.0.0:8080`, with the dashboard at `/panel`. Unless configured otherwise, the admin login is `admin@example.com` / `admin`. If a port is taken, export `PAAS_PORT` (server) or `PAAS_DB_PORT` (PostgreSQL container) before running the `make` commands:
```bash
export PAAS_PORT=9090 PAAS_DB_PORT=5433
```

### 2. Environment Configuration
Create a `.env` file (optional, sensible defaults provided):
```env
PAAS_PORT=8080
PAAS_DB_PORT=5432     # Used by docker-compose and the default DATABASE_URL
# DATABASE_URL=postgres://user:password@host:5432/db  # Only for another database
PAAS_MASTER_KEY=01234567890123456789012345678901
PAAS_RUNTIME=docker  # Options: docker, mock (fake responses, no Docker needed), firecracker (experimental)
ADMIN_EMAIL=admin@example.com
ADMIN_PASSWORD=secure-password
```
The server and docker-compose read this file; the tests only read exported variables.

---

## Makefile Automation

Standalone commands manage local infrastructure, testing, and formatting:

```bash
# Infrastructure Lifecycle
make up            # Start PostgreSQL database container in background
make down          # Stop PostgreSQL container
make db-reset      # Wipe DB volume and re-initialize fresh instance

# Testing & Quality
make test          # Run entire test suite (skips tests whose tools are missing)
make test-mock     # Run fast in-process mock runtime tests (<100ms)
make test-disk     # Run rootless ext4 transmogrifier tests
make test-fc       # Run Firecracker lifecycle tests
make test-net      # Run microVM networking and IP allocation tests
make test-proxy    # Run proxy cold-start and reaper lifecycle tests
make lint          # Run cargo fmt check and clippy (-D warnings)
make fmt           # Auto-format all Rust code
make clean         # Remove build artifacts and temporary disks

# Local Apple Silicon MicroVM Sandbox (Lima)
make vm-provision  # Automatically provision Lima VM with kernel & Firecracker
make vm-up         # Start Lima development VM
make vm-down       # Stop Lima development VM
make vm-shell      # Open interactive shell inside Lima VM
```

---

## Developer CLI Workflow (`paas`)

### 1. Build and Install the CLI
```bash
cargo build --release --bin paas
sudo cp target/release/paas /usr/local/bin/
```

### 2. Authenticate
Generate an API key from the Web Dashboard at `http://localhost:8080/panel`:
```bash
paas login
```

If the server is not on `http://localhost:8080`, set its address once when logging in:
```bash
PAAS_SERVER_URL=http://localhost:9090 paas login
```

### 3. Initialize & Deploy an App
Run inside any project directory (e.g. Node.js, Python, Rust):
```bash
# Register subdomain
paas init my-app.localhost

# Push encrypted environment variables from local .env
paas env-push

# Build and deploy
paas deploy
```

Access your application live at `http://my-app.localhost:8080`!

---

## Project Structure

```
mini-paas/
├── src/
│   ├── main.rs              # Server entry point
│   ├── router.rs            # Route table shared by the server and the tests
│   ├── lib.rs               # Library root exposing core modules
│   ├── proxy.rs             # Reverse proxy, health prober & cold-start routing
│   ├── reaper.rs            # Scale-to-zero background garbage collector
│   ├── transmogrifier.rs    # Rootless OCI-to-ext4 disk generator (mkfs.ext4 -d)
│   ├── crypto.rs            # ChaCha20-Poly1305 encryption & hex encoding
│   ├── db.rs                # PostgreSQL migrations, models & queries
│   ├── state.rs             # Shared AppState with dependency injection
│   ├── api.rs               # Management API for CLI deployments and env sync
│   ├── panel.rs             # Server-side rendered dashboard (Askama + HTMX)
│   ├── build.rs             # Nixpacks image build automation
│   ├── archive.rs           # Secure tar.zst archive extraction (tar-bomb defense)
│   ├── runtime/
│   │   ├── mod.rs           # AppRuntime trait & RuntimeEngine router
│   │   ├── mock.rs          # In-process TCP mock runtime for macOS dev
│   │   ├── firecracker.rs   # Firecracker microVM process & SDK orchestrator
│   │   ├── network.rs       # /30 IP subnet allocator, MAC hashing & TAP guards
│   │   └── docker.rs        # Bollard-based Docker runtime engine
│   └── bin/
│       └── cli.rs           # Developer CLI implementation (`paas`)
├── migrations/              # SQLx database migrations
├── templates/               # Server-side Askama HTML templates
├── tests/                   # Integration tests and shared harness (tests/common)
├── scripts/
│   └── setup_lima.sh        # One-click Lima KVM provisioner for Apple Silicon
├── firecracker_migration.md # Architectural blueprint & migration roadmap
├── Makefile                 # Developer build & test automation
└── AGENTS.md                # AI and human contributor engineering guidelines
```

---

## Testing & Verification

The project enforces zero-warning compliance across formatting, linting, and tests:

```bash
make lint && make test
```
Tests that need PostgreSQL, Docker, Nixpacks, `mkfs.ext4` or KVM are skipped when those are missing. Set `PAAS_TEST_STRICT=1` to fail instead of skipping. CI runs the suite on Linux (strict) and macOS.

### Firecracker Status
`PAAS_RUNTIME=firecracker` cannot run apps yet. The remaining gaps each have an ignored test; run them with `cargo test -- --ignored`:
* App disks have no `/init`, so the guest kernel panics at boot.
* The default network mode never creates the network device it attaches.
* The proxy connects to `127.0.0.1`, where the microVM is not reachable.
