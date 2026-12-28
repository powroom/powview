//! The format of a backup file, shared by the database export, the restore and the job record.

use serde::{Deserialize, Serialize};

/// The backup file format. The wire values are `sql`, `sql-gz` and `custom`, in the requests and in
/// the job records alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackupFormat {
    /// Plain SQL.
    Sql,
    /// Plain SQL compressed by `pg_dump` (export) or read through gzip (restore).
    SqlGz,
    /// The `pg_dump` custom format.
    Custom,
}

impl BackupFormat {
    /// The wire value, as the serde rename gives it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sql => "sql",
            Self::SqlGz => "sql-gz",
            Self::Custom => "custom",
        }
    }
}
