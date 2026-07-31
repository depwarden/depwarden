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

COVERAGE_FLAGS := "--ignore-filename-regex 'bin/main\\.rs|src/models/_entities|migration/src'"

# Show coverage with missing lines highlighted; fails if below 100% (excludes only the binary entry-point shim)
coverage:
    cargo llvm-cov --show-missing-lines --fail-under-lines 100 {{COVERAGE_FLAGS}}

# Run all tests
test:
    cargo test -p depwarden

# Run a specific test by name filter
test-filter FILTER:
    cargo test {{FILTER}}

# Run clippy (strict)
lint:
    cargo clippy -p depwarden --all-targets --all-features

# Check formatting
fmt-check:
    cargo fmt --check

# Format code
fmt:
    cargo fmt

# Forbid clippy allow-attributes in source — fix the lint, don't suppress it
no-clippy-allow:
    #!/usr/bin/env bash
    set -uo pipefail
    hits=$(git ls-files '*.rs' | grep -vE '^(src/models/_entities/|migration/)' | xargs grep -nE '#!?\[allow\(clippy::' || true)
    if [ -n "$hits" ]; then
      echo "$hits" >&2
      echo "error: clippy allow-attributes are forbidden — fix the underlying lint instead of suppressing it." >&2
      exit 1
    fi

# Forbid setting individual clippy lints to "allow" in [workspace.lints.clippy]
no-clippy-lint-carveout:
    #!/usr/bin/env bash
    set -uo pipefail
    section=$(awk '/^\[workspace\.lints\.clippy\]/{f=1;next} /^\[/{f=0} f' Cargo.toml)
    hits=$(printf '%s\n' "$section" | grep -nE '=[[:space:]]*"allow"|level[[:space:]]*=[[:space:]]*"allow"' || true)
    if [ -n "$hits" ]; then
      echo "$hits" >&2
      echo "error: individual clippy lints must not be set to \"allow\" in [workspace.lints.clippy] — fix the code instead of silencing the lint." >&2
      exit 1
    fi

# Run everything: fmt, lint, test
check: fmt-check no-clippy-allow no-clippy-lint-carveout lint test

# ── Build ──────────────────────────────────────────────────────────────────────

# Debug build
build:
    cargo build

# Release build
release:
    cargo build --release

# ── Distribution (local static cross-builds) ──────────────────────────────────
# Build statically linked release binaries for every supported target and package
# each (binary + LICENSE + README + tracked config) into ./dist, with a .sha256.
#
# One-time setup (from macOS):
#   rustup target add aarch64-apple-darwin x86_64-apple-darwin \
#     x86_64-unknown-linux-musl aarch64-unknown-linux-musl \
#     armv7-unknown-linux-musleabihf arm-unknown-linux-musleabihf \
#     x86_64-pc-windows-gnu
#   cargo install cargo-zigbuild
#   brew install zig      # zig = cargo-zigbuild's cross C toolchain/linker.
#     # No-Homebrew alt (used here): python3 -m pip install --user ziglang
#     # — cargo-zigbuild auto-finds it via `python3 -m ziglang`, no PATH/shim needed.

DIST_DIR := "dist"
PKG_VERSION := `grep -m1 '^version' Cargo.toml | cut -d'"' -f2`
# Silence the cosmetic `linker_messages` lint on the zig cross builds: rustc passes
# `-Wl,-O1` (its default GNU-flavor link optimization) and zig's lld reports it
# "ignoring deprecated linker optimization setting '1'". Harmless — the link succeeds.
ZIG_RUSTFLAGS := "-A linker_messages"

# Build + package every target into ./dist
dist-all: dist-macos dist-linux dist-windows
    @ls -l {{DIST_DIR}}

# Remove all packaged artifacts
dist-clean:
    rm -rf {{DIST_DIR}}

# macOS: Apple Silicon + Intel (both build natively on an arm Mac)
dist-macos:
    cargo build --release --locked --bin depwarden-cli --target aarch64-apple-darwin
    @just _package aarch64-apple-darwin macos-arm64 tar.gz depwarden-cli
    cargo build --release --locked --bin depwarden-cli --target x86_64-apple-darwin
    @just _package x86_64-apple-darwin macos-x86_64 tar.gz depwarden-cli

