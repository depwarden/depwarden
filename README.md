# depwarden

A transparent proxy that sits between developers/CI and an upstream package registry (PyPI) and
**hides new package versions until they pass a configurable delay window** — or are manually
approved. This blunts supply-chain attacks that rely on the short window after a malicious version
is published but before the community catches it.

From the client's perspective, quarantined versions simply don't exist: they're stripped from the
index and the package 404s if nothing remains. No special tooling is required — just point `pip`/`uv`
at the proxy.

Built in Rust on [Loco.rs](https://loco.rs/) (Axum + SeaORM), backed by SQLite.

## Quick start

Run the proxy (dev mode, listens on `http://localhost:5150`):

```sh
cargo loco start
# or: just dev
```

With Docker (runs in production mode — set `JWT_SECRET` first, see
[Production secrets](#production-secrets)):

```sh
export JWT_SECRET="$(openssl rand -hex 32)"
just docker-up          # docker compose up
```

### Point your client at it

**pip** (`~/.pip/pip.conf` or a project `pip.conf`):

```ini
[global]
index-url = http://localhost:5150/simple/
```

**uv** (`pyproject.toml` or `uv.toml`):

```toml
[tool.uv]
index-url = "http://localhost:5150/simple/"
```

## Managing the quarantine

Approvals bypass the delay window. The `just` recipes wrap the underlying Loco tasks
(`cargo loco task <name> key:value ...`):

```sh
just pending                              # list versions currently in quarantine
just approve requests 2.32.0 alice        # approve a specific version
just approve-note requests 2.32.0 alice "verified safe"
just revoke requests 2.32.0               # revoke a version approval
just revoke-all requests                  # revoke every version approval for a package
```

Approvals are always for an exact `(package, version)` pair — there is no way to approve every
version of a package with a single entry. `revoke-all` is a convenience that deletes every existing
version approval for a package; it does not grant any new approval.

## Configuration

Loco YAML config per environment lives in `config/{development,test,production}.yaml`. Note that
`config/production.yaml` is git-ignored and is **not** part of a fresh clone — operators must create
it before configuring production (the `development` and `test` configs are tracked and present). Proxy
settings are under the `settings.proxy` block:

```yaml
settings:
  proxy:
    delay_days: 7                      # days a new version must age before it is served
    upstream_url: "https://pypi.org"   # upstream registry to proxy
```

Defaults are `delay_days: 7` and `upstream_url: https://pypi.org`; the dev config uses `1` and the
test config uses `0`. Values are also overridable via environment variables (Loco's `LOCO_` convention).
The database URI, port, etc. are standard Loco config (`database.uri`, `server.port`).

## Development

The `justfile` wraps the common workflows (`just --list` for all of them):

```sh
just test                 # cargo test
just test-filter NAME     # run tests matching a name filter
just lint                 # cargo clippy --all-targets --all-features
just fmt                  # cargo fmt
just check                # fmt-check + lint + test
just coverage             # coverage report (missing lines shown); fails if < 100%
```

This project maintains **100% line coverage** — new code paths, including error branches, must come
with tests. See `CLAUDE.md` for architecture notes and conventions.

### Git hooks (prek)

Git hooks are managed with [prek](https://prek.j178.dev) — a fast, Rust-based drop-in replacement for
`pre-commit`. The hook set is defined in `prek.toml`. Install prek once with cargo:

```sh
cargo install --locked prek
```

Then enable the hooks in your clone:

```sh
prek install            # wire up the pre-commit, pre-push, and commit-msg hooks
prek run --all-files    # run every hook across the repo (this is what CI runs)
```

After `prek install`, the hooks run automatically on the matching git action:

- **pre-commit:** formatting, clippy, the test suite (`just test`), and the file / secret / YAML /
  TOML / Markdown lints. The Rust hooks call the `just` recipes, so `cargo` and `just` must be on
  your `PATH`.
- **pre-push:** the 100% coverage gate (`just coverage`).
- **commit-msg:** enforces [Conventional Commits](https://www.conventionalcommits.org) (e.g.
  `feat: ...`, `fix: ...`, `chore: ...`).

## Deployment

- **Docker (server):** multi-stage `Dockerfile` (musl/Alpine, rustls — no OpenSSL) produces a small
  static image running as a non-root user on port 5150. `docker-compose.yml` mounts `./config` and a
  `./data` volume for the SQLite database. `LOCO_ENV=production`. Requires `JWT_SECRET` in the
  environment (see below).
- **Single binary (local):** `cargo build --release` → `./target/release/depwarden start`.
  In production this also requires `JWT_SECRET` (see below).

### Production secrets

The app signs authentication tokens with a JWT secret. If that secret were empty or a publicly-known
default, anyone could forge valid tokens — so **in production the app refuses to start unless
`JWT_SECRET` is set** to a real, non-placeholder value. The server, `docker compose up`, and the CLI
tasks all abort with a clear message otherwise. (Development and test ship with built-in defaults, so
this only applies to `LOCO_ENV=production`.)

Generate a strong random secret and export it before starting:

```sh
export JWT_SECRET="$(openssl rand -hex 32)"
```

With Docker, provide it via the shell environment or a `.env` file next to `docker-compose.yml` —
`docker compose up` reads that automatically:

```sh
# .env  (do not commit)
JWT_SECRET=<paste output of: openssl rand -hex 32>
```

Keep the value stable across restarts and replicas: rotating it invalidates every previously issued
token (logging users out), and mismatched secrets across instances break token verification.

## Out of scope (v1)

- Caching / serving package tarballs (metadata only; downloads still go to upstream).
- Per-package delay overrides.
- Web UI for approvals.
- Vulnerability scanning.

## Roadmap

- **v1 (current):** PyPI simple-index proxy (HTML + PEP 691 JSON), global time-based delay, manual
  approval via Loco tasks, SQLite storage, Docker + binary deployment.
- **v2 — npm:** npm registry proxy with the same delay + approval model.
- **v3 — AI-assisted analysis:** approve a version early if automated analysis passes, regardless of
  the delay window (the schema already accommodates an `analysis_result` column).
- **Web UI & accounts:** a web interface for managing the allow/deny dependency lists, backed by user
  accounts with authentication and password-reset email.
- **Future:** cache/serve package files (not just metadata); Postgres or Turso (libSQL) for larger
  deployments.
