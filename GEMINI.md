# Mini-PaaS Coding Standards

1.  **Code Organization:** Group related files into modules (e.g., `src/runtime/mod.rs` and `src/runtime/docker.rs` instead of loose files in `src/`).
2.  **No Fully Qualified Paths:** Do not use inline fully qualified function calls (e.g., `crate::crypto::encrypt_secret()`). Always declare explicit `use` statements at the top of the file (e.g., `use crate::crypto::encrypt_secret;`).
3.  **Clippy & Formatting:** Code must satisfy `cargo clippy` with no warnings and be properly formatted using `cargo fmt` (`rustfmt`). Treat warnings as errors during development.
4.  **No Unapproved Dependencies:** Do NOT add new dependencies (via `cargo add` or by modifying `Cargo.toml`) UNLESS explicitly approved by the user. Look for standard library or native language alternatives first (e.g., using an Enum instead of a `dyn Trait`).
5.  **Fix, Don't Downgrade:** If you encounter a problem with PostgreSQL (or other infrastructure), do not downgrade the version. Read the logs, search online, and fix the root cause of the error.
