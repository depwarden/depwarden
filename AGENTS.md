# Agentic Guidance

This file provides guidance to AI agents when working with code in this repository.

## General Instructions

- Be brief
- Use TDD
- No comments in Rust code — let clever, descriptive names carry the intent instead. Exception: public
  items may carry `///` doc comments (documenting the API is fine), and public functions must document
  `# Errors` (when returning `Result`) and `# Panics` (when they can panic). (Config files like
  `Cargo.toml` and the `justfile` may carry explanatory comments.)

## What this is

A transparent **PyPI proxy** (crate `depwarden`; repo dir `depwarden`) that mitigates
supply-chain attacks by hiding new package versions until they clear a configurable **delay
window** (or are manually approved). Clients point `pip`/`uv` at the proxy with no other changes;
quarantined versions are simply invisible (stripped from the index, 404 if none remain). Built on
**Loco.rs** (Axum + SeaORM). See `README.md` for the product overview, usage, and roadmap (v2 npm,
v3 AI analysis).

## Build environment

Rust is installed via **Homebrew rustup**: only `rustup` is on `PATH` (`/opt/homebrew/bin`); the
`cargo`/`rustc`/`rustfmt`/`cargo-clippy` proxies live in the keg bin `/opt/homebrew/opt/rustup/bin`.
The `PATH` export lives in `~/.zshenv`. If a bare `cargo` command fails to resolve, prepend it for the
one command: `export PATH="/opt/homebrew/opt/rustup/bin:$PATH"`. (A stale session inherits its `PATH`
from the launching shell's snapshot — refresh the *launching* shell with `exec zsh`, not Claude
Code; never hand-edit `~/.claude/shell-snapshots/`.)

## Commands

The `justfile` wraps everything; `.cargo/config.toml` aliases `cargo loco` → `cargo run --`.

- `just setup` — install pinned dev tools not covered by `rust-toolchain.toml` (currently `taplo`, used
  by the `no-clippy-lint-carveout` hook); idempotent, and auto-run by that hook if `taplo` is missing
- `just dev` — run the dev server (`LOCO_ENV=development cargo loco start`), listens on `:5150`
- `just test` — `cargo test` (all unit + integration tests)
- `just test-filter FILTER` — run tests matching a name, e.g. `just test-filter filter_index`
- `just lint` — `cargo clippy --all-targets --all-features` (lint levels are set in-source, see below)
- `just fmt-check` / `just fmt` — check / apply formatting
- `just check` — `fmt-check` + `no-clippy-allow` + `no-clippy-lint-carveout` + `no-banned-files` +
  `no-raw-sql` + `lint` + `health` + `test` (run before considering work done)
- `just coverage` — coverage report with missing lines shown; **enforces 100% (fails below) and gates
  CI-equivalent quality** (excludes `src/bin/main.rs`, `src/models/_entities`, and `migration/src`)
- `just migrate` / `just db-reset` — run / reset migrations (`auto_migrate: true` also runs them on boot)
- Quarantine management (Loco tasks): `just pending`, `just approve PKG VER BY`, `just approve-note PKG VER BY NOTE`, `just revoke PKG VER`, `just revoke-all PKG`

Tasks can also be invoked directly: `cargo loco task approve package:requests version:2.32.0 by:alice [note:"..."]`.

CI (`.github/workflows/CI.yml`) has three parallel jobs: `lint` runs `prek` (which in turn runs
`fmt --check`, `clippy`, and other repo hooks), `test` runs `just test`, and `coverage` runs `just
coverage`.

## Coverage gate is a hard constraint

This project maintains **100% line coverage** (`just coverage`). This is why every module has
an exhaustive `#[cfg(test)]` block that deliberately exercises error branches (`?` propagation,
`map_err` closures, `None` arms). **Any new code path must come with a test that covers it**, including
its failure modes. Common techniques used here to hit error paths:

