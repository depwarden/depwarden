// ── Lint policy ──────────────────────────────────────────────────────────────
// Deny the three main Clippy groups for maximum strictness, then carve out
// targeted exceptions for patterns that are unavoidable in a Loco project.
#![deny(clippy::all)]
#![deny(clippy::pedantic)]
#![deny(clippy::nursery)]
// Very common in Rust modules — not a real problem.
#![allow(clippy::module_name_repetitions)]
// Internal project; not a public library — doc sections not required.
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_panics_doc)]
// axum's `#[debug_handler]` proc macro generates helper items after the
// function signature statement and uses diverging sub-expressions internally.
// These patterns are benign and cannot be suppressed at the call-site.
#![allow(clippy::items_after_statements)]
#![allow(clippy::diverging_sub_expression)]

pub mod app;
pub mod config;
pub mod controllers;
pub mod data;
pub mod filter;
pub mod initializers;
pub mod mailers;
pub mod models;
pub mod pypi;
pub mod tasks;
pub mod views;
pub mod workers;
