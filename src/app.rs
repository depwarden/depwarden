use crate::{
    config::Settings,
    controllers::simple::{package_index, root_index, HttpClient},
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

const MISSING_JWT_SECRET_BODY: &str = concat!(
    "\n",
    "  In production the server signs authentication tokens with this key.\n",
    "  Starting with an empty or placeholder secret would let anyone forge\n",
    "  tokens, so boot is aborted.\n",
    "\n",
    "  Set a strong, random value before starting, e.g.:\n",
    "\n",
    "      export JWT_SECRET=\"$(openssl rand -hex 32)\"\n",
    "\n",
    "  Under Docker, pass JWT_SECRET via the environment or a .env file\n",
    "  next to docker-compose.yml.\n",
);

/// Operator-facing banner shown when a production deployment has no usable
/// signing secret. Printed via `Display` from `main`, so the failure reads as
/// actionable guidance rather than a debug stack trace.
fn missing_jwt_secret_message(reason: &str) -> String {
    format!(
        "\n──────────────────────────────────────────────────────────────────────\n  Refusing to start: {reason}\n──────────────────────────────────────────────────────────────────────\n{MISSING_JWT_SECRET_BODY}"
    )
}

impl App {
    /// Guards a production boot against a missing or placeholder signing secret.
    ///
    /// Returns an error whose message is safe to show operators when the secret
    /// is absent, blank, a `changeme…` placeholder, or shorter than
    /// `MINIMUM_JWT_SECRET_LENGTH`. Non-production environments always pass,
    /// keeping their built-in development defaults.
    fn check_jwt_secret(environment: &Environment, secret: Option<&str>) -> Result<()> {
        if *environment != Environment::Production {
            return Ok(());
        }
        let secret = secret.unwrap_or_default().trim();
        let reason = if secret.is_empty() {
            "JWT_SECRET is not set."
        } else if secret.starts_with("changeme") {
            "JWT_SECRET is still set to its placeholder value."
        } else if secret.len() < MINIMUM_JWT_SECRET_LENGTH {
            "JWT_SECRET is too short."
        } else {
            return Ok(());
        };
        Err(Error::Message(missing_jwt_secret_message(reason)))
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
        Self::check_jwt_secret(
            &ctx.environment,
            ctx.config
                .auth
                .as_ref()
                .and_then(|auth| auth.jwt.as_ref())
                .map(|jwt| jwt.secret.as_str()),
        )?;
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

    /// Non-production environments never require a configured JWT secret — they
    /// keep their convenient built-in development defaults.
    #[test]
    fn check_jwt_secret_allows_non_production() {
        assert!(App::check_jwt_secret(&Environment::Development, None).is_ok());
        assert!(App::check_jwt_secret(&Environment::Test, Some("")).is_ok());
    }

    /// A production deployment with a strong, non-placeholder secret is accepted.
    #[test]
    fn check_jwt_secret_accepts_real_production_secret() {
        assert!(App::check_jwt_secret(
            &Environment::Production,
            Some("k7Qz-not-a-default-and-long-enough-secret")
        )
        .is_ok());
    }

    /// Missing, blank, or placeholder secrets abort a production boot.
    #[test]
    fn check_jwt_secret_rejects_weak_production_secret() {
        assert!(App::check_jwt_secret(&Environment::Production, None).is_err());
        assert!(App::check_jwt_secret(&Environment::Production, Some("   ")).is_err());
        assert!(App::check_jwt_secret(&Environment::Production, Some("changeme-really")).is_err());
        assert!(App::check_jwt_secret(&Environment::Production, Some("too-short")).is_err());
    }

    /// `after_context` refuses to boot a production context whose JWT secret is
    /// absent, surfacing the guard as an error rather than starting insecurely.
    #[tokio::test]
    #[serial]
    async fn after_context_rejects_missing_production_jwt_secret() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let mut ctx = boot.app_context.clone();
        ctx.environment = Environment::Production;
        ctx.config.auth = None;

        let result = App::after_context(ctx).await;
        assert!(
            result.is_err(),
            "missing production JWT secret must abort boot"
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
