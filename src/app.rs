use crate::{
    config::Settings,
    controllers::simple::{package_index, root_index, HttpClient},
    models::app_secret,
};
use async_trait::async_trait;
use axum::{routing::get, Router as AxumRouter};
use loco_rs::{
    app::{AppContext, Hooks, Initializer},
    bgworker::Queue,
    boot::{create_app, BootResult, StartMode},
    config::Config,
    controller::AppRoutes,
    environment::Environment,
    task::Tasks,
    Error, Result,
};
use migration::Migrator;
use std::{path::Path, time::Duration};

pub struct App;

/// Upper bound on an entire upstream `PyPI` request (connect + send + receive)
/// before `reqwest` aborts it. Keeps a hung/slow upstream from tying up
/// `/simple/` requests indefinitely.
const UPSTREAM_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Upper bound on establishing the TCP/TLS connection to upstream, distinct
/// from (and shorter than) the overall request timeout above.
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const MINIMUM_JWT_SECRET_LENGTH: usize = 32;

impl App {
    /// Returns `true` if `secret` is present, not a `changeme…` placeholder,
    /// and at least `MINIMUM_JWT_SECRET_LENGTH` characters long.
    fn is_usable_jwt_secret(secret: &str) -> bool {
        let secret = secret.trim();
        !secret.is_empty()
            && !secret.starts_with("changeme")
            && secret.len() >= MINIMUM_JWT_SECRET_LENGTH
    }

    /// Resolves the JWT signing secret to use, in every environment.
    ///
    /// An explicit, strong `configured` secret is kept as-is. Otherwise a
    /// secret is generated and persisted in the `app_secret` table (see
    /// [`app_secret::get_or_create_jwt_secret`]), so operators never need to
    /// set `JWT_SECRET` at all, yet restarts keep signing with the same key.
    ///
    /// # Errors
    ///
    /// Returns the `SeaORM` `DbErr` (wrapped) if generating/persisting a new
    /// secret fails.
    async fn resolve_jwt_secret(
        configured: Option<&str>,
        db: &sea_orm::DatabaseConnection,
    ) -> Result<String> {
        if let Some(secret) = configured.filter(|s| Self::is_usable_jwt_secret(s)) {
            return Ok(secret.to_owned());
        }
        app_secret::get_or_create_jwt_secret(db)
            .await
            .map_err(|e| Error::Message(format!("failed to resolve JWT signing secret: {e}")))
    }

    fn upstream_client_builder() -> reqwest::ClientBuilder {
        reqwest::Client::builder()
            .timeout(UPSTREAM_REQUEST_TIMEOUT)
            .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
    }

    fn build_upstream_client(builder: reqwest::ClientBuilder) -> Result<HttpClient> {
        builder
            .build()
            .map(HttpClient)
            .map_err(|e| Error::Message(format!("failed to build upstream HTTP client: {e}")))
    }
}

