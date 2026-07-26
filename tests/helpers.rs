#![allow(clippy::doc_markdown)]
//! Test helper utilities for depwarden integration tests.
//!
//! # How to write a new integration test
//!
//! 1. Create a new file `tests/my_feature_test.rs` and declare it in
//!    `tests/mod.rs` as `mod my_feature_test;`.
//!
//! 2. Import the helpers:
//!    ```rust,ignore
//!    use crate::helpers::boot;
//!    use serial_test::serial;
//!    ```
//!
//! 3. Write your test using `boot()` to get the app context:
//!    ```rust,ignore
//!    #[tokio::test]
//!    #[serial]  // required: tests share a single SQLite file
//!    async fn my_test() {
//!        let ctx = boot().await;
//!        // ctx.db  — database connection
//!        // ctx.config  — loaded test configuration
//!        // ... your assertions here
//!    }
//!    ```
//!
//! 4. For HTTP-level tests, use `loco_rs::testing::prelude::request`:
//!    ```rust,ignore
//!    use loco_rs::testing::prelude::*;
//!    use depwarden::app::App;
//!
//!    #[tokio::test]
//!    #[serial]
//!    async fn my_http_test() {
//!        request::<App, _, _>(|server, _ctx| async move {
//!            let response = server.get("/healthz").await;
//!            response.assert_status_ok();
//!        })
//!        .await;
//!    }
//!    ```
//!
//! # Notes
//!
//! - All integration tests that touch the database **must** use `#[serial]`
//!   (from the `serial_test` crate).  The test config uses a single SQLite
//!   file with `dangerously_truncate: true`, so concurrent tests would
//!   interfere with each other.
//!
//! - The test config (`config/test.yaml`) sets `delay_days = 0` via the
//!   `settings.proxy` block and points at a local `mockito` server for the
//!   upstream URL.  Override these in individual tests by mutating the config
//!   after calling `boot()` if necessary.

use depwarden::app::App;
use loco_rs::{app::AppContext, boot::BootResult, testing::prelude::boot_test};

/// Boot the application in test mode and return the full [`BootResult`].
///
/// The returned value contains `app_context.db` (the database connection) and
/// the rest of the Loco application context.  Most tests only need `db`:
///
/// ```rust,ignore
/// let boot = helpers::boot().await;
/// let db = &boot.app_context.db;
/// ```
///
/// # Panics
///
/// Panics if the app fails to start.  Check `config/test.yaml` and ensure the
/// SQLite path is writable if you see failures here.
pub async fn boot() -> BootResult {
    boot_test::<App>().await.expect("test app failed to boot")
}

/// Convenience wrapper that returns only the [`AppContext`].
///
/// Use this when you need config or the DB handle but not the router.
///
/// # Panics
///
/// Panics if the app fails to start.
pub async fn app_context() -> AppContext {
    boot().await.app_context
}
