set dotenv-load

# Default: list available commands
default:
    @just --list

# ── Development ────────────────────────────────────────────────────────────────

# Start the dev server
dev:
    LOCO_ENV=development cargo loco start

# Start with live-reload (requires cargo-watch)
watch:
    cargo watch -x 'loco start'

# ── Testing & Linting ──────────────────────────────────────────────────────────

COVERAGE_FLAGS := "--ignore-filename-regex 'bin/main\\.rs'"

# Show code coverage summary (excludes only the binary entry-point shim)
coverage:
    cargo llvm-cov --summary-only {{COVERAGE_FLAGS}}

# Show coverage with per-file detail and missing lines highlighted
coverage-full:
    cargo llvm-cov --show-missing-lines {{COVERAGE_FLAGS}}

# Open HTML coverage report in browser
coverage-html:
    cargo llvm-cov --open {{COVERAGE_FLAGS}}

# Fail if line coverage drops below 100% (use in CI)
coverage-check:
    cargo llvm-cov --summary-only --fail-under-lines 100 {{COVERAGE_FLAGS}}

# Run all tests
test:
    cargo test

# Run a specific test by name filter
test-filter FILTER:
    cargo test {{FILTER}}

# Run clippy (strict)
lint:
    cargo clippy --all-targets --all-features

# Check formatting
fmt-check:
    cargo fmt --check

# Format code
fmt:
    cargo fmt

# Run everything: fmt, lint, test
check: fmt-check lint test

# ── Build ──────────────────────────────────────────────────────────────────────

# Debug build
build:
    cargo build

# Release build
release:
    cargo build --release

# ── Database ───────────────────────────────────────────────────────────────────

# Run pending migrations
migrate:
    LOCO_ENV=development cargo loco db migrate

# Reset DB and re-run all migrations
db-reset:
    LOCO_ENV=development cargo loco db reset

# ── Quarantine management ──────────────────────────────────────────────────────

# List all versions currently in quarantine
pending:
    LOCO_ENV=development cargo loco task list_pending

# Approve a specific package version: just approve requests 2.32.0 alice
approve PACKAGE VERSION BY:
    LOCO_ENV=development cargo loco task approve package:{{PACKAGE}} version:{{VERSION}} by:{{BY}}

# Approve with a note: just approve-note requests 2.32.0 alice "verified safe"
approve-note PACKAGE VERSION BY NOTE:
    LOCO_ENV=development cargo loco task approve package:{{PACKAGE}} version:{{VERSION}} by:{{BY}} note:{{NOTE}}

# Revoke a specific version approval: just revoke requests 2.32.0
revoke PACKAGE VERSION:
    LOCO_ENV=development cargo loco task revoke package:{{PACKAGE}} version:{{VERSION}}

# Revoke all approvals for a package: just revoke-all requests
revoke-all PACKAGE:
    LOCO_ENV=development cargo loco task revoke package:{{PACKAGE}}

# ── Docker ─────────────────────────────────────────────────────────────────────

# Build the Docker image
docker-build:
    docker build -t supply_chain_proxy .

# Start via docker compose
docker-up:
    docker compose up

# Start in background
docker-up-d:
    docker compose up -d

# Stop
docker-down:
    docker compose down

# Rebuild and restart
docker-restart:
    docker compose up --build

# ── Misc ───────────────────────────────────────────────────────────────────────

# Print the proxy URL for pip config
pip-config:
    @echo "[global]"
    @echo "index-url = http://localhost:5150/simple/"

# Print the proxy URL for uv config
uv-config:
    @echo '[tool.uv]'
    @echo 'index-url = "http://localhost:5150/simple/"'
