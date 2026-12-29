//! Reading and changing data: SQL execution, grid pages and edits, literals, table views and errors.

pub mod agent;
pub mod apply;
pub mod cancel;
pub mod compare_data;
pub mod data;
pub mod execute;
pub mod explain;
pub mod explain_text;
pub mod literal;
pub mod lookup;
pub mod pg_error;
pub mod pg_types;
pub mod sql;
pub(crate) mod statement;
pub mod steps;
pub mod trial;
pub mod view;
