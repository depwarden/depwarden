# AGENTS.md

This file provides guidance to AI agents when working with code in this repository.

## General Instructions

- Be brief
- Use TDD
- **Never commit or push without explicit command** — each action requires a separate, explicit request.

## What this is

A transparent **PyPI proxy** (crate `depwarden`; repo dir `depwarden`) that mitigates
supply-chain attacks by hiding new package versions until they clear a configurable **delay
window** (or are manually approved). Clients point `pip`/`uv` at the proxy with no other changes;
quarantined versions are simply invisible (stripped from the index, 404 if none remain). Built on
**Loco.rs** (Axum + SeaORM). See `README.md` for the product overview, usage, and roadmap (v2 npm,
v3 AI analysis).

## Commands

The `justfile` wraps everything; `.cargo/config.toml` aliases `cargo loco` → `cargo run --`.

- `just dev` — run the dev server (`LOCO_ENV=development cargo loco start`), listens on `:5150`
- `just test` — `cargo test` (all unit + integration tests)
- `just test-filter FILTER` — run tests matching a name, e.g. `just test-filter filter_index`
- `just lint` — `cargo clippy --all-targets --all-features` (lint levels are set in-source, see below)
- `just fmt-check` / `just fmt` — check / apply formatting
- `just check` — `fmt-check` + `lint` + `test` (run before considering work done)
- `just coverage` — coverage report with missing lines shown; **enforces 100% (fails below) and gates CI-equivalent quality** (only `src/bin/main.rs` is excluded)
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

- Bare in-memory SQLite (`sqlite::memory:` with no schema, or partial schema) to force `DbErr` from SeaORM.
- `mockito` upstream returning 503/404/truncated bodies to exercise HTTP error handling.
- SQLite triggers (`RAISE(ABORT, ...)`) to make an INSERT fail while a SELECT succeeds.

## Architectural style

The codebase follows a **layered architecture** with a **service layer** and **anemic models** —
a standing convention to conform to, not a per-task decision. Layers depend downward only, and the
guiding rule is: **the service layer must not know how it was invoked.** If a piece of business logic
can't tell whether it was reached over HTTP or from the CLI, the layering is correct.

- **Delivery / view layer** — anything that turns an external request into a call and formats the
  response back out. Both the HTTP controllers **and** the CLI task shells live here — a CLI is a
  delivery mechanism, same as HTTP. This layer owns arg parsing, content negotiation, HTTP status /
  exit codes, and output formatting — never business rules.
- **Service / business-logic layer** — the approval filter, plus the pure functions each task module
  keeps *separate* from its `Task::run`. These take a DB connection and plain args, return data (or a
  typed outcome enum), and are unit-testable without any CLI/HTTP layer. A domain decision belongs
  **here**, reported as data, so a second delivery mechanism can reuse it with zero copy-paste.
- **Model layer** — deliberately *dumb*: ORM entities plus thin query helpers. Validation and
  constraints only; no business rules.

Litmus test when adding code: could this logic be reused from a second delivery mechanism without
copy-paste? If not, it's probably leaked into a view and belongs in a service function. This is
*architecture* (a reusable structural style); the per-feature act of applying it is *solution design*.

## Architecture / request flow

The core is the **approval filter**, not generic proxying. A `GET /simple/{package}/` request flows:

1. **`src/controllers/simple.rs`** — `package_index` handler negotiates HTML (PEP 503) vs JSON
   (PEP 691, used by `uv`) from the `Accept` header, then fetches + filters + re-serialises.
   `root_index` proxies `GET /simple/` verbatim (no filtering).
2. **`src/pypi/mod.rs`** — upstream client. `fetch_simple_index` fetches and parses the index (HTML via
   `scraper`, or PEP 691 JSON via serde). `fetch_upload_times` hits `/pypi/{package}/json` to resolve
   per-version upload timestamps. `SimpleIndex::version_from_filename` extracts the version from wheel/
   sdist filenames.
