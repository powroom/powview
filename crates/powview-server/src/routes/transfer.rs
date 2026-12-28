//! The backup, restore and whole-table transfer routes.
//!
//! The export and restore routes:
//!
//! * `POST /api/export/database` starts a database backup job (202 with its
//!   summary, already `running` when a slot is free).
//! * `GET /api/export/database/status` reports the version of `pg_dump`, or why it cannot run.
//! * `POST /api/import/restore` streams the upload into the job's file, then
//!   queues the restore.
//! * `GET /api/export/table` streams one table (the CLI's `export`).
//!
//! Every path answers a method it does not serve with the JSON 405 and its
//! `Allow` header.

pub(crate) mod export;
mod restore;
mod table;

use axum::Router;
use axum::routing::{get, post};

use crate::http::state::ApiState;

/// The restore route, `POST /api/import/restore`. It streams a raw file body against its own limit.
pub fn router() -> Router<ApiState> {
    Router::new().route("/api/import/restore", post(restore::restore))
}

/// The JSON and download routes: the backup start, its status and the table
/// export. They read no raw body, so they sit with the JSON API under its
/// 1 MB cap. Each path lists the methods it serves; the router that merges this group supplies the
/// 405 for any other method.
pub fn export_router() -> Router<ApiState> {
    Router::new()
        .route("/api/export/database", post(export::export_database))
        .route(
            "/api/export/database/status",
            get(export::export_database_status),
        )
        .route("/api/export/table", get(table::export_table))
}
