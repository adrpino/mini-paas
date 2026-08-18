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
* **Production / Linux:** Hardware-level virtualization (Firecracker) activates on Linux/KVM hosts.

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
make lint        # Run cargo fmt check and clippy with -D warnings
make fmt         # Auto-format all Rust code
make dev         # Start the mini-paas router server locally
make clean       # Clean build artifacts and temporary ext4 disks
```

---

## 3. Code Quality & Pre-Flight Checklist

Before completing any task or opening a PR, always execute:

```bash
make lint && make test
```

---

## 4. Project Architecture

* **`src/runtime/mod.rs`:** `AppRuntime` trait and `RuntimeEngine` router.
* **`src/runtime/mock.rs`:** In-process TCP mock runtime for fast local unit testing on macOS.
* **`src/runtime/docker.rs`:** Bollard-based Docker container runtime engine.
* **`src/transmogrifier.rs`:** Rootless OCI-to-ext4 MicroVM disk generator (`mkfs.ext4 -d`).
* **`src/proxy.rs`:** Dynamic reverse proxy with automated cold-start handling.
* **`src/reaper.rs`:** Background scale-to-zero garbage collection daemon.
* **`src/crypto.rs`:** ChaCha20-Poly1305 encryption for environment variable secrets.
* **`src/state.rs`:** Shared application state (`AppState`) with dependency-injected runtime.
* **`src/api.rs`:** Management API routes for deployment and secret synchronization.
* **`src/panel.rs`:** Server-side rendered dashboard (Askama + HTMX).
* **`src/build.rs`:** Nixpacks image build automation.
