# Mini-PaaS Agent & Engineering Guidelines

This document establishes development conventions, architectural rules, and coding standards for all human and AI engineers working on the `mini-paas` codebase.

---

## 1. Core Engineering Rules

### Rule 1: No Absolute / Mid-File Path Calls Inside Function Bodies
* **Requirement:** Never invoke absolute or mid-file paths (such as `crate::db::create_stub_deployment(...)`, `crate::crypto::encode_hex(...)`, or `crate::mod::submodule::func(...)`) inside method or function bodies.
* **Pattern:** All imported types, functions, and traits **must be imported at the top of the file** in the `use ...;` block. Use short, unqualified names in function implementations.
* **Bad Example:**
  ```rust
  let (encrypted, nonce) = crate::crypto::encrypt_secret(&state.master_key, &value)?;
  ```
* **Good Example:**
  ```rust
  use crate::crypto::encrypt_secret;
  
  // inside function body:
  let (encrypted, nonce) = encrypt_secret(&state.master_key, &value)?;
  ```

### Rule 2: Prioritize Pure Functions & Modularity
* Functions should be deterministic, modular, and easy to unit test.
* Avoid hidden global state; pass dependencies explicitly via structs or the `AppRuntime` trait.
* Separate business logic from I/O and network handlers.

### Rule 3: Cross-Platform & Mock-First Strategy
* **macOS vs. Linux:** Never write code that assumes native Linux hypervisor/KVM access on development laptops.
* **Runtime Abstraction:** All container and microVM execution logic must adhere to the `AppRuntime` trait in `src/runtime/mod.rs`.
* **Local Testing:** Unit and proxy tests should leverage `LocalMockRuntime` (`src/runtime/mock.rs`) for sub-second, zero-dependency testing without Docker or KVM.
* **Engine Selection:** The runtime is chosen by the `PAAS_RUNTIME` env var (`mock`, `docker`, or `firecracker`) in `src/state.rs`. The server defaults to `docker` and never auto-detects. Only the Makefile picks Firecracker by itself, on machines prepared with `make setup-firecracker`.
* **Production / Linux:** Firecracker (`src/runtime/firecracker.rs`) requires a Linux host with `/dev/kvm`, the `firecracker` binary, a guest kernel (`FIRECRACKER_KERNEL_PATH`), and network devices. `make setup-firecracker` provides all of them. The server must never need root: privileged setup belongs in `scripts/setup_network.sh`, whose addresses must match `NetworkSlot` in `src/runtime/network.rs`.

### Rule 4: Leave Nothing Behind
* Whatever starts, stops or replaces an app's instance must hold its lock (`state.locks.lock(id)`), so no instance is forgotten.
* Start instances with `start_instance()` and stop them with `stop_instance()`, which keeps their logs and closes their open connections.
* Anything new that an app occupies (files, images, rows) must be deleted by `delete_app()` in `src/lifecycle.rs`.
* Every deploy has its own image and disk. Never change or delete those of the running version before the new one answers.
* Never hold uploads or app output in memory without a limit.
* Run slow blocking work (files, `std::process`) in `spawn_blocking`. On a normal task it freezes the server for everyone.

---

## 2. Makefile Automation

For developer convenience, standalone Makefile commands manage local infrastructure, testing, and formatting:

```bash
# Infrastructure Management
make up          # Start background PostgreSQL container
make down        # Stop PostgreSQL container
make db-reset    # Wipe DB volume and re-initialize fresh schema

# Testing & Verification
make test        # Run all unit, integration, and transmogrifier tests
make test-mock   # Run fast in-process mock runtime tests (<100ms)
make test-disk   # Run rootless ext4 transmogrifier tests
make test-fc     # Run Firecracker tests, which boot real microVMs if the host is prepared
make test-net    # Run microVM networking and IP allocation tests
make test-proxy  # Run proxy cold-start and reaper lifecycle tests
make lint        # Run cargo fmt check and clippy with -D warnings
make fmt         # Auto-format all Rust code
make dev         # Start the database and the mini-paas server locally (port 18080)
make demo        # Deploy the apps in examples/ to the running server
make clean       # Run cargo clean and delete /tmp/paas-* and /tmp/test_disk*.ext4

# MicroVMs on Linux
make setup-firecracker  # Install Firecracker, a guest kernel and network devices (uses sudo)

# Local Apple Silicon MicroVM Sandbox (Lima)
make vm-provision  # Provision Lima VM with kernel, Firecracker & KVM
make vm-up         # Start the Lima VM
make vm-down       # Stop the Lima VM
make vm-shell      # Open a shell inside the Lima VM
```

