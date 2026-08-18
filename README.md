# Mini-PaaS

A self-hosted Platform-as-a-Service (PaaS) built with Rust. It automates the lifecycle of web applications using Docker and Nixpacks, featuring a reverse proxy with automatic cold-starts, encrypted secret management, and a dedicated CLI.

## Current State

The project is functionally complete according to the initial architectural blueprint. It consists of three primary components:

1.  **Core Server**: An Axum-based orchestrator that handles reverse proxying, Docker container management, and the management API.
2.  **Admin UI**: A server-side rendered dashboard (Askama + HTMX) for visual management of deployments and security credentials.
3.  **CLI Tool**: A terminal interface for developers to initialize projects, manage environment variables, and deploy code.

## Key Features

*   **Dynamic Routing**: Reverse proxy that routes incoming requests based on the HTTP Host header.
*   **Scale-to-Zero**: Automatic container shutdown for idle applications and transparent cold-starts on new requests.
*   **Nixpacks Integration**: Automated detection and building of application environments (Node.js, Python, Rust, etc.) without manual Dockerfiles.
*   **Security**:
    *   API Key authentication for all management operations.
    *   Environment variables encrypted at rest using ChaCha20-Poly1305.
    *   SHA-256 hashing for API key storage.
*   **Secret Injection**: Encrypted secrets are decrypted at runtime and injected into containers as native environment variables.

## Prerequisites

*   Docker Engine (or Rancher Desktop / Colima)
*   PostgreSQL
*   Rust (Latest Stable)
*   Nixpacks binary installed in PATH

## Setup

1.  **Environment Configuration**:
    Create a `.env` file in the root directory:
    ```env
    DATABASE_URL=postgres://user:password@localhost:5432/minipaas
    PAAS_MASTER_KEY=your-32-character-master-key-here
    ADMIN_EMAIL=admin@example.com
    ADMIN_PASSWORD=secure-password
    ```

2.  **Database Initialization**:
    Run the setup script to create tables and seed the admin user:
    ```bash
    cargo run --bin setup_db
    ```

3.  **Start the Server**:
    ```bash
    cargo run --bin mini-paas
    ```
    The server listens on port 8080 by default.

## Usage

### Web Interface
Access the dashboard at `http://localhost:8080/panel`. Log in with your admin credentials to manage deployments and generate API keys.

### CLI Workflow

1.  **Install the CLI**:
    ```bash
    cargo build --release --bin paas
    cp target/release/paas /usr/local/bin/
    ```

2.  **Login**:
    Authenticate with an API key generated from the UI:
    ```bash
    paas login
    ```

3.  **Initialize a Project**:
    Run this inside your application folder:
    ```bash
    paas init <subdomain>.localhost
    ```

4.  **Sync Secrets**:
    Push local `.env` variables to the encrypted server storage:
    ```bash
    paas env-push
    ```

5.  **Deploy**:
    Upload the current directory for building and deployment:
    ```bash
    paas deploy
    ```

## Development and Testing

The project includes a comprehensive suite of unit and integration tests covering encryption, Docker orchestration, and API logic.

```bash
# Run all tests
cargo test

# Run specific integration tests
cargo test --test proxy_test
cargo test --test api_test
```

## Project Structure

*   `src/main.rs`: Server entry point and route definitions.
*   `src/proxy.rs`: Reverse proxy and cold-start logic.
*   `src/api.rs`: Management API for CLI interactions.
*   `src/panel.rs`: Admin UI handlers and templates.
*   `src/docker.rs`: Docker Engine abstraction.
*   `src/crypto.rs`: Encryption and hex utilities.
*   `src/bin/cli.rs`: CLI implementation.
