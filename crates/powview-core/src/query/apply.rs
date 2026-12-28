//! Staged edits of a table: inserts, updates and deletes in one transaction.
//!
//! A row is found by its primary key, or in an ordinary table without one by its row address: the
//! `tableoid`, `ctid` and `xmin` of the row version that the grid shows. The values are parameters
//! of the statement, so PostgreSQL reads each one like a literal of its column's type and the text
//! of a statement holds no values. Everything runs in one transaction: a failure changes nothing.
//!
//! A row address names one row version. An update by another session makes a new version with
//! another `ctid` and `xmin`, and a delete ends the version. Either way an edit with an old address
//! matches no row, and it is refused. A place that VACUUM frees can later hold another row, but that
//! row has another `xmin`, so it is not matched either. The same refusal comes when another session
//! changed a different column of the row: an address cannot tell that the row is still the same, so
//! the edit is refused and the grid asks for a refresh.

use std::collections::BTreeMap;

use postgres_types::{ToSql, Type};
use serde::{Deserialize, Serialize};

use crate::postgres::{Cell, Connection, PgError, Pool, Query};
use crate::query::literal::{qualified_name, quote_ident};
use crate::query::pg_error::PgErrorInfo;
use crate::query::view::{ROW_ADDRESS, RelationShape, ViewError, relation_shape};

/// One updated row.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct UpdateChange {
    /// Identifies the row: its primary key values, or for a table without one its row address,
    /// with the keys `tableoid`, `ctid` and `xmin`.
    pub key: BTreeMap<String, Cell>,
    /// The new values, by column name.
    pub values: BTreeMap<String, Cell>,
}

/// One inserted row.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct InsertChange {
    /// The columns that get a value. The others get their default.
    pub values: BTreeMap<String, Cell>,
}

/// One deleted row.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DeleteChange {
    /// Identifies the row: its primary key values, or for a table without one its row address, with
    /// the keys `tableoid`, `ctid` and `xmin`.
    pub key: BTreeMap<String, Cell>,
}

/// A set of staged changes to one relation.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RowChanges {
    /// Schema of the edited relation.
    pub schema: String,
    /// Name of the edited relation.
    pub table: String,
    /// Changed rows.
    pub updates: Vec<UpdateChange>,
    /// New rows.
    pub inserts: Vec<InsertChange>,
    /// Deleted rows.
    pub deletes: Vec<DeleteChange>,
}

/// The kind of one staged change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    /// A delete.
    Delete,
    /// An update.
    Update,
    /// An insert.
    Insert,
}

impl ChangeKind {
    /// The word used in error messages.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delete => "delete",
            Self::Update => "update",
            Self::Insert => "insert",
        }
    }
}

/// The staged change that failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FailedChange {
    /// Delete, update or insert.
    pub kind: ChangeKind,
    /// Position in that list.
    pub index: usize,
}

/// The failure that stopped a set of changes. Nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApplyFailure {
    /// The PostgreSQL error fields, or the message of a refusal.
    #[serde(flatten)]
    pub info: Box<PgErrorInfo>,
    /// The change that was running when the failure came. A refused `COMMIT` has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed: Option<FailedChange>,
}

impl ApplyFailure {
    /// A change set that is refused before any statement runs.
    fn refused(message: impl Into<String>) -> Self {
        Self {
            info: Box::new(PgErrorInfo::message(message)),
            failed: None,
        }
    }
}

impl From<PgError> for ApplyFailure {
    fn from(error: PgError) -> Self {
        Self {
            info: Box::new(PgErrorInfo::from(&error)),
            failed: None,
        }
    }
}

impl From<ViewError> for ApplyFailure {
    fn from(error: ViewError) -> Self {
        match error {
            ViewError::Postgres(error) => error.into(),
            ViewError::NotFound { .. }
            | ViewError::UnknownColumn(_)
            | ViewError::PageOutOfRange => Self::refused(error.to_string()),
        }
    }
}

/// The result of an apply run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApplyChangesResult {
    /// Whether every change committed.
    pub ok: bool,
    /// Rows updated.
    pub updated: u64,
    /// Rows inserted.
    pub inserted: u64,
    /// Rows deleted.
    pub deleted: u64,
    /// The failure that stopped the run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ApplyFailure>,
}

/// The values of one statement, in the order of their placeholders.
#[derive(Default)]
struct Params<'a> {
    values: Vec<&'a Cell>,
}