---

## 3. Code Quality & Pre-Flight Checklist

Before completing any task or opening a PR, always execute:

```bash
make lint && make test
```

### Integration Tests
* **Use the harness in `tests/common/mod.rs`.** `TestApp::start(runtime)` serves the real `build_router()` on a random port with a private database that is dropped afterwards. Do not assemble routers or databases by hand in tests.
* **Declare optional tools.** Start a test with `missing_tools(&[Tool::Docker, ...])` or `missing_image(...)` so it skips with a message where a tool is missing (e.g. KVM on macOS). Tests that use `TestApp` skip when PostgreSQL is not running; start it with `make up` (`make` uses port 55439; plain `cargo test` expects 5432 unless `PAAS_DB_PORT` is exported).
* **A green run may contain skips.** Look for `⚠️ Skipping test` in the output, or set `PAAS_TEST_STRICT=1` to turn skips into failures. CI (`.github/workflows/ci.yml`) does this on Linux; its macOS job allows skips.
* **Real microVM tests** all live in `tests/firecracker_lifecycle_test.rs` and share one `NetworkPool`; in separate files or pools they would compete for network devices.
* **Known bugs** are `#[ignore]`d tests with the reason. Reproduce them with `cargo test -- --ignored`, and remove the attribute when fixing one.

### Clean Up Build Artifacts
`target/` grows to several gigabytes. Once builds and checks are finished, or after opening a PR, reclaim the space:

```bash
cargo clean
```

Do this at the end of the task, not between builds, because the next build has to recompile every dependency.

---

## 4. Project Architecture

* **`src/main.rs`:** Server entry point: startup migrations, admin seeding, reaper, and listener. Refuses non-local addresses (`PAAS_HOST`) while a password or key from this repository is in use.
* **`src/lib.rs`:** Library root used by the server binary and the integration tests.
* **`src/router.rs`:** `build_router()`, the complete route table (dashboard, API, proxy).
* **`src/bin/cli.rs`:** Developer CLI (`paas`).
* **`src/runtime/mod.rs`:** `AppRuntime` trait and `RuntimeEngine` router.
* **`src/runtime/mock.rs`:** In-process TCP mock runtime for fast local unit testing on macOS.
* **`src/runtime/docker.rs`:** Bollard-based Docker container runtime engine (default).
* **`src/runtime/firecracker.rs`:** Firecracker microVM lifecycle engine.
* **`src/runtime/guest.rs`:** Init script and environment disk for microVMs. Treats image contents as untrusted.
* **`src/runtime/network.rs`:** MicroVM addresses and the pool of pre-created TAP devices.
* **`src/transmogrifier.rs`:** Rootless OCI-to-ext4 bootable MicroVM disk generator (`mkfs.ext4 -d`).
* **`src/proxy.rs`:** Dynamic reverse proxy with automated cold-start handling.
* **`src/reaper.rs`:** Background scale-to-zero garbage collection daemon.
* **`src/lifecycle.rs`:** Per-app locks, starting and stopping instances, and deleting apps with everything they occupy.
* **`src/logs.rs`:** Size-limited buffer and clean-up of app output.
* **`src/settings.rs`:** Memory and start timeout of each app, with their limits.
* **`src/tunnel.rs`:** WebSockets and other connections that outlive their request.
* **`src/crypto.rs`:** ChaCha20-Poly1305 encryption for environment variable secrets.
* **`src/db.rs`:** PostgreSQL migrations runner, admin seeding, models, and queries.
* **`src/state.rs`:** Shared application state (`AppState`) with dependency-injected runtime.
* **`src/error.rs`:** Shared `AppError` type.
* **`src/api.rs`:** Management API routes for app creation, deployment, and secret synchronization.
* **`src/panel.rs`:** Server-side rendered dashboard (Askama + HTMX).
* **`src/build.rs`:** Nixpacks image build automation (a regular module, not a Cargo build script).
* **`src/archive.rs`:** Secure `tar.zst` upload extraction.
* **`examples/`:** Small apps for `make demo`. The tests deploy them too.
* **`migrations/`:** SQLx database migrations.
* **`templates/`:** Askama HTML templates.
