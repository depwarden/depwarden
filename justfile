set dotenv-load
set positional-arguments := true

# Default: list available commands
default:
    @just --list

# Install pinned dev tools not covered by rust-toolchain.toml. Idempotent —
# `cargo install` skips a matching version. taplo powers no-clippy-lint-carveout.
setup:
    cargo install taplo-cli --locked --version 0.10.0

# ── Development ────────────────────────────────────────────────────────────────

# Start the dev server
dev:
    LOCO_ENV=development cargo loco start

# Start with live-reload (requires cargo-watch)
watch:
    cargo watch -x 'loco start'

# ── Testing & Linting ──────────────────────────────────────────────────────────

COVERAGE_FLAGS := "--ignore-filename-regex 'bin/main\\.rs|src/models/_entities|migration/src'"

# Show coverage with missing lines highlighted; fails if below 100% (excludes the binary
# entry-point shim, src/models/_entities (SeaORM-generated), and migration/src
# (boilerplate migrations) — see CLAUDE.md's documented coverage exclusions)
coverage:
    cargo llvm-cov --show-missing-lines --fail-under-lines 100 {{COVERAGE_FLAGS}}

# Run all tests
test:
    cargo test -p depwarden

# Run a specific test by name filter
test-filter FILTER:
    cargo test -p depwarden {{FILTER}}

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
    pat='#!?\[[[:space:]]*(allow|expect|cfg_attr[[:space:]]*\([^]]*(allow|expect))[[:space:]]*\([[:space:]]*clippy::'
    hits=$(git ls-files -z '*.rs' | grep -zvE '^(src/models/_entities/|migration/)' | xargs -0 -r grep -zHnE "$pat" | tr '\0' '\n' || true)
    if [ -n "$hits" ]; then
      echo "$hits" >&2
      echo "error: clippy allow-attributes are forbidden — fix the underlying lint instead of suppressing it." >&2
      exit 1
    fi