impl<'a> Params<'a> {
    /// Adds a value and returns its placeholder: `$1` for the first, `$2` for the second, and so on.
    fn bind(&mut self, value: &'a Cell) -> String {
        self.values.push(value);
        format!("${}", self.values.len())
    }
}

/// One statement of a change set, with the values that go with its placeholders.
#[derive(Debug)]
struct Statement<'a> {
    kind: ChangeKind,
    index: usize,
    sql: String,
    params: Vec<&'a Cell>,
}

impl Statement<'_> {
    /// The failure of this statement: the error, and the change it belongs to.
    fn failure(&self, info: PgErrorInfo) -> ApplyFailure {
        ApplyFailure {
            info: Box::new(info),
            failed: Some(FailedChange {
                kind: self.kind,
                index: self.index,
            }),
        }
    }
}

/// The message for an update or delete that did not change exactly one row, or `None` for one row.
fn row_count_message(kind: ChangeKind, rows: u64) -> Option<String> {
    let action = kind.as_str();
    match rows {
        1 => None,
        0 => Some(format!(
            "Could not {action} a row: it was not found. Someone else may have changed or deleted it. Refresh and try again."
        )),
        rows => Some(format!(
            "Refusing to {action} {rows} rows at once: the row key is not unique."
        )),
    }
}

/// The condition that finds the row of a key. Its values are added to `params`.
///
/// A row address is all three of its parts, each compared with its type: `tableoid = $n::oid AND
/// ctid = $n::tid AND xmin = $n::xid`. A key with one part missing is refused, so a `ctid` alone
/// never finds a row. A key column that is NULL is `IS NULL`, because `=` never matches NULL.
fn row_condition<'a>(
    params: &mut Params<'a>,
    key: &'a BTreeMap<String, Cell>,
    key_columns: &[String],
    use_addresses: bool,
) -> Result<String, ApplyFailure> {
    if use_addresses {
        let mut parts = Vec::with_capacity(ROW_ADDRESS.len());
        for (name, cast) in ROW_ADDRESS {
            let Some(value @ Cell::Text(_)) = key.get(name) else {
                return Err(ApplyFailure::refused(format!("Missing {name} for row")));
            };
            parts.push(format!("{name} = {}::{cast}", params.bind(value)));
        }
        return Ok(parts.join(" AND "));
    }
    let mut parts = Vec::with_capacity(key_columns.len());
    for column in key_columns {
        let Some(value) = key.get(column) else {
            return Err(ApplyFailure::refused(format!(
                "Missing key column \"{column}\""
            )));
        };
        parts.push(match value {
            Cell::Null => format!("{} IS NULL", quote_ident(column)),
            _ => format!("{} = {}", quote_ident(column), params.bind(value)),
        });
    }
    Ok(parts.join(" AND "))
}

/// The statements for a change set, in the order they run: deletes, updates, then inserts. Each
/// list keeps its order. An update without values is left out.
///
/// Every column and every row key is checked before a statement is built.
fn statements<'a>(
    shape: &RelationShape,
    changes: &'a RowChanges,
) -> Result<Vec<Statement<'a>>, ApplyFailure> {
    let use_addresses = shape.has_row_addresses();
    if shape.primary_key.is_empty() && !use_addresses {
        return Err(ApplyFailure::refused(
            "This relation has no primary key and cannot be edited.",
        ));
    }
    let key_columns: &[String] = if use_addresses {
        &[]
    } else {
        &shape.primary_key
    };
    for update in &changes.updates {
        for column in update.values.keys() {
            shape.check_column(column)?;
        }
    }
    for insert in &changes.inserts {
        for column in insert.values.keys() {
            shape.check_column(column)?;
        }
    }

    let table = qualified_name(&changes.schema, &changes.table);
    let mut statements = Vec::new();
    for (index, delete) in changes.deletes.iter().enumerate() {
        let mut params = Params::default();
        let condition = row_condition(&mut params, &delete.key, key_columns, use_addresses)?;
        statements.push(Statement {
            kind: ChangeKind::Delete,
            index,
            sql: format!("DELETE FROM {table} WHERE {condition}"),
            params: params.values,
        });
    }
    for (index, update) in changes.updates.iter().enumerate() {
        if update.values.is_empty() {
            continue;
        }
        let mut params = Params::default();
        let assignments: Vec<String> = update
            .values
            .iter()
            .map(|(column, value)| format!("{} = {}", quote_ident(column), params.bind(value)))
            .collect();
        let condition = row_condition(&mut params, &update.key, key_columns, use_addresses)?;
        statements.push(Statement {
            kind: ChangeKind::Update,
            index,
            sql: format!(
                "UPDATE {table} SET {} WHERE {condition}",
                assignments.join(", ")
            ),
            params: params.values,
        });
    }
    for (index, insert) in changes.inserts.iter().enumerate() {
        let mut params = Params::default();
        let sql = if insert.values.is_empty() {
            format!("INSERT INTO {table} DEFAULT VALUES")
        } else {
            let columns: Vec<String> = insert
                .values
                .keys()
                .map(|column| quote_ident(column))
                .collect();
            let placeholders: Vec<String> = insert
                .values
                .values()
                .map(|value| params.bind(value))
                .collect();
            format!(
                "INSERT INTO {table} ({}) VALUES ({})",
                columns.join(", "),
                placeholders.join(", ")
            )
        };
        statements.push(Statement {
            kind: ChangeKind::Insert,
            index,
            sql,
            params: params.values,
        });
    }
    Ok(statements)
}

