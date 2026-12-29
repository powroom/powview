//! Catalog and server administration: introspection, the diagram, health, activity, the checks of
//! the data, databases and roles.

pub mod activity;
pub mod compare_schemas;
pub mod data_checks;
pub mod databases;
pub mod describe;
pub mod diagram;
pub mod error;
pub mod foreign_keys;
pub mod health;
pub mod introspect;
pub mod lookup;
pub mod privileges;
pub mod profile;
pub mod query_stats;
pub mod roles;
pub mod search;
pub mod statements;
pub mod structure;