- Bare in-memory SQLite (`sqlite::memory:` with no schema) to force `DbErr` from SeaORM. For a
  **partial** schema, invoke one specific migration's `up()` directly via `SchemaManager` (e.g.
  `migration::m20240101_000001_create_package_versions::Migration.up(&SchemaManager::new(&db))`) —
  never a raw `CREATE TABLE` string; see the raw-SQL ban below.
- `mockito` upstream returning 503/404/truncated bodies to exercise HTTP error handling.
- A temp-file SQLite DB, schema applied via the real migration(s)' `up()`, then **reopened
  read-only** (`sqlite://<path>?mode=ro`) to make a write (e.g. an `INSERT`) fail for real while
  reads still succeed — used instead of a `CREATE TRIGGER ... RAISE(ABORT, ...)` hack.

**No raw SQL, anywhere, including tests** (`just no-raw-sql`, wired into `just check` and a prek
pre-commit hook): `execute_unprepared`, `Statement::from_string`, `Statement::from_sql_and_values`,
and `.execute(Statement...)` are all forbidden outside `src/models/_entities/` (SeaORM-generated)
and `migration/src/` (boilerplate migrations, using SeaORM's own schema-builder API, not
hand-written SQL strings). A raw SQL string bypasses the typed query builder and can drift from the
tracked migrations — exactly the risk this forbids, in test code too. Use the techniques above
instead.

## Architecture

Layered, dependencies point downward. Guiding rule: **the service layer must not know how it was
invoked** — business logic must be indistinguishable whether reached over HTTP or from the CLI.

- **Delivery layer** — HTTP controllers *and* CLI task shells. Owns arg parsing, content negotiation,
  status / exit codes, output formatting. No business rules.
- **Service layer** — the approval filter plus the pure functions each task keeps *separate* from its
  `Task::run`. Take a DB connection + plain args, return data (or a typed outcome); unit-testable with
  no delivery layer. Domain decisions live here so a second delivery mechanism reuses them copy-paste-free.
- **Model layer** — dumb: ORM entities + thin query helpers, validation/constraints only.
  `src/models/_entities/` is SeaORM-generated — don't hand-edit.

The empty Loco stub modules (`src/{data,mailers,views,workers,initializers}/mod.rs`, declared in
`src/lib.rs`) and the unused `mailer:` / `auth:` (JWT) config blocks are **retained on purpose** —
reserved for planned user accounts, password-reset email, and a web UI for managing approvals. They
look like SaaS-starter cruft; do not propose deleting them.

The core is the **approval filter** (`src/filter.rs`), not generic proxying: a version is served iff an
exact `(package, version)` manual approval exists **or** `uploaded_at + delay_days <= now` (no
package-wide approval). Safe defaults: unknown upload times are lazily fetched from upstream and cached;
if that fetch fails, unknown versions are blocked but the error is swallowed (cached/approved versions
still serve); files with unparseable versions pass through.

## Config

Loco YAML per env (`config/{development,test,production}.yaml`); proxy settings under `settings.proxy`
(`delay_days`, `upstream_url`), overridable via `LOCO_` env vars. **Test uses `delay_days: 0`** — every
version serves immediately unless a test overrides it.

## Release builds

`just dist-all` cross-builds **7 statically linked** release binaries into `./dist/` (each a
`.tar.gz`/`.zip` of binary + LICENSE + README + tracked `config/*.yaml`, plus a `.sha256`). Recipes:
`dist-macos`, `dist-linux`, `dist-windows`, `dist-all`, `dist-clean`. Local tooling only — **no CI
release workflow** by design.

- macOS `aarch64`/`x86_64` — native `cargo build`.
- Linux `x86_64`/`aarch64-musl` + `armv7`/`arm-musleabihf` (all Raspberry Pi) — via `cargo-zigbuild`.
- Windows `x86_64-pc-windows-gnu` (**GNU ABI, not MSVC** — MSVC needs an LLVM install that can't land
  here) — via `cargo-zigbuild`.

`cargo-zigbuild` needs `zig` on `PATH` (installed via `brew install zig`). Stripping is
`[profile.release] strip = "symbols"`.

## Conventions