/// The number of rows that the changes touched.
#[derive(Debug, Default)]
struct Counts {
    updated: u64,
    inserted: u64,
    deleted: u64,
}

/// Runs the changes in one transaction. A failure returns with the transaction still open; the
/// caller gives the connection back, which rolls it back.
async fn apply_on(
    connection: &mut Connection,
    changes: &RowChanges,
) -> Result<Counts, ApplyFailure> {
    let shape = relation_shape(connection, &changes.schema, &changes.table).await?;
    let statements = statements(&shape, changes)?;

    connection.batch("BEGIN").await?;
    let mut counts = Counts::default();
    for statement in &statements {
        let params: Vec<(&(dyn ToSql + Sync), Type)> = statement
            .params
            .iter()
            .map(|value| (*value as &(dyn ToSql + Sync), Type::UNKNOWN))
            .collect();
        let query = Query {
            sql: &statement.sql,
            params: &params,
        };
        let answer = connection
            .run(query, usize::MAX)
            .await
            .map_err(|error| statement.failure(PgErrorInfo::from(&error)))?;
        let rows = answer.count().unwrap_or(0);
        // A trigger can take over an insert, so only updates and deletes must report one row.
        if statement.kind != ChangeKind::Insert
            && let Some(message) = row_count_message(statement.kind, rows)
        {
            return Err(statement.failure(PgErrorInfo::message(message)));
        }
        match statement.kind {
            ChangeKind::Delete => counts.deleted += rows,
            ChangeKind::Update => counts.updated += rows,
            ChangeKind::Insert => counts.inserted += rows,
        }
    }
    connection.batch("COMMIT").await?;
    Ok(counts)
}