3. **`src/filter.rs`** — the approval decision (`filter_index`, and `approved_versions`). A version is
   approved iff **an exact manual approval exists** for that `(package, version)` pair **OR**
   `uploaded_at + delay_days <= now`. There is no package-wide (blanket) approval — every approval row
   names a specific version. Key safe-default behaviors:
   - Upload times not yet in the DB are lazily fetched from upstream and cached in `package_versions`.
   - If the upstream upload-time fetch **fails**, unknown versions are treated as **not approved** (blocked),
     but the error is swallowed (logged via `tracing::warn!`) — it does **not** propagate, so DB-cached and
     manually-approved versions are still served when upstream is down.
   - Files whose filename version **cannot be parsed** are always **passed through** (never block the unidentifiable).
4. Controller returns `404 Not Found` if no files survive the filter (identical to PyPI's unknown-package response).

### Wiring (`src/app.rs`)

The Loco `Hooks` impl is where non-obvious wiring lives:

- **`after_context`** loads `ProxyConfig` (from the `settings.proxy` YAML block) and a shared
  `reqwest::Client` into `ctx.shared_store`; controllers pull them via `SharedStore<T>` extractors.
- **`before_routes`** registers the proxy routes (`/simple/` and `/simple/{package}/`) **directly on the
  Axum router** rather than through Loco's `AppRoutes`. This is deliberate: Loco's route normalizer strips
  trailing slashes, which PyPI clients require.
- **`register_tasks`** registers the three management tasks.

## Data model (`migration/`, `src/models/`)

- **`package_versions`** — cache of resolved upload times (`package`, `version`, `uploaded_at`, `created_at`;
  unique on `(package, version)`). Populated lazily on first request.
- **`package_approvals`** — manual approvals (`package`, `version`, `approved_by`, `approved_at`, `note`).
  `version` is required (`NOT NULL`) — approvals are always for an exact `(package, version)` pair; there
  is no package-wide (blanket) approval. `revoke` with no `version` deletes every approval row for a
  package (a convenience "revoke all"), it does not grant one.

`src/models/_entities/` is SeaORM-generated (don't edit by hand). The sibling files
`src/models/package_versions.rs` / `package_approvals.rs` re-export the entity (`pub use ...::*`) and add
the hand-written `insert` / `find_by_*` helpers that the rest of the code uses.

## Config

Loco YAML per environment (`config/{development,test,production}.yaml`). Proxy settings live under the
`settings.proxy` block (`delay_days`, `upstream_url`) and are parsed into `ProxyConfig` (`src/config.rs`)
via `serde_json::Value` — Loco stores `settings:` as a JSON value. Dev uses `delay_days: 1`; **test uses
`delay_days: 0`** (so all versions are served immediately unless a test overrides it). Values are also
overridable via env vars (Loco's `LOCO_` convention).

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
- **Lints are set in-source**, not via CLI flags: `src/lib.rs` has `#![deny(clippy::all/pedantic/nursery)]`
  with a few targeted `#![allow(...)]` (documented inline, mostly for axum's `#[debug_handler]` macro
  expansion). `Cargo.toml` sets `unsafe_code = "forbid"` workspace-wide. `clippy.toml` tunes thresholds.
  New code is expected to pass the strict set clean. **Do not add `#[allow(...)]` as a workaround for
  lint failures** — fix the underlying issue or rewrite the code so the lint passes cleanly.
- **DB-touching tests must be `#[serial]`** (from `serial_test`) — they share one SQLite file with
  `dangerously_truncate`, so parallel runs corrupt each other. Bootstrap with `boot_test::<App>()`; for
  HTTP handler tests use `axum_test::TestServer` over `boot.router`.
- **mockito**: keep the `Server` alive until after `mock.assert_async().await` — early-dropping it (as
  clippy's `significant_drop_tightening` suggests) closes its internal channel and panics. Modules that use
  it `#![allow]` that lint with an explanatory comment.
- Task modules separate **pure business-logic functions** (e.g. `already_approved`, `delete_approval`,
  `pending_versions`) from the `Task::run` impl, so the logic is unit-testable without the CLI layer.

## Code Health

CodeScene MCP tools are available for AI-assisted maintainability analysis; the CodeScene
guidance (pre-commit safeguard, refactoring workflow, technical debt prioritization, when to
call Code Health tools) loads automatically via the server's tool instructions. **Target Code
Health 10.0** — 9+ is not "good enough"; refactor regressions rather than declaring done.

**Exclude from CodeScene analysis:** `src/models/_entities/` (SeaORM-generated) and
`migration/src/` (boilerplate migrations).
