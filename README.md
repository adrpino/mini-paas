# Mini-PaaS

A self-hosted Platform-as-a-Service (PaaS) built in Rust. It automates the full lifecycle of web applications using **Nixpacks** zero-config builds, sandboxed **Docker** containers, and an asynchronous reverse proxy with transparent **scale-to-zero** and cold starts on demand.

> **Status:** Docker is the default engine. On Linux hosts with KVM, apps can run in hardware-isolated **Firecracker MicroVMs** instead: see [Running Apps in MicroVMs](#running-apps-in-microvms-linux).

---

## Architecture Overview

```
[ Developer CLI / Web UI ]
            │ (1. Deploy code tarball)
            ▼
   [ Nixpacks Builder ] ──> [ OCI Container Image ] ──> [ Rootfs Disk: app.ext4 ]
                                   │                           (for Firecracker)
                                   ▼ (2. Cold start on first request)
[ Incoming Request ] ──► [ Axum Reverse Proxy ] ──► [ Docker Container or MicroVM :3000 ]
                                   │
                                   ▼ (3. Idle for >5 mins)
                           [ Reaper Daemon ] (Scale to Zero)
```

---

## Key Features

* **Multi-Engine Execution (`AppRuntime`):**
  * **Docker Runtime (`src/runtime/docker.rs`, default):** Containers with dropped capabilities, no privilege escalation, and memory and process limits.
  * **Local Mock Runtime (`src/runtime/mock.rs`):** Ultra-fast, in-process TCP runtime for sub-50ms local development on macOS without Docker or KVM.
  * **Firecracker Runtime (`src/runtime/firecracker.rs`, Linux):** Isolates each app inside its own Linux guest kernel via KVM.
* **The Image Transmogrifier (`src/transmogrifier.rs`):** Automatically converts OCI/Docker images into bootable `ext4` MicroVM disks, without root, using `mkfs.ext4 -d` and a generated init script (`src/runtime/guest.rs`).
* **MicroVM Networking (`src/runtime/network.rs`):** One pre-created TAP device and private `/30` subnet (`10.231.0.0/16`) per microVM, so the server needs no root. Guests reach the internet, but not each other, the host or the local network.
* **Dynamic Routing & Scale-to-Zero (`src/proxy.rs` & `src/reaper.rs`):** Subdomain-based proxying with automatic cold-starts on incoming requests and automatic teardown of idle instances.
* **Safe Deploys:** A new version starts next to the running one, and visitors only move over once it answers. If it fails to start, the old version keeps running and `paas deploy` shows what the new one printed.
* **WebSockets (`src/tunnel.rs`):** Proxied like normal requests. Their traffic keeps the app awake; after 5 minutes without any, they are closed.
* **App Logs:** The dashboard shows what each app prints, live, and keeps the output of its last stopped instance (64 KB each), so you can see why it crashed.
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
* **Node.js:** Needed to compile the server, because a build dependency generates code with `npx`.
* **Nixpacks:** Install via `cargo install nixpacks` or `brew install nixpacks`.
* **Lima (Optional for Apple Silicon Macs):** `brew install lima` (for testing real nested KVM microVMs on macOS).

---

## Quickstart & Local Setup

### 1. Start Database & Run Migrations
```bash
make dev
```
This starts PostgreSQL in Docker, then the server, which sets up the database and admin user. The dashboard is at `http://localhost:18080/panel`. Unless configured otherwise, the admin login is `admin@example.com` / `admin`, and only your own computer can connect.

The `make` commands use port 18080 for the server and 55439 for PostgreSQL, and run apps in microVMs if the machine is [prepared for them](#running-apps-in-microvms-linux), otherwise in Docker. To change any of this, export the variables below or put them in `.env`.

To see some apps running, deploy the Node.js, Python and static site examples from `examples/` in another terminal:
```bash
make demo
```
Then open `http://node.localhost:18080`, `http://python.localhost:18080` and `http://static.localhost:18080`.

### 2. Environment Configuration
Create a `.env` file (optional, sensible defaults provided):
```env
PAAS_PORT=18080
PAAS_DB_PORT=55439    # Used by docker-compose and the default DATABASE_URL
# DATABASE_URL=postgres://user:password@host:5432/db  # Only for another database
# PAAS_HOST=0.0.0.0   # Let other computers connect, see below
# PAAS_MASTER_KEY=    # Encrypts app secrets. Changing it makes stored secrets unreadable
PAAS_RUNTIME=docker  # Options: docker, mock (fake responses, no Docker needed), firecracker (Linux with KVM)
ADMIN_EMAIL=admin@example.com
# ADMIN_PASSWORD=     # Applied every time the server starts
```
The server and docker-compose read this file; the tests only read exported variables.

**Letting other computers connect:** set `PAAS_HOST=0.0.0.0`, a private `ADMIN_PASSWORD`, and a `PAAS_MASTER_KEY` from `openssl rand -hex 16`. The server refuses to start with the public defaults on such an address. It cannot tell when a reverse proxy such as Caddy on the same machine makes it public, so set them in that case too.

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
make dev           # Start the database and the server
make demo          # Deploy the apps in examples/ to the running server
make clean         # Remove build artifacts and temporary disks

# MicroVMs
make setup-firecracker  # Prepare this Linux host to run apps in microVMs (uses sudo)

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
Generate an API key from the Web Dashboard at `http://localhost:18080/panel`, then log in. The server address is remembered:
```bash
PAAS_SERVER_URL=http://localhost:18080 paas login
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

# Show or change the app's limits (also under Settings in the dashboard)
paas settings --memory 512 --start-timeout 30
```

Access your application live at `http://my-app.localhost:18080`!

Apps must listen on the port in the `PORT` environment variable, which is always 3000. By default they get 128 MB of memory and 15 seconds to answer after starting. If yours does not start, open its **Logs** in the dashboard.

During a deploy, both versions run for a moment. If yours changes a database when it starts, the old version must be able to cope with that.

Scripts can set `PAAS_API_KEY` instead of running `paas login`.

Deleting an app in the dashboard also deletes its image, build cache, microVM disk, secrets and logs.

---

## Running Apps in MicroVMs (Linux)

Needs a Linux host with systemd and `/dev/kvm`. Prepare it once:
```bash
make setup-firecracker
```
This installs Firecracker and a guest kernel, adds you to the `kvm` group (log in again afterwards), and installs a service that creates the network devices and firewall rules at every boot. Then start the server as your normal user:
```bash
make dev
```
Apps deployed while running on Docker work too, as long as their disk is still in `FIRECRACKER_DISKS_DIR`. With `make dev` that is `~/.mini-paas/disks`. If you run the server another way, set it, because it defaults to a folder in `/tmp` that is usually emptied on reboot.

**Good to know**
* Up to 32 microVMs run at once. A deploy briefly needs one more than usual. For more, run `sudo PAAS_TAP_COUNT=100 scripts/setup_firecracker.sh`.
* Apps cannot connect to the host or to private addresses, so a database must be reachable over the internet.
* Apps run as root inside their microVM, whatever user the image specifies. Images need `/bin/sh` and `mount`, which Nixpacks images have.
* Files an app writes stay on its disk between cold starts, and are lost on the next deploy.
* If the server is killed with `kill -9`, its microVMs keep running until you stop them with `pkill firecracker`.
* Firecracker's own hardening (the `jailer`) is not used yet, so do not treat this as ready for hostile tenants.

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
│   ├── lifecycle.rs         # Starting, stopping and deleting apps without leftovers
│   ├── logs.rs              # Size-limited app output
│   ├── settings.rs          # Memory and start timeout per app
│   ├── tunnel.rs            # WebSockets and other upgraded connections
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
│   │   ├── guest.rs         # Init script and environment disk for microVMs
│   │   ├── network.rs       # MicroVM addresses and the pool of TAP devices
│   │   └── docker.rs        # Bollard-based Docker runtime engine
│   └── bin/
│       └── cli.rs           # Developer CLI implementation (`paas`)
├── examples/                # Small apps for `make demo`, also used by the tests
├── migrations/              # SQLx database migrations
├── templates/               # Server-side Askama HTML templates
├── tests/                   # Integration tests and shared harness (tests/common)
├── scripts/
│   ├── setup_firecracker.sh # Prepares a Linux host for microVMs
│   ├── demo.sh              # Deploys the examples (`make demo`)
│   ├── setup_network.sh     # Creates microVM network devices and firewall rules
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
Tests that need PostgreSQL, Docker, Nixpacks, `mkfs.ext4` or Firecracker are skipped when those are missing. Set `PAAS_TEST_STRICT=1` to fail instead of skipping. CI runs the suite on Linux (strict, with real microVMs) and macOS.