#[async_trait]
impl Hooks for App {
    fn app_name() -> &'static str {
        env!("CARGO_CRATE_NAME")
    }

    fn app_version() -> String {
        format!(
            "{} ({})",
            env!("CARGO_PKG_VERSION"),
            option_env!("BUILD_SHA")
                .or(option_env!("GITHUB_SHA"))
                .unwrap_or("dev")
        )
    }

    async fn boot(
        mode: StartMode,
        environment: &Environment,
        config: Config,
    ) -> Result<BootResult> {
        create_app::<Self, Migrator>(mode, environment, config).await
    }

    async fn after_context(ctx: AppContext) -> Result<AppContext> {
        let mut ctx = ctx;
        let configured_jwt_secret = ctx
            .config
            .auth
            .as_ref()
            .and_then(|auth| auth.jwt.as_ref())
            .map(|jwt| jwt.secret.clone());
        if let Some(configured) = configured_jwt_secret {
            let resolved = Self::resolve_jwt_secret(Some(&configured), &ctx.db).await?;
            if let Some(jwt) = ctx.config.auth.as_mut().and_then(|auth| auth.jwt.as_mut()) {
                jwt.secret = resolved;
            }
        }
        let settings = Settings::from_json(ctx.config.settings.as_ref())
            .map_err(|e| Error::Message(format!("invalid proxy settings: {e}")))?;
        ctx.shared_store.insert(settings.proxy);
        ctx.shared_store
            .insert(Self::build_upstream_client(Self::upstream_client_builder())?);
        Ok(ctx)
    }

    /// Register the `PyPI` simple-index proxy routes directly on the Axum router
    /// so that trailing-slash paths (`/simple/` and `/simple/{package}/`) are
    /// preserved verbatim — Loco's `Routes` normalizer strips trailing slashes.
    async fn before_routes(_ctx: &AppContext) -> Result<AxumRouter<AppContext>> {
        Ok(AxumRouter::new()
            .route("/simple/", get(root_index))
            .route("/simple/{package}/", get(package_index)))
    }

    async fn initializers(_ctx: &AppContext) -> Result<Vec<Box<dyn Initializer>>> {
        Ok(vec![])
    }

    fn routes(_ctx: &AppContext) -> AppRoutes {
        AppRoutes::with_default_routes()
    }

    async fn connect_workers(_ctx: &AppContext, _queue: &Queue) -> Result<()> {
        Ok(())
    }

    fn register_tasks(tasks: &mut Tasks) {
        tasks.register(crate::tasks::approve::Approve);
        tasks.register(crate::tasks::revoke::Revoke);
        tasks.register(crate::tasks::list_pending::ListPending);
        // tasks-inject (do not remove)
    }

    async fn truncate(_ctx: &AppContext) -> Result<()> {
        Ok(())
    }

    async fn seed(_ctx: &AppContext, _base: &Path) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProxyConfig;
    use loco_rs::{bgworker::Queue, task::Tasks, testing::prelude::boot_test};
    use serial_test::serial;

    /// `app_name` returns the crate name.
    #[test]
    fn app_name_is_crate_name() {
        assert_eq!(App::app_name(), "depwarden");
    }

    /// `app_version` embeds the package version regardless of the build-time
    /// `BUILD_SHA` / `GITHUB_SHA` environment (which may or may not be set).
    #[test]
    fn app_version_embeds_pkg_version() {
        let version = App::app_version();
        assert!(
            version.contains(env!("CARGO_PKG_VERSION")),
            "version string must embed the package version, got: {version}"
        );
    }

    /// `register_tasks` registers all three management tasks by name.
    #[test]
    fn register_tasks_registers_all_management_tasks() {
        let mut tasks = Tasks::default();
        App::register_tasks(&mut tasks);
        let names = tasks.names();
        for expected in ["approve", "revoke", "list_pending"] {
            assert!(
                names.iter().any(|n| n == expected),
                "task `{expected}` must be registered, got: {names:?}"
            );
        }
    }

    /// `after_context` populates the shared store with the proxy config and the
    /// HTTP client so the controllers can extract them.
    #[tokio::test]
    #[serial]
    async fn after_context_populates_shared_store() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = App::after_context(boot.app_context.clone())
            .await
            .expect("after_context should succeed");

        assert!(
            ctx.shared_store.get::<ProxyConfig>().is_some(),
            "ProxyConfig must be present in the shared store"
        );
        assert!(
            ctx.shared_store.get::<HttpClient>().is_some(),
            "HttpClient must be present in the shared store"
        );
    }

    /// A missing, blank, placeholder, or too-short secret is not usable;
    /// anything else long enough and non-placeholder is.
    #[test]
    fn is_usable_jwt_secret_rejects_weak_values() {
        assert!(!App::is_usable_jwt_secret(""));
        assert!(!App::is_usable_jwt_secret("   "));
        assert!(!App::is_usable_jwt_secret("changeme-really"));
        assert!(!App::is_usable_jwt_secret("too-short"));
        assert!(App::is_usable_jwt_secret(
            "k7Qz-not-a-default-and-long-enough-secret"
        ));
    }

    /// An explicit, strong configured secret is kept as-is — no DB lookup
    /// needed (a schemaless in-memory DB would error if one were attempted).
    #[tokio::test]
    async fn resolve_jwt_secret_keeps_a_strong_configured_secret() {
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");
        let strong = "k7Qz-not-a-default-and-long-enough-secret";

        let resolved = App::resolve_jwt_secret(Some(strong), &db)
            .await
            .expect("resolving a strong secret must not fail");

        assert_eq!(resolved, strong);
    }

    /// A weak/missing configured secret falls back to the DB-generated one,
    /// in every environment — not just production.
    #[tokio::test]
    #[serial]
    async fn after_context_resolves_weak_jwt_secret_via_db_in_every_environment() {
        for environment in [Environment::Development, Environment::Test] {
            let boot = boot_test::<App>().await.expect("boot failed");
            let mut ctx = boot.app_context.clone();
            ctx.environment = environment;

            let ctx = App::after_context(ctx).await.expect("after_context failed");

            let secret = ctx
                .config
                .auth
                .as_ref()
                .and_then(|auth| auth.jwt.as_ref())
                .map(|jwt| jwt.secret.as_str())
                .expect("jwt config must still be present");
            assert!(
                App::is_usable_jwt_secret(secret),
                "resolved secret must be usable, got: {secret:?}"
            );
        }
    }

    /// No configured `auth.jwt` block at all means there is nothing to
    /// resolve — `after_context` must not error or invent one.
    #[tokio::test]
    #[serial]
    async fn after_context_skips_resolution_when_no_jwt_configured() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let mut ctx = boot.app_context.clone();
        ctx.config.auth = None;

        let ctx = App::after_context(ctx).await.expect("after_context failed");

        assert!(ctx.config.auth.is_none());
    }

    /// A DB failure while resolving the secret aborts boot with a clear error,
    /// rather than starting with no usable signing key.
    #[tokio::test]
    #[serial]
    async fn after_context_propagates_jwt_secret_resolution_failure() {
        use migration::MigrationTrait;

        let path = std::env::temp_dir().join(format!(
            "depwarden-test-app-secret-{}.sqlite",
            uuid::Uuid::new_v4().simple()
        ));
        let path = path.display();
        let rw = sea_orm::Database::connect(format!("sqlite://{path}?mode=rwc"))
            .await
            .expect("open read-write SQLite failed");
        migration::m20240101_000003_create_app_secret::Migration
            .up(&migration::SchemaManager::new(&rw))
            .await
            .expect("migration failed");
        drop(rw);
        let db = sea_orm::Database::connect(format!("sqlite://{path}?mode=ro"))
            .await
            .expect("reopen read-only SQLite failed");

        let boot = boot_test::<App>().await.expect("boot failed");
        let mut ctx = boot.app_context.clone();
        let force_db_path_instead_of_already_resolved_secret = "changeme";
        if let Some(jwt) = ctx.config.auth.as_mut().and_then(|auth| auth.jwt.as_mut()) {
            jwt.secret = force_db_path_instead_of_already_resolved_secret.to_string();
        }
        ctx.db = db;

        let result = App::after_context(ctx).await;

        assert!(
            result.is_err(),
            "a DB failure resolving the JWT secret must abort boot"
        );
    }

    /// `after_context` returns an error when the `settings.proxy` block cannot
    /// be deserialized (e.g. `delay_days` given as a string).
    #[tokio::test]
    #[serial]
    async fn after_context_rejects_invalid_settings() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let mut ctx = boot.app_context.clone();
        ctx.config.settings = Some(serde_json::json!({
            "proxy": { "delay_days": "not-a-number" }
        }));

        let result = App::after_context(ctx).await;
        assert!(result.is_err(), "invalid proxy settings must be rejected");
    }

    /// `build_upstream_client` surfaces a `reqwest` builder failure as an
    /// `Error::Message` rather than panicking. An inverted TLS version range
    /// (minimum above maximum) forces `build` to fail.
    #[test]
    fn build_upstream_client_reports_builder_failure() {
        let broken = reqwest::Client::builder()
            .min_tls_version(reqwest::tls::Version::TLS_1_3)
            .max_tls_version(reqwest::tls::Version::TLS_1_2);
        let result = App::build_upstream_client(broken);
        assert!(
            result.is_err(),
            "a failing reqwest builder must yield an error"
        );
    }

    /// `before_routes` builds a router without error.  The routes themselves are
    /// exercised end-to-end in `controllers::simple`.
    #[tokio::test]
    #[serial]
    async fn before_routes_builds_router() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let result = App::before_routes(&boot.app_context).await;
        assert!(result.is_ok(), "before_routes must build a router");
    }

    /// The lifecycle stubs (`connect_workers`, `truncate`, `seed`) are no-ops
    /// that must always succeed.
    #[tokio::test]
    #[serial]
    async fn lifecycle_stubs_are_ok() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        App::connect_workers(ctx, &Queue::None)
            .await
            .expect("connect_workers should succeed");
        App::truncate(ctx).await.expect("truncate should succeed");
        App::seed(ctx, Path::new("."))
            .await
            .expect("seed should succeed");
    }
}
