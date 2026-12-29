//! Finding the object that a name in SQL means.
//!
//! PostgreSQL reads the name itself, with the search path of the connection, so a name means here
//! what it means in a statement: `orders`, `sales.orders` or `"Odd Name"`.

use postgres_types::Type;

use crate::admin::error::AdminError;
use crate::admin::introspect::RelationKind;
use crate::postgres::{Connection, Letter};

/// A table or view that a name means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundRelation {
    /// Its object id.
    pub oid: u32,
    /// Its schema.
    pub schema: String,
    /// Its name.
    pub name: String,
    /// What it is.
    pub kind: RelationKind,
}

/// The table or view that `name` means, or `None` when there is none.
///
/// # Errors
/// [`AdminError::Postgres`] when the text is not a name in SQL, or the connection breaks.
async fn find_relation(
    connection: &mut Connection,
    name: &str,
) -> Result<Option<FoundRelation>, AdminError> {
    let rows = connection
        .query(
            "SELECT c.oid, n.nspname AS schema, c.relname AS name, c.relkind AS kind
               FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
              WHERE c.oid = to_regclass($1) AND c.relkind IN ('r', 'p', 'v', 'm', 'f')",
            &[(&name, Type::TEXT)],
        )
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    Ok(Some(FoundRelation {
        oid: row.get("oid")?,
        schema: row.get("schema")?,
        name: row.get("name")?,
        kind: row.get::<Letter<RelationKind>>("kind")?.0,
    }))
}

/// The table or view that `name` means.
///
/// # Errors
/// [`AdminError::NotFound`] when there is none, and [`AdminError::Postgres`] when the text is not a
/// name in SQL or the connection breaks.
pub async fn require_relation(
    connection: &mut Connection,
    name: &str,
) -> Result<FoundRelation, AdminError> {
    find_relation(connection, name).await?.ok_or_else(|| {
        AdminError::NotFound(format!(
            "There is no table or view {name}. Write the name as in SQL, with its schema when it is not on the search path."
        ))
    })
}

/// What a name in SQL means, when it is not a table or view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FoundObject {
    /// A table, view, materialized view, partitioned table or foreign table.
    Relation(FoundRelation),
    /// An index (object id).
    Index(u32),
    /// A sequence (object id).
    Sequence(u32),
    /// The functions or procedures with the name: every one of them, or the one with the argument
    /// types that the name gives. Never empty.
    Functions(Vec<u32>),
    /// An enum, domain, composite or range type (object id).
    Type(u32),
}

/// The object that `name` means, in this order: a table or view, an index or a sequence, the
/// functions and procedures, and a type. A name with `(` outside double quotes is a function with its
/// argument types, and it is looked up only as one.
///
/// A function without its argument types is every function with that name in the schema the name
/// gives, or on the search path. A base type such as `integer` is not an object here, so it is not
/// found.
///
/// # Errors
/// [`AdminError::Postgres`] when the text is not a name in SQL, or the connection breaks.
pub async fn find_object(
    connection: &mut Connection,
    name: &str,
) -> Result<Option<FoundObject>, AdminError> {
    if is_signature(name) {
        return Ok(signature_function(connection, name)
            .await?
            .map(|oid| FoundObject::Functions(vec![oid])));
    }
    if let Some(relation) = find_relation(connection, name).await? {
        return Ok(Some(FoundObject::Relation(relation)));
    }
    if let Some((oid, is_sequence)) = index_or_sequence(connection, name).await? {
        return Ok(Some(if is_sequence {
            FoundObject::Sequence(oid)
        } else {
            FoundObject::Index(oid)
        }));
    }
    let functions = named_functions(connection, name).await?;
    if !functions.is_empty() {
        return Ok(Some(FoundObject::Functions(functions)));
    }
    Ok(named_type(connection, name).await?.map(FoundObject::Type))
}

/// Whether a name has argument types: a `(` outside double quotes. A quoted name can hold one itself,
/// as in `"Sales (2026)"`.
fn is_signature(name: &str) -> bool {
    // Every second part is inside quotes. A doubled quote gives an empty part between two of them.
    name.split('"').step_by(2).any(|part| part.contains('('))
}

/// The function with the argument types of `name`, such as `total(bigint)`.
async fn signature_function(
    connection: &mut Connection,
    name: &str,
) -> Result<Option<u32>, AdminError> {
    let rows = connection
        .query(
            "SELECT to_regprocedure($1)::oid AS oid",
            &[(&name, Type::TEXT)],
        )
        .await?;
    let oid: Option<u32> = match rows.first() {
        Some(row) => row.get("oid")?,
        None => None,
    };
    Ok(oid)
}

/// The index or sequence that `name` means, and whether it is a sequence.
async fn index_or_sequence(
    connection: &mut Connection,
    name: &str,
) -> Result<Option<(u32, bool)>, AdminError> {
    let rows = connection
        .query(
            "SELECT c.oid AS oid, c.relkind = 'S' AS is_sequence
               FROM pg_class c
              WHERE c.oid = to_regclass($1) AND c.relkind IN ('i', 'I', 'S')",
            &[(&name, Type::TEXT)],
        )
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    Ok(Some((row.get("oid")?, row.get("is_sequence")?)))
}

/// Every function and procedure with the name. A name with a schema is only looked for in that
/// schema, and a name without one only among the functions that the search path shows. A name with
/// more than two parts is found by no function.
async fn named_functions(connection: &mut Connection, name: &str) -> Result<Vec<u32>, AdminError> {
    let rows = connection
        .query(
            r#"WITH written AS (SELECT parse_ident($1) AS parts)
            SELECT p.oid AS oid
              FROM pg_proc p
              JOIN pg_namespace n ON n.oid = p.pronamespace
              CROSS JOIN written
             WHERE p.proname = written.parts[array_upper(written.parts, 1)]
               AND CASE array_length(written.parts, 1)
                     WHEN 1 THEN pg_function_is_visible(p.oid)
                     WHEN 2 THEN n.nspname = written.parts[1]
                   END
             ORDER BY n.nspname, pg_get_function_identity_arguments(p.oid)"#,
            &[(&name, Type::TEXT)],
        )
        .await?;
    rows.iter()
        .map(|row| row.get("oid").map_err(AdminError::from))
        .collect()
}

/// The enum, domain, composite or range type that `name` means.
async fn named_type(connection: &mut Connection, name: &str) -> Result<Option<u32>, AdminError> {
    let rows = connection
        .query(
            "SELECT t.oid AS oid
               FROM pg_type t
              WHERE t.oid = to_regtype($1) AND t.typtype IN ('e', 'd', 'c', 'r')",
            &[(&name, Type::TEXT)],
        )
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    Ok(Some(row.get("oid")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_parenthesis_makes_a_signature_only_outside_quotes() {
        for name in ["total(bigint)", "sales.total()", "\"Odd (name)\"(int)"] {
            assert!(is_signature(name), "{name}");
        }
        for name in ["orders", "\"Sales (2026)\"", "sales.\"a\"\"(b\""] {
            assert!(!is_signature(name), "{name}");
        }
    }
}
