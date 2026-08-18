.PHONY: help up down db-up db-down db-reset test test-mock test-transmogrifier lint fmt dev clean

# Default target
help:
	@echo "Mini-PaaS Development & Testing Automation"
	@echo "=========================================="
	@echo "  make up          - Start PostgreSQL database container in background"
	@echo "  make down        - Stop PostgreSQL database container"
	@echo "  make db-reset    - Wipe DB volume and restart a fresh instance"
	@echo "  make test        - Run entire unit, integration, and transmogrifier test suite"
	@echo "  make test-mock   - Run fast in-process mock runtime tests (<100ms)"
	@echo "  make test-disk   - Run rootless ext4 transmogrifier tests"
	@echo "  make lint        - Run cargo fmt check and clippy with -D warnings"
	@echo "  make fmt         - Format all Rust code"
	@echo "  make dev         - Run the mini-paas server locally"
	@echo "  make clean       - Clean target/ artifacts and temporary disk files"

up: db-up
down: db-down

db-up:
	docker compose up -d db

db-down:
	docker compose down

db-reset:
	docker compose down -v
	docker compose up -d db

test:
	cargo test -- --nocapture

test-mock:
	cargo test --test mock_runtime_test -- --nocapture

test-disk:
	cargo test --test transmogrifier_test -- --nocapture

lint:
	cargo fmt --check
	cargo clippy --all-targets --all-features -- -D warnings

fmt:
	cargo fmt

dev:
	cargo run --bin mini-paas

clean:
	cargo clean
	rm -rf /tmp/paas-* /tmp/test_disk*.ext4