/// Applies a set of staged changes in one transaction.
///
/// A refusal or a failure of PostgreSQL is in the result, with `ok: false` and every count at 0.
///
/// # Errors
/// [`PgError`] when no connection can be taken from the pool.
pub async fn apply_changes(
    pool: &Pool,
    changes: &RowChanges,
) -> Result<ApplyChangesResult, PgError> {
    let mut connection = pool.get().await?;
    let outcome = apply_on(&mut connection, changes).await;
    connection.release();
    Ok(match outcome {
        Ok(counts) => ApplyChangesResult {
            ok: true,
            updated: counts.updated,
            inserted: counts.inserted,
            deleted: counts.deleted,
            error: None,
        },
        Err(failure) => ApplyChangesResult {
            ok: false,
            updated: 0,
            inserted: 0,
            deleted: 0,
            error: Some(failure),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn orders() -> RelationShape {
        RelationShape {
            kind: crate::admin::introspect::RelationKind::Table,
            columns: ["id", "name", "active", "note"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            primary_key: vec!["id".to_owned()],
            estimated_rows: None,
            heap_only: false,
        }
    }

    fn changes(table: &str) -> RowChanges {
        RowChanges {
            schema: "public".to_owned(),
            table: table.to_owned(),
            updates: Vec::new(),
            inserts: Vec::new(),
            deletes: Vec::new(),
        }
    }

    fn cell(value: &str) -> Cell {
        Cell::Text(value.to_owned())
    }

    fn key(entries: &[(&str, Cell)]) -> BTreeMap<String, Cell> {
        entries
            .iter()
            .map(|(column, value)| ((*column).to_owned(), value.clone()))
            .collect()
    }

    #[test]
    fn update_sets_values_then_the_key() {
        let mut request = changes("orders");
        request.updates = vec![UpdateChange {
            key: key(&[("id", cell("1"))]),
            values: key(&[("name", cell("Ann")), ("note", Cell::Null)]),
        }];
        let out = statements(&orders(), &request).expect("valid");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, ChangeKind::Update);
        assert_eq!(
            out[0].sql,
            "UPDATE \"public\".\"orders\" SET \"name\" = $1, \"note\" = $2 WHERE \"id\" = $3"
        );
        assert_eq!(out[0].params.len(), 3);
    }

    #[test]
    fn values_are_parameters_and_never_part_of_the_text() {
        let mut request = changes("orders");
        request.inserts = vec![InsertChange {
            values: key(&[("name", cell("x'; DROP TABLE orders; --"))]),
        }];
        let out = statements(&orders(), &request).expect("valid");
        assert_eq!(
            out[0].sql,
            "INSERT INTO \"public\".\"orders\" (\"name\") VALUES ($1)"
        );
        assert_eq!(out[0].params, vec![&cell("x'; DROP TABLE orders; --")]);
    }

    #[test]
    fn delete_uses_the_key_only() {
        let mut request = changes("orders");
        request.deletes = vec![DeleteChange {
            key: key(&[("id", cell("2"))]),
        }];
        let out = statements(&orders(), &request).expect("valid");
        assert_eq!(
            out[0].sql,
            "DELETE FROM \"public\".\"orders\" WHERE \"id\" = $1"
        );
    }

    #[test]
    fn insert_lists_columns_in_name_order() {
        let mut request = changes("orders");
        request.inserts = vec![InsertChange {
            values: key(&[
                ("name", cell("Bo")),
                ("id", cell("9")),
                ("active", Cell::Bool(true)),
            ]),
        }];
        let out = statements(&orders(), &request).expect("valid");
        assert_eq!(
            out[0].sql,
            "INSERT INTO \"public\".\"orders\" (\"active\", \"id\", \"name\") VALUES ($1, $2, $3)"
        );
    }

    #[test]
    fn an_insert_without_values_takes_the_defaults() {
        let mut request = changes("orders");
        request.inserts = vec![InsertChange {
            values: BTreeMap::new(),
        }];
        let out = statements(&orders(), &request).expect("valid");
        assert_eq!(
            out[0].sql,
            "INSERT INTO \"public\".\"orders\" DEFAULT VALUES"
        );
    }

    #[test]
    fn null_key_is_null_without_a_parameter() {
        let mut request = changes("orders");
        request.deletes = vec![DeleteChange {
            key: key(&[("id", Cell::Null)]),
        }];
        let out = statements(&orders(), &request).expect("valid");
        assert_eq!(
            out[0].sql,
            "DELETE FROM \"public\".\"orders\" WHERE \"id\" IS NULL"
        );
        assert!(out[0].params.is_empty());
    }

    #[test]
    fn composite_key_follows_primary_key_order() {
        let shape = RelationShape {
            kind: crate::admin::introspect::RelationKind::Table,
            columns: ["a", "b", "c"].into_iter().map(str::to_owned).collect(),
            primary_key: vec!["a".to_owned(), "b".to_owned()],
            estimated_rows: None,
            heap_only: false,
        };
        let mut request = changes("pairs");
        request.updates = vec![UpdateChange {
            key: key(&[("b", cell("y")), ("a", cell("1"))]),
            values: key(&[("c", cell("z"))]),
        }];
        let out = statements(&shape, &request).expect("valid");
        assert_eq!(
            out[0].sql,
            "UPDATE \"public\".\"pairs\" SET \"c\" = $1 WHERE \"a\" = $2 AND \"b\" = $3"
        );
    }

    #[test]
    fn rows_without_a_key_are_addressed_by_tableoid_ctid_and_xmin() {
        let shape = RelationShape {
            kind: crate::admin::introspect::RelationKind::Table,
            columns: vec!["name".to_owned()],
            primary_key: Vec::new(),
            estimated_rows: None,
            heap_only: true,
        };
        let address = |place: &str| {
            key(&[
                ("tableoid", cell("16384")),
                ("ctid", cell(place)),
                ("xmin", cell("741")),
            ])
        };
        let mut request = changes("t");
        request.updates = vec![UpdateChange {
            key: address("(0,1)"),
            values: key(&[("name", cell("Ann"))]),
        }];
        request.deletes = vec![DeleteChange {
            key: address("(0,2)"),
        }];
        let out = statements(&shape, &request).expect("valid");
        assert_eq!(
            out[0].sql,
            "DELETE FROM \"public\".\"t\" WHERE tableoid = $1::oid AND ctid = $2::tid AND xmin = $3::xid"
        );
        assert_eq!(
            out[0].params,
            vec![&cell("16384"), &cell("(0,2)"), &cell("741")]
        );
        assert_eq!(
            out[1].sql,
            "UPDATE \"public\".\"t\" SET \"name\" = $1 WHERE tableoid = $2::oid AND ctid = $3::tid AND xmin = $4::xid"
        );
    }

    #[test]
    fn a_row_address_with_a_part_missing_is_refused_and_names_the_part() {
        let shape = RelationShape {
            kind: crate::admin::introspect::RelationKind::Table,
            columns: vec!["name".to_owned()],
            primary_key: Vec::new(),
            estimated_rows: None,
            heap_only: true,
        };
        let refused = |entries: &[(&str, Cell)]| {
            let mut request = changes("t");
            request.deletes = vec![DeleteChange { key: key(entries) }];
            statements(&shape, &request)
                .expect_err("refused")
                .info
                .message
        };
        // A ctid alone finds no row: the other parts must be there too.
        assert_eq!(
            refused(&[("ctid", cell("(0,1)"))]),
            "Missing tableoid for row"
        );
        assert_eq!(
            refused(&[("tableoid", cell("16384")), ("ctid", cell("(0,1)"))]),
            "Missing xmin for row"
        );
        assert_eq!(
            refused(&[
                ("tableoid", cell("16384")),
                ("ctid", Cell::Null),
                ("xmin", cell("741")),
            ]),
            "Missing ctid for row"
        );
    }

    #[test]
    fn order_is_deletes_updates_inserts_and_skipped_updates_keep_indexes() {
        let mut request = changes("orders");
        request.deletes = vec![
            DeleteChange {
                key: key(&[("id", cell("1"))]),
            },
            DeleteChange {
                key: key(&[("id", cell("2"))]),
            },
        ];
        request.updates = vec![
            UpdateChange {
                key: key(&[("id", cell("3"))]),
                values: BTreeMap::new(),
            },
            UpdateChange {
                key: key(&[("id", cell("4"))]),
                values: key(&[("name", cell("Cy"))]),
            },
        ];
        request.inserts = vec![InsertChange {
            values: key(&[("name", cell("Di"))]),
        }];
        let out = statements(&orders(), &request).expect("valid");
        assert_eq!(
            out.iter()
                .map(|statement| (statement.kind, statement.index))
                .collect::<Vec<_>>(),
            [
                (ChangeKind::Delete, 0),
                (ChangeKind::Delete, 1),
                (ChangeKind::Update, 1),
                (ChangeKind::Insert, 0),
            ]
        );
    }

    #[test]
    fn refusals_name_the_problem() {
        let mut request = changes("orders");
        request.updates = vec![UpdateChange {
            key: key(&[("id", cell("1"))]),
            values: key(&[("nope", Cell::Null)]),
        }];
        let error = statements(&orders(), &request).expect_err("unknown column");
        assert_eq!(error.info.message, "Unknown column \"nope\"");

        let mut request = changes("orders");
        request.deletes = vec![DeleteChange {
            key: key(&[("name", cell("x"))]),
        }];
        let error = statements(&orders(), &request).expect_err("missing key");
        assert_eq!(error.info.message, "Missing key column \"id\"");

        let mut request = changes("orders");
        request.deletes = vec![DeleteChange {
            key: key(&[("id", cell("1"))]),
        }];
        let view = RelationShape {
            kind: crate::admin::introspect::RelationKind::View,
            columns: vec!["name".to_owned()],
            primary_key: Vec::new(),
            estimated_rows: None,
            heap_only: true,
        };
        let error = statements(&view, &request).expect_err("view");
        assert_eq!(
            error.info.message,
            "This relation has no primary key and cannot be edited."
        );
    }

    #[test]
    fn row_count_messages_explain_the_count() {
        assert_eq!(row_count_message(ChangeKind::Update, 1), None);
        assert_eq!(
            row_count_message(ChangeKind::Update, 0).expect("zero is refused"),
            "Could not update a row: it was not found. Someone else may have changed or deleted it. Refresh and try again."
        );
        assert_eq!(
            row_count_message(ChangeKind::Delete, 3).expect("many are refused"),
            "Refusing to delete 3 rows at once: the row key is not unique."
        );
    }
}