# Forbid setting individual clippy lints to "allow" in [workspace.lints.clippy].
# Sole sanctioned exception: multiple_crate_versions (transitive dups forced by
# loco-rs — see the note beside it in Cargo.toml). Any other "allow" fails.
# Uses taplo to parse the manifest into JSON so every TOML spelling of the same
# key (sub-tables, dotted keys, whitespace, comments) normalizes to one tree —
# a text scan can't cover them all. Needs `taplo`, auto-installed via `just setup`.
no-clippy-lint-carveout:
    #!/usr/bin/env bash
    set -uo pipefail
    export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
    command -v taplo >/dev/null || just setup
    command -v taplo >/dev/null || { echo "error: taplo unavailable and 'just setup' did not install it onto PATH — cannot verify lint carve-outs (failing closed)." >&2; exit 1; }
    errfile=$(mktemp); trap 'rm -f "$errfile"' EXIT
    if json=$(taplo get -f Cargo.toml -o json 'workspace.lints.clippy' 2>"$errfile"); then
      :
    elif grep -q 'no values matched the pattern' "$errfile"; then
      json='{}'   # no [workspace.lints.clippy] table at all — legitimately empty
    else
      cat "$errfile" >&2
      echo "error: taplo could not parse Cargo.toml — cannot verify lint carve-outs (failing closed)." >&2
      exit 1
    fi
    bad=$(printf '%s' "$json" | python3 -c '
    import json, sys
    lints = json.load(sys.stdin)
    if not isinstance(lints, dict):
        sys.exit("error: workspace.lints.clippy is not a table")
    for name, spec in lints.items():
        level = spec.get("level") if isinstance(spec, dict) else spec
        if level == "allow" and name != "multiple_crate_versions":
            print(name)
    ') || { echo "error: failed to evaluate workspace.lints.clippy — cannot verify carve-outs (failing closed)." >&2; exit 1; }
    if [ -n "$bad" ]; then
      printf '%s\n' "$bad" >&2
      echo "error: the above clippy lint(s) are set to \"allow\" in [workspace.lints.clippy] — fix the code instead of silencing the lint (only multiple_crate_versions is exempt)." >&2
      exit 1
    fi

# Forbid raw/hand-written SQL in src/tests (including tests) — force DB errors
# via real schema (a bare or partial-migration in-memory DB), a genuine
# constraint violation, or a read-only-reopened connection instead. No
# exemption for tests: a raw SQL string bypasses SeaORM's typed query builder
# and drifts from the tracked migrations, which is exactly the risk this
# forbids. migration/src/ and _entities/ are boilerplate/generated (same
# CodeScene-exclusion convention as CLAUDE.md) and use the ORM's own schema
# builder anyway, not hand-written SQL strings.
no-raw-sql:
    #!/usr/bin/env bash
    set -uo pipefail
    pat='execute_unprepared[[:space:]]*\(|Statement::from_string[[:space:]]*\(|Statement::from_sql_and_values[[:space:]]*\(|\.execute[[:space:]]*\([[:space:]]*Statement'
    hits=$(git ls-files -z '*.rs' | grep -zvE '^(src/models/_entities/|migration/src/)' | xargs -0 -r grep -zHnE "$pat" | tr '\0' '\n' || true)
    if [ -n "$hits" ]; then
      echo "$hits" >&2
      echo "error: raw SQL is forbidden (including in tests) — force DB errors via real schema (bare/partial migrations), a genuine constraint violation, or a read-only-reopened connection instead." >&2
      exit 1
    fi

# Fail if any clippy.toml or .clippy.toml exists, tracked or not (clippy reads either
# name either way; clippy config belongs in Cargo.toml [workspace.lints])
no-banned-files:
    #!/usr/bin/env bash
    set -uo pipefail
    banned=$(find . \( -name 'clippy.toml' -o -name '.clippy.toml' \) -not -path '*/target/*' -not -path '*/.git/*')
    if [ -n "$banned" ]; then
      echo "$banned" >&2
      echo "error: banned clippy.toml/.clippy.toml present — put clippy config in Cargo.toml [workspace.lints], not clippy.toml." >&2
      exit 1
    fi

# Fail if any given .rs file scores below CodeScene Code Health 10.0 (9+ is not
# "good enough" — see CLAUDE.md §Code Health). Staged files are passed by the
# prek hook; with no args, scans all tracked .rs. Non-scorable files (stubs
# that score null) are skipped. Required locally: the `cs` CLI must be present
# and healthy, or this fails closed — a dev machine without `cs` doesn't get a
# free pass (ask the user to install it; see CLAUDE.md "ask before installing
# tools"). Skipped entirely in CI (detected via $CI, set by GitHub Actions):
# the hosted CodeScene Code Health Review PR check is the enforcement there.
health *FILES:
    #!/usr/bin/env bash
    set -uo pipefail
    if [ -n "${CI:-}" ]; then
      echo "note: CI detected — skipping local Code Health gate (hosted CodeScene check applies instead)." >&2
      exit 0
    fi
    cs=$(command -v cs || echo "$HOME/.local/bin/cs")
    if [ ! -x "$cs" ]; then
      echo "error: CodeScene 'cs' CLI not found — required locally (CLAUDE.md §Code Health). Ask the user to install it rather than working around it." >&2
      exit 1
    fi
    export CS_DISABLE_VERSION_CHECK=1
    files=()
    if [ "$#" -eq 0 ]; then
      while IFS= read -r -d '' f; do
        files+=("$f")
      done < <(git ls-files -z '*.rs' | grep -zvE '^(src/models/_entities/|migration/)')
    else
      files=("$@")
    fi
    fail=0
    for f in "${files[@]}"; do
      case "$f" in src/models/_entities/*|migration/*) continue;; esac
      [ -f "$f" ] || continue
      if ! raw=$("$cs" review --output-format json "$f" 2>/dev/null); then
        echo "error: 'cs review' failed for $f (failing closed — cs is present but errored)." >&2
        fail=1
        continue
      fi
      if ! score=$(printf '%s' "$raw" | python3 -c 'import sys, json; d = json.load(sys.stdin); sys.exit("missing score key") if "score" not in d else print("null" if d["score"] is None else d["score"])' 2>/dev/null); then
        echo "error: could not parse 'cs review' output for $f (failing closed — cs is present but returned unexpected output)." >&2
        fail=1
        continue
      fi
      [ "$score" = "null" ] && continue
      if ! [[ "$score" =~ ^[0-9]+(\.[0-9]+)?([eE][+-]?[0-9]+)?$ ]]; then
        echo "error: 'cs review' returned a non-numeric score for $f: $score (failing closed)." >&2
        fail=1
        continue
      fi
      if awk "BEGIN{exit !($score < 10.0)}"; then
        echo "Code Health $score (< 10.0): $f" >&2
        fail=1
      fi
    done
    if [ "$fail" = "1" ]; then
      echo "error: Code Health gate failed — see above (CLAUDE.md §Code Health: 9+ is not \"good enough\")." >&2
      exit 1
    fi

# Run everything: fmt, lint, health, test
check: fmt-check no-clippy-allow no-clippy-lint-carveout no-banned-files no-raw-sql lint health test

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
BIN := "depwarden"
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
    cargo build --release --locked --bin {{BIN}} --target aarch64-apple-darwin
    @just _package aarch64-apple-darwin macos-arm64 tar.gz {{BIN}}
    cargo build --release --locked --bin {{BIN}} --target x86_64-apple-darwin
    @just _package x86_64-apple-darwin macos-x86_64 tar.gz {{BIN}}

# Linux: x86-64 + every Raspberry Pi ARM variant, fully static musl (cargo-zigbuild)
dist-linux:
    RUSTFLAGS="${RUSTFLAGS:-} {{ZIG_RUSTFLAGS}}" cargo zigbuild --release --locked --bin {{BIN}} --target x86_64-unknown-linux-musl
    @just _package x86_64-unknown-linux-musl linux-x86_64 tar.gz {{BIN}}
    RUSTFLAGS="${RUSTFLAGS:-} {{ZIG_RUSTFLAGS}}" cargo zigbuild --release --locked --bin {{BIN}} --target aarch64-unknown-linux-musl
    @just _package aarch64-unknown-linux-musl linux-arm64 tar.gz {{BIN}}
    RUSTFLAGS="${RUSTFLAGS:-} {{ZIG_RUSTFLAGS}}" cargo zigbuild --release --locked --bin {{BIN}} --target armv7-unknown-linux-musleabihf
    @just _package armv7-unknown-linux-musleabihf linux-armv7 tar.gz {{BIN}}
    RUSTFLAGS="${RUSTFLAGS:-} {{ZIG_RUSTFLAGS}}" cargo zigbuild --release --locked --bin {{BIN}} --target arm-unknown-linux-musleabihf
    @just _package arm-unknown-linux-musleabihf linux-armv6 tar.gz {{BIN}}

# Windows x86-64 (GNU ABI) via cargo-zigbuild. Self-contained .exe — depends only on
# Windows OS DLLs + the Win10+ UCRT; no MinGW runtime or VC++ redist. Not runnable on macOS.
dist-windows:
    RUSTFLAGS="${RUSTFLAGS:-} {{ZIG_RUSTFLAGS}}" cargo zigbuild --release --locked --bin {{BIN}} --target x86_64-pc-windows-gnu
    @just _package x86_64-pc-windows-gnu windows-x86_64 zip {{BIN}}.exe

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
    if command -v sha256sum >/dev/null 2>&1; then
      ( cd "{{DIST_DIR}}" && sha256sum "$archive" > "$archive.sha256" )
    elif command -v shasum >/dev/null 2>&1; then
      ( cd "{{DIST_DIR}}" && shasum -a 256 "$archive" > "$archive.sha256" )
    else
      echo "error: neither sha256sum nor shasum found — cannot write $archive.sha256" >&2
      exit 1
    fi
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