- **Never bypass the git hooks.** Do not pass `--no-verify` to `git commit` / `git push`, nor `-n` to
  `git commit` (for `commit`, `-n` *is* `--no-verify`; note `git push -n` means `--dry-run`, not a bypass) —
  it skips the prek hooks (fmt, clippy, tests, coverage, secret scan) that gate every commit.
  Claude Code pre-tool-use hooks under `.claude/hooks/` (invoked via `.claude/settings.json`, not Git
  hooks) may also block `--no-verify` usage. The `.git/hooks/` commit guard is a speed-bump against
  accidental agent commits: on a TTY it asks a human to type `COMMIT`; off a TTY the only sanctioned
  path is `GIT_ALLOW_PROTOCOL=1` (never `--no-verify`), which an agent uses **only** for a commit the
  user explicitly asked for.
  Legit long flags (`--amend`, `--no-edit`) and flag-like text inside a commit message are all ignored.
- **Never commit or push unless explicitly asked** — and each is a *separate* explicit request *each
  time*. Approval to commit does not authorize a push; approval to push an earlier batch does not carry
  over to the next. Doing the work is not authorization to record or share it: stage and show the diff,
  then wait for the explicit "commit" / "push" command.
- **All lint config lives in `Cargo.toml` `[workspace.lints]`** — never a `clippy.toml` or any other
  custom config file outside `Cargo.toml` (a `no-banned-files` prek hook blocks `clippy.toml`). clippy
  `all` + `pedantic` + `cargo` are denied, `unsafe_code` is forbidden; `nursery` is intentionally **not**
  enabled. New code passes the strict set clean with **zero `#[allow(...)]` attributes in source and no
  `= "allow"` lint carve-outs** — both enforced by prek hooks (`just no-clippy-allow` /
  `no-clippy-lint-carveout`); fix the code, don't suppress. The **sole** sanctioned carve-out is
  `clippy::multiple_crate_versions = "allow"` (whitelisted in `no-clippy-lint-carveout`): its dups are
  transitive version clashes forced by loco-rs, unresolvable from our manifest and unsuppressable
  without the banned `clippy.toml`. Need axum's handler-error diagnostics? Add
  `#[debug_handler]` to the one handler *temporarily* while debugging, then remove it — don't commit it.
- **Need a system package? Ask — don't work around it.** When a task needs a Homebrew (or other
  system) package, or a `brew install` fails, stop and tell the user; let them run the install. Do
  not substitute an ad-hoc binary from elsewhere (pip, curl'd tarballs). Offer such a shortcut only
  as an explicitly-flagged opt-in, never as the default.
- **DB-touching tests must be `#[serial]`** (from `serial_test`) — they share one SQLite file with
  `dangerously_truncate`, so parallel runs corrupt each other. Bootstrap with `boot_test::<App>()`; for
  HTTP handler tests use `axum_test::TestServer` over `boot.router`.

## Code Health

CodeScene MCP tools are available for AI-assisted maintainability analysis; the CodeScene
guidance (pre-commit safeguard, refactoring workflow, technical debt prioritization, when to
call Code Health tools) loads automatically via the server's tool instructions. **Target Code
Health 10.0** — 9+ is not "good enough"; refactor regressions rather than declaring done.

**Exclude from CodeScene analysis:** `src/models/_entities/` (SeaORM-generated) and
`migration/src/` (boilerplate migrations).

<!-- CODEGRAPH_START -->
## CodeGraph

In repositories indexed by CodeGraph (a `.codegraph/` directory exists at the repo root), reach for it BEFORE grep/find or reading files when you need to understand or locate code:

- **MCP tool** (when available): `codegraph_explore` answers most code questions in one call — the relevant symbols' verbatim source plus the call paths between them, including dynamic-dispatch hops grep can't follow. Name a file or symbol in the query to read its current line-numbered source. If it's listed but deferred, load it by name via tool search.
- **Shell** (always works): `codegraph explore "<symbol names or question>"` prints the same output.

If there is no `.codegraph/` directory, skip CodeGraph entirely — indexing is the user's decision.
<!-- CODEGRAPH_END -->