# Linux: x86-64 + every Raspberry Pi ARM variant, fully static musl (cargo-zigbuild)
dist-linux:
    RUSTFLAGS="${RUSTFLAGS:-} {{ZIG_RUSTFLAGS}}" cargo zigbuild --release --locked --bin depwarden-cli --target x86_64-unknown-linux-musl
    @just _package x86_64-unknown-linux-musl linux-x86_64 tar.gz depwarden-cli
    RUSTFLAGS="${RUSTFLAGS:-} {{ZIG_RUSTFLAGS}}" cargo zigbuild --release --locked --bin depwarden-cli --target aarch64-unknown-linux-musl
    @just _package aarch64-unknown-linux-musl linux-arm64 tar.gz depwarden-cli
    RUSTFLAGS="${RUSTFLAGS:-} {{ZIG_RUSTFLAGS}}" cargo zigbuild --release --locked --bin depwarden-cli --target armv7-unknown-linux-musleabihf
    @just _package armv7-unknown-linux-musleabihf linux-armv7 tar.gz depwarden-cli
    RUSTFLAGS="${RUSTFLAGS:-} {{ZIG_RUSTFLAGS}}" cargo zigbuild --release --locked --bin depwarden-cli --target arm-unknown-linux-musleabihf
    @just _package arm-unknown-linux-musleabihf linux-armv6 tar.gz depwarden-cli

# Windows x86-64 (GNU ABI) via cargo-zigbuild. Self-contained .exe — depends only on
# Windows OS DLLs + the Win10+ UCRT; no MinGW runtime or VC++ redist. Not runnable on macOS.
dist-windows:
    RUSTFLAGS="${RUSTFLAGS:-} {{ZIG_RUSTFLAGS}}" cargo zigbuild --release --locked --bin depwarden-cli --target x86_64-pc-windows-gnu
    @just _package x86_64-pc-windows-gnu windows-x86_64 zip depwarden-cli.exe

# Private: stage one target's binary + docs + tracked config into dist/ + write .sha256
_package TARGET FRIENDLY EXT BIN:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p "{{DIST_DIR}}"
    name="depwarden-{{PKG_VERSION}}-{{FRIENDLY}}"
    stage="{{DIST_DIR}}/$name"
    rm -rf "$stage" && mkdir -p "$stage/config"
    cp "target/{{TARGET}}/release/{{BIN}}" "$stage/"
    cp LICENSE README.md "$stage/"
    # Only *tracked* config files — never the local (git-ignored) production.yaml.
    git ls-files 'config/*.yaml' | while IFS= read -r f; do cp "$f" "$stage/config/"; done
    archive="$name.{{EXT}}"
    if [ "{{EXT}}" = "zip" ]; then
      ( cd "{{DIST_DIR}}" && rm -f "$archive" && zip -qr "$archive" "$name" )
    else
      tar -C "{{DIST_DIR}}" -czf "{{DIST_DIR}}/$archive" "$name"
    fi
    rm -rf "$stage"
    ( cd "{{DIST_DIR}}" && shasum -a 256 "$archive" > "$archive.sha256" )
    echo "→ {{DIST_DIR}}/$archive"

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
    LOCO_ENV=development cargo loco task approve package:{{PACKAGE}} version:{{VERSION}} by:{{BY}} note:"{{NOTE}}"

# Revoke a specific version approval: just revoke requests 2.32.0
revoke PACKAGE VERSION:
    LOCO_ENV=development cargo loco task revoke package:{{PACKAGE}} version:{{VERSION}}

# Revoke all approvals for a package: just revoke-all requests
revoke-all PACKAGE:
    LOCO_ENV=development cargo loco task revoke package:{{PACKAGE}}

# ── Docker ─────────────────────────────────────────────────────────────────────

# Build the Docker image
docker-build:
    docker build -t depwarden .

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
