//! Domain logic shared by the pow/view binaries.
//!
//! Phase 0 only contains the parts proven by the rewrite spikes. Everything
//! here mirrors a behavior of the TypeScript reference implementation and is
//! kept free of I/O so it can be tested directly.

#![warn(missing_docs)]
// Product code stays safe; the only `unsafe` blocks are environment helpers inside `#[cfg(test)]`.
#![cfg_attr(not(test), forbid(unsafe_code))]

pub mod access;
pub mod activity;
pub mod agent;
pub mod apply;
pub mod audit;
pub mod auth;
pub mod auth_file;
pub mod config;
pub mod cursor;
pub mod data;
pub mod db_admin;
pub mod diagram;
pub mod dirs;
pub mod draft;
pub mod dump;
pub mod execute;
pub mod explain;
pub mod export;
pub mod health;
pub mod import_csv;
pub mod introspect;
pub mod jobs;
pub mod jobs_http;
pub mod json_file;
pub mod literal;
pub mod log_tail;
pub mod lookup;
pub mod pg_error;
pub mod pg_target;
pub mod pg_types;
pub mod pool;
pub mod restore;
pub mod role_admin;
pub mod role_privileges;
pub mod rows;
pub mod run;
pub mod saved_queries;
pub mod saved_views;
pub mod scram;
pub mod secret;
pub mod session;
pub mod ssh_settings;
pub mod store;
pub mod text;
pub mod token;
pub mod tunnel;
pub mod types;

/// The pow/view release version, taken from the workspace package metadata.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
