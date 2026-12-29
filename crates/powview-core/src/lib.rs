//! Domain logic of pow/view.
//!
//! This crate contains the library layer. The HTTP layer lives in `powview-server`, so everything
//! here can be tested directly.

#![warn(missing_docs)]

pub mod admin;
pub mod auth;
pub mod config;
pub mod connections;
pub(crate) mod id;
pub mod json_fields;
pub mod json_file;
pub mod postgres;
pub mod query;
pub mod saved;
pub mod text;
pub mod time;
pub mod transfer;

/// The pow/view release version, taken from the workspace package metadata.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
