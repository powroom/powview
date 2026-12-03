//! Grid edits: transactional cell `INSERT` / `UPDATE` / `DELETE`.
//!
//! Port of `applyChanges` and its helpers (`relationShape`, `usesCtid`,
//! `changeStatements`, `keyCondition`, `assertOne`, `InvalidViewError`) from
//! `src/server/data.server.ts`. The reference binds values with the extended
//! protocol; the port emits them with [`crate::literal`] because dynamic SQL
//! goes through the simple protocol. The statements are equivalent: a text
//! literal is coerced by PostgreSQL exactly like an unknown-typed text bind
//! parameter, and booleans use the `bool` literal.
//!
//! Rows are identified the reference's way: a primary key when the relation
//! has one, `ctid` for an ordinary table without one. Everything runs in one
//! transaction; a failure rolls all changes back.

use std::marker::PhantomData;

use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sqlx::{AssertSqlSafe, Connection as _, PgConnection, PgPool, Row as _, raw_sql};

use crate::literal::{LiteralError, qualified_name, quote_ident, string_literal};
use crate::pg_error::{PgErrorInfo, is_pg_error, pg_error_info};
use crate::rows::Cell;

/// An insertion-ordered string-keyed map, like a JavaScript object read from
/// JSON. `indexmap`'s serde support is not enabled in this workspace, so the
/// grid change maps carry their own small implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderedMap<T> {
    entries: Vec<(String, T)>,
}

impl<T> Default for OrderedMap<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

impl<T> OrderedMap<T> {
    /// An empty map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts a value. An existing key keeps its position, like a JavaScript
    /// object assignment.
    pub fn insert(&mut self, key: String, value: T) -> Option<T> {
        if let Some((_, existing)) = self.entries.iter_mut().find(|(name, _)| *name == key) {
            return Some(std::mem::replace(existing, value));
        }
        self.entries.push((key, value));
        None
    }

    /// The value of a key.
    pub fn get(&self, key: &str) -> Option<&T> {
        self.entries
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    /// Whether the map has a key.
    pub fn contains_key(&self, key: &str) -> bool {
        self.entries.iter().any(|(name, _)| name == key)
    }

    /// The keys in insertion order.
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.entries.iter().map(|(key, _)| key)
    }

    /// The entries in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &T)> {
        self.entries.iter().map(|(key, value)| (key, value))
    }

    /// Whether the map has no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

impl<T> FromIterator<(String, T)> for OrderedMap<T> {
    fn from_iter<I: IntoIterator<Item = (String, T)>>(iter: I) -> Self {
        let mut map = Self::new();
        for (key, value) in iter {
            map.insert(key, value);
        }
        map
    }
}

impl<T: Serialize> Serialize for OrderedMap<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.entries.len()))?;
        for (key, value) in &self.entries {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for OrderedMap<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OrderedMapVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for OrderedMapVisitor<T> {
            type Value = OrderedMap<T>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = OrderedMap::new();
                while let Some((key, value)) = map.next_entry::<String, T>()? {
                    out.insert(key, value);
                }
                Ok(out)
            }
        }

        deserializer.deserialize_map(OrderedMapVisitor(PhantomData))
    }
}

/// A row key: column name to value, in request order.
pub type RowKey = OrderedMap<Cell>;

/// The value written to one cell. `{ "default": true }` means "use the column
/// default".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EditValue {
    /// A cell value.
    Value(Cell),
    /// The column default.
    Default(DefaultValue),
}

/// The `{ "default": true }` marker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultValue {
    /// Always `true` in requests.
    pub default: bool,
}

/// One updated row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateChange {
    /// Identifies the row.
    pub key: RowKey,
    /// New cell values.
    pub values: OrderedMap<Cell>,
}

/// One inserted row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InsertChange {
    /// Cell values; a default marker leaves the column out.
    pub values: OrderedMap<EditValue>,
}

/// One deleted row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeleteChange {
    /// Identifies the row.
    pub key: RowKey,
}

/// A set of staged grid changes, like `RowChanges`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RowChanges {
    /// Schema of the edited relation.
    pub schema: String,
    /// Relation name.
    pub table: String,
    /// Changed rows.
    pub updates: Vec<UpdateChange>,
    /// New rows.
    pub inserts: Vec<InsertChange>,
    /// Deleted rows.
    pub deletes: Vec<DeleteChange>,
}

/// The shape of a relation, like `RelationShape`.
#[derive(Debug, Clone, PartialEq)]
pub struct RelationShape {
    /// `pg_class.relkind`: `r` table, `v` view, `m` materialized view, ...
    pub kind: String,
    /// Columns in attribute order.
    pub columns: Vec<String>,
    /// Primary key columns in key order.
    pub primary_key: Vec<String>,
    /// `pg_class.reltuples`, or `None` for a never-analyzed relation.
    pub estimated_rows: Option<f64>,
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

/// One statement `apply_changes` runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeStatement {
    /// What the statement does.
    pub kind: ChangeKind,
    /// The change's position in its list, to point a failure at its row.
    pub index: usize,
    /// SQL text with literals already encoded.
    pub sql: String,
}

/// The staged change that failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FailedChange {
    /// Delete, update or insert.
    pub kind: ChangeKind,
    /// Position in that list.
    pub index: usize,
}

/// Why applying changes failed, besides a database error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApplyFailure {
    /// PostgreSQL error fields, or the validation error message.
    #[serde(flatten)]
    pub info: PgErrorInfo,
    /// The statement that failed, when it got as far as running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    /// Which staged change failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed: Option<FailedChange>,
}

/// The result of an apply run, like `ApplyChangesResult`.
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
    /// The first failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ApplyFailure>,
}

/// A change set that cannot be turned into statements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyError {
    /// The relation has no primary key and is not an ordinary table.
    NoPrimaryKey,
    /// A column does not exist.
    UnknownColumn(String),
    /// A row key lacks one of the primary key columns.
    MissingKeyColumn(String),
    /// A row key of a `ctid` table lacks its `ctid`.
    MissingCtid,
    /// A literal cannot be represented in SQL.
    Literal(LiteralError),
    /// A row key matched no row or more than one row.
    Message(String),
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoPrimaryKey => {
                formatter.write_str("This relation has no primary key and cannot be edited.")
            }
            Self::UnknownColumn(column) => write!(formatter, "Unknown column \"{column}\""),
            Self::MissingKeyColumn(column) => write!(formatter, "Missing key column \"{column}\""),
            Self::MissingCtid => formatter.write_str("Missing ctid for row"),
            Self::Literal(error) => error.fmt(formatter),
            Self::Message(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ApplyError {}

/// Whether a relation is addressed by `ctid`: an ordinary table without a
/// primary key.
pub fn uses_ctid(shape: &RelationShape) -> bool {
    shape.kind == "r" && shape.primary_key.is_empty()
}

fn check_columns(
    shape: &RelationShape,
    names: impl IntoIterator<Item = String>,
) -> Result<(), ApplyError> {
    for name in names {
        if !shape.columns.contains(&name) {
            return Err(ApplyError::UnknownColumn(name));
        }
    }
    Ok(())
}

fn cell_literal(value: &Cell) -> Result<String, ApplyError> {
    match value {
        Cell::Null => Ok("NULL".to_owned()),
        Cell::Bool(value) => Ok(if *value { "TRUE" } else { "FALSE" }.to_owned()),
        Cell::Text(value) => string_literal(value).map_err(ApplyError::Literal),
    }
}

fn key_condition(key: &RowKey, use_ctid: bool) -> Result<String, ApplyError> {
    if use_ctid {
        let Some(Cell::Text(ctid)) = key.get("ctid") else {
            // The key check below reports the exact reference message.
            return Err(ApplyError::MissingCtid);
        };
        return Ok(format!(
            "ctid = {}::tid",
            string_literal(ctid).map_err(ApplyError::Literal)?
        ));
    }
    let parts = key
        .iter()
        .map(|(column, value)| {
            if matches!(value, Cell::Null) {
                Ok(format!("{} IS NULL", quote_ident(column)))
            } else {
                Ok(format!(
                    "{} = {}",
                    quote_ident(column),
                    cell_literal(value)?
                ))
            }
        })
        .collect::<Result<Vec<_>, ApplyError>>()?;
    Ok(parts.join(" AND "))
}

fn pick(key: &RowKey, columns: &[String]) -> RowKey {
    columns
        .iter()
        .map(|column| {
            (
                column.clone(),
                key.get(column).cloned().unwrap_or(Cell::Null),
            )
        })
        .collect()
}

/// The statements for a set of row changes, in the order they run (deletes,
/// updates, inserts), like `changeStatements`.
///
/// Every column and row key is checked before a statement is built, so nothing
/// runs on a bad change.
pub fn change_statements(
    shape: &RelationShape,
    changes: &RowChanges,
) -> Result<Vec<ChangeStatement>, ApplyError> {
    let use_ctid = shape.primary_key.is_empty();
    if use_ctid && shape.kind != "r" {
        return Err(ApplyError::NoPrimaryKey);
    }
    let key_columns: Vec<String> = if use_ctid {
        Vec::new()
    } else {
        shape.primary_key.clone()
    };
    for update in &changes.updates {
        check_columns(
            shape,
            update
                .values
                .keys()
                .cloned()
                .chain(key_columns.iter().cloned()),
        )?;
    }
    for insert in &changes.inserts {
        check_columns(shape, insert.values.keys().cloned())?;
    }
    let check_key = |key: &RowKey| -> Result<(), ApplyError> {
        if use_ctid {
            if !matches!(key.get("ctid"), Some(Cell::Text(_))) {
                return Err(ApplyError::MissingCtid);
            }
        } else {
            for column in &key_columns {
                if !key.contains_key(column) {
                    return Err(ApplyError::MissingKeyColumn(column.clone()));
                }
            }
        }
        Ok(())
    };
    for update in &changes.updates {
        check_key(&update.key)?;
    }
    for delete in &changes.deletes {
        check_key(&delete.key)?;
    }

    let table = qualified_name(&changes.schema, &changes.table);
    let mut statements = Vec::new();
    for (index, delete) in changes.deletes.iter().enumerate() {
        let key = if use_ctid {
            pick(&delete.key, &["ctid".to_owned()])
        } else {
            pick(&delete.key, &key_columns)
        };
        statements.push(ChangeStatement {
            kind: ChangeKind::Delete,
            index,
            sql: format!(
                "DELETE FROM {table} WHERE {}",
                key_condition(&key, use_ctid)?
            ),
        });
    }
    for (index, update) in changes.updates.iter().enumerate() {
        if update.values.is_empty() {
            continue;
        }
        let sets = update
            .values
            .iter()
            .map(|(column, value)| {
                Ok(format!(
                    "{} = {}",
                    quote_ident(column),
                    cell_literal(value)?
                ))
            })
            .collect::<Result<Vec<_>, ApplyError>>()?;
        let key = if use_ctid {
            pick(&update.key, &["ctid".to_owned()])
        } else {
            pick(&update.key, &key_columns)
        };
        statements.push(ChangeStatement {
            kind: ChangeKind::Update,
            index,
            sql: format!(
                "UPDATE {table} SET {} WHERE {}",
                sets.join(", "),
                key_condition(&key, use_ctid)?
            ),
        });
    }
    for (index, insert) in changes.inserts.iter().enumerate() {
        let entries: Vec<(&String, &EditValue)> = insert
            .values
            .iter()
            .filter(|(_, value)| !matches!(value, EditValue::Default(_)))
            .collect();
        let sql = if entries.is_empty() {
            format!("INSERT INTO {table} DEFAULT VALUES")
        } else {
            let columns = entries
                .iter()
                .map(|(column, _)| quote_ident(column))
                .collect::<Vec<_>>()
                .join(", ");
            let values = entries
                .iter()
                .map(|(_, value)| match value {
                    EditValue::Value(value) => cell_literal(value),
                    EditValue::Default(_) => unreachable!("DEFAULT values were filtered"),
                })
                .collect::<Result<Vec<_>, ApplyError>>()?
                .join(", ");
            format!("INSERT INTO {table} ({columns}) VALUES ({values})")
        };
        statements.push(ChangeStatement {
            kind: ChangeKind::Insert,
            index,
            sql,
        });
    }
    Ok(statements)
}

/// Refuses an update or delete whose key matched zero or several rows, like
/// `assertOne`.
pub fn assert_one(row_count: u64, action: &str) -> Result<(), ApplyError> {
    if row_count == 0 {
        return Err(ApplyError::Message(format!(
            "Could not {action} a row: it was not found. Someone else may have changed or deleted it. Refresh and try again."
        )));
    }
    if row_count > 1 {
        return Err(ApplyError::Message(format!(
            "Refusing to {action} {row_count} rows at once: the row key is not unique."
        )));
    }
    Ok(())
}

/// The relation's shape from the catalog, like `relationShape`.
pub(crate) async fn relation_shape(
    connection: &mut PgConnection,
    schema: &str,
    table: &str,
) -> Result<RelationShape, ShapeError> {
    let row = sqlx::query(
        "SELECT c.relkind::text AS kind,
                (SELECT array_agg(a.attname::text ORDER BY a.attnum) FROM pg_attribute a
                  WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped) AS columns,
                (SELECT array_agg(a.attname::text ORDER BY k.ord)
                   FROM pg_constraint con
                   CROSS JOIN LATERAL unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord)
                   JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum
                  WHERE con.conrelid = c.oid AND con.contype = 'p') AS pk,
                CASE WHEN c.reltuples < 0 THEN NULL ELSE c.reltuples::float8 END AS estimated
           FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = $1 AND c.relname = $2",
    )
    .bind(schema)
    .bind(table)
    .fetch_optional(&mut *connection)
    .await?;
    let Some(row) = row else {
        return Err(ShapeError::NotFound(format!(
            "Relation {schema}.{table} does not exist"
        )));
    };
    let kind: String = row.try_get("kind")?;
    let columns: Option<Vec<String>> = row.try_get("columns")?;
    let primary_key: Option<Vec<String>> = row.try_get("pk")?;
    let estimated_rows: Option<f64> = row.try_get("estimated")?;
    Ok(RelationShape {
        kind,
        columns: columns.unwrap_or_default(),
        primary_key: primary_key.unwrap_or_default(),
        estimated_rows,
    })
}

/// A relation lookup failed.
pub(crate) enum ShapeError {
    /// The relation does not exist (or is not visible).
    NotFound(String),
    /// The catalog query failed.
    Sql(sqlx::Error),
}

impl From<sqlx::Error> for ShapeError {
    fn from(error: sqlx::Error) -> Self {
        Self::Sql(error)
    }
}

impl std::fmt::Display for ShapeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(message) => formatter.write_str(message),
            Self::Sql(error) => error.fmt(formatter),
        }
    }
}

/// Why a statement in the loop failed.
enum Problem {
    Shape(ShapeError),
    Sql(sqlx::Error),
    Validation(ApplyError),
}

impl Problem {
    fn is_pg(&self) -> bool {
        match self {
            Self::Shape(error) => match error {
                ShapeError::Sql(error) => is_pg_error(error),
                ShapeError::NotFound(_) => false,
            },
            Self::Sql(error) => is_pg_error(error),
            Self::Validation(_) => false,
        }
    }

    fn info(&self) -> PgErrorInfo {
        match self {
            Self::Shape(error) => match error {
                ShapeError::NotFound(message) => PgErrorInfo {
                    message: message.clone(),
                    ..PgErrorInfo::default()
                },
                ShapeError::Sql(error) => pg_error_info(error),
            },
            Self::Sql(error) => pg_error_info(error),
            Self::Validation(error) => PgErrorInfo {
                message: error.to_string(),
                ..PgErrorInfo::default()
            },
        }
    }
}

/// Applies a set of staged grid changes in one transaction, like
/// `applyChanges`. Connection acquisition failures are returned as `Err`;
/// statement and validation failures are returned in the result.
pub async fn apply_changes(
    pool: &PgPool,
    changes: &RowChanges,
) -> Result<ApplyChangesResult, sqlx::Error> {
    let mut connection = pool.acquire().await?;
    let mut result = ApplyChangesResult {
        ok: true,
        updated: 0,
        inserted: 0,
        deleted: 0,
        error: None,
    };
    let mut current = String::new();
    let mut failed: Option<FailedChange> = None;
    let mut problem: Option<Problem> = None;

    let shape = match relation_shape(&mut connection, &changes.schema, &changes.table).await {
        Ok(shape) => Some(shape),
        Err(error) => {
            problem = Some(Problem::Shape(error));
            None
        }
    };
    let statements = match shape {
        Some(shape) => match change_statements(&shape, changes) {
            Ok(statements) => Some(statements),
            Err(error) => {
                problem = Some(Problem::Validation(error));
                None
            }
        },
        None => None,
    };

    let mut transaction = if problem.is_none() {
        match connection.begin().await {
            Ok(transaction) => Some(transaction),
            Err(error) => {
                problem = Some(Problem::Sql(error));
                None
            }
        }
    } else {
        None
    };

    if let (Some(statements), Some(transaction)) = (&statements, transaction.as_mut())
        && problem.is_none()
    {
        for statement in statements {
            current = statement.sql.clone();
            failed = Some(FailedChange {
                kind: statement.kind,
                index: statement.index,
            });
            match raw_sql(AssertSqlSafe(statement.sql.as_str()))
                .execute(&mut **transaction)
                .await
            {
                Ok(done) => {
                    if statement.kind == ChangeKind::Insert {
                        result.inserted += 1;
                        continue;
                    }
                    match assert_one(done.rows_affected(), statement.kind.as_str()) {
                        Ok(()) => {
                            if statement.kind == ChangeKind::Delete {
                                result.deleted += 1;
                            } else {
                                result.updated += 1;
                            }
                        }
                        Err(error) => {
                            problem = Some(Problem::Validation(error));
                            break;
                        }
                    }
                }
                Err(error) => {
                    problem = Some(Problem::Sql(error));
                    break;
                }
            }
        }
    }

    if problem.is_none() {
        failed = None;
        if let Some(transaction) = transaction.take()
            && let Err(error) = transaction.commit().await
        {
            problem = Some(Problem::Sql(error));
        }
    }

    let mut close_connection = false;
    if let Some(failure) = problem {
        let mut broken = !failure.is_pg();
        if let Some(transaction) = transaction.take()
            && transaction.rollback().await.is_err()
        {
            broken = true;
        }
        result.ok = false;
        result.updated = 0;
        result.inserted = 0;
        result.deleted = 0;
        result.error = Some(ApplyFailure {
            info: failure.info(),
            change: (!current.is_empty()).then_some(current),
            failed,
        });
        close_connection = broken;
    }
    drop(transaction);
    if close_connection {
        connection.close_on_drop();
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn orders() -> RelationShape {
        RelationShape {
            kind: "r".to_owned(),
            columns: ["id", "name", "active", "note"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            primary_key: vec!["id".to_owned()],
            estimated_rows: None,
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

    #[test]
    fn update_sets_values_then_the_key() {
        let mut values = OrderedMap::new();
        values.insert("name".to_owned(), cell("Ann"));
        values.insert("note".to_owned(), Cell::Null);
        let mut key = OrderedMap::new();
        key.insert("id".to_owned(), cell("1"));
        let mut request = changes("orders");
        request.updates = vec![UpdateChange { key, values }];
        let out = change_statements(&orders(), &request).expect("valid");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, ChangeKind::Update);
        assert_eq!(
            out[0].sql,
            "UPDATE \"public\".\"orders\" SET \"name\" = $pv$Ann$pv$, \"note\" = NULL WHERE \"id\" = $pv$1$pv$"
        );
    }

    #[test]
    fn delete_uses_the_key_only() {
        let mut key = OrderedMap::new();
        key.insert("id".to_owned(), cell("2"));
        let mut request = changes("orders");
        request.deletes = vec![DeleteChange { key }];
        let out = change_statements(&orders(), &request).expect("valid");
        assert_eq!(
            out[0].sql,
            "DELETE FROM \"public\".\"orders\" WHERE \"id\" = $pv$2$pv$"
        );
    }

    #[test]
    fn insert_lists_columns_in_request_order() {
        let mut values = OrderedMap::new();
        values.insert("id".to_owned(), EditValue::Value(cell("9")));
        values.insert("name".to_owned(), EditValue::Value(cell("Bo")));
        values.insert("active".to_owned(), EditValue::Value(Cell::Bool(true)));
        let mut request = changes("orders");
        request.inserts = vec![InsertChange { values }];
        let out = change_statements(&orders(), &request).expect("valid");
        assert_eq!(
            out[0].sql,
            "INSERT INTO \"public\".\"orders\" (\"id\", \"name\", \"active\") VALUES ($pv$9$pv$, $pv$Bo$pv$, TRUE)"
        );
    }

    #[test]
    fn null_key_is_null_without_a_literal() {
        let mut key = OrderedMap::new();
        key.insert("id".to_owned(), Cell::Null);
        let mut request = changes("orders");
        request.deletes = vec![DeleteChange { key }];
        let out = change_statements(&orders(), &request).expect("valid");
        assert_eq!(
            out[0].sql,
            "DELETE FROM \"public\".\"orders\" WHERE \"id\" IS NULL"
        );
    }

    #[test]
    fn composite_key_follows_primary_key_order() {
        let shape = RelationShape {
            kind: "r".to_owned(),
            columns: ["a", "b", "c"].into_iter().map(str::to_owned).collect(),
            primary_key: vec!["a".to_owned(), "b".to_owned()],
            estimated_rows: None,
        };
        let mut key = OrderedMap::new();
        key.insert("b".to_owned(), cell("y"));
        key.insert("a".to_owned(), cell("1"));
        let mut values = OrderedMap::new();
        values.insert("c".to_owned(), cell("z"));
        let mut request = changes("pairs");
        request.updates = vec![UpdateChange { key, values }];
        let out = change_statements(&shape, &request).expect("valid");
        assert_eq!(
            out[0].sql,
            "UPDATE \"public\".\"pairs\" SET \"c\" = $pv$z$pv$ WHERE \"a\" = $pv$1$pv$ AND \"b\" = $pv$y$pv$"
        );
    }

    #[test]
    fn ctid_rows_are_addressed_by_ctid() {
        let shape = RelationShape {
            kind: "r".to_owned(),
            columns: vec!["name".to_owned()],
            primary_key: Vec::new(),
            estimated_rows: None,
        };
        let mut update_key = OrderedMap::new();
        update_key.insert("ctid".to_owned(), cell("(0,1)"));
        let mut update_values = OrderedMap::new();
        update_values.insert("name".to_owned(), cell("Ann"));
        let mut delete_key = OrderedMap::new();
        delete_key.insert("ctid".to_owned(), cell("(0,2)"));
        let mut request = changes("t");
        request.updates = vec![UpdateChange {
            key: update_key,
            values: update_values,
        }];
        request.deletes = vec![DeleteChange { key: delete_key }];
        let out = change_statements(&shape, &request).expect("valid");
        assert_eq!(
            out[0].sql,
            "DELETE FROM \"public\".\"t\" WHERE ctid = $pv$(0,2)$pv$::tid"
        );
        assert_eq!(
            out[1].sql,
            "UPDATE \"public\".\"t\" SET \"name\" = $pv$Ann$pv$ WHERE ctid = $pv$(0,1)$pv$::tid"
        );
    }

    #[test]
    fn default_values_are_left_out() {
        let mut values = OrderedMap::new();
        values.insert(
            "id".to_owned(),
            EditValue::Default(DefaultValue { default: true }),
        );
        values.insert("name".to_owned(), EditValue::Value(cell("Bo")));
        values.insert(
            "active".to_owned(),
            EditValue::Default(DefaultValue { default: true }),
        );
        values.insert("note".to_owned(), EditValue::Value(Cell::Null));
        let mut request = changes("orders");
        request.inserts = vec![InsertChange { values }];
        let out = change_statements(&orders(), &request).expect("valid");
        assert_eq!(
            out[0].sql,
            "INSERT INTO \"public\".\"orders\" (\"name\", \"note\") VALUES ($pv$Bo$pv$, NULL)"
        );

        let mut request = changes("orders");
        request.inserts = vec![InsertChange {
            values: OrderedMap::new(),
        }];
        let out = change_statements(&orders(), &request).expect("valid");
        assert_eq!(
            out[0].sql,
            "INSERT INTO \"public\".\"orders\" DEFAULT VALUES"
        );
    }

    #[test]
    fn order_is_deletes_updates_inserts_and_skipped_updates_keep_indexes() {
        let mut delete1 = OrderedMap::new();
        delete1.insert("id".to_owned(), cell("1"));
        let mut delete2 = OrderedMap::new();
        delete2.insert("id".to_owned(), cell("2"));
        let mut skipped_key = OrderedMap::new();
        skipped_key.insert("id".to_owned(), cell("3"));
        let mut update_key = OrderedMap::new();
        update_key.insert("id".to_owned(), cell("4"));
        let mut update_values = OrderedMap::new();
        update_values.insert("name".to_owned(), cell("Cy"));
        let mut insert_values = OrderedMap::new();
        insert_values.insert("name".to_owned(), EditValue::Value(cell("Di")));
        let mut request = changes("orders");
        request.deletes = vec![DeleteChange { key: delete1 }, DeleteChange { key: delete2 }];
        request.updates = vec![
            UpdateChange {
                key: skipped_key,
                values: OrderedMap::new(),
            },
            UpdateChange {
                key: update_key,
                values: update_values,
            },
        ];
        request.inserts = vec![InsertChange {
            values: insert_values,
        }];
        let out = change_statements(&orders(), &request).expect("valid");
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
    fn validation_messages_match_the_reference() {
        let mut values = OrderedMap::new();
        values.insert("nope".to_owned(), Cell::Null);
        let mut key = OrderedMap::new();
        key.insert("id".to_owned(), cell("1"));
        let mut request = changes("orders");
        request.updates = vec![UpdateChange { key, values }];
        let error = change_statements(&orders(), &request).expect_err("unknown column");
        assert_eq!(error.to_string(), "Unknown column \"nope\"");

        let mut key = OrderedMap::new();
        key.insert("name".to_owned(), cell("x"));
        let mut request = changes("orders");
        request.deletes = vec![DeleteChange { key }];
        let error = change_statements(&orders(), &request).expect_err("missing key");
        assert_eq!(error.to_string(), "Missing key column \"id\"");

        let view = RelationShape {
            kind: "v".to_owned(),
            columns: vec!["name".to_owned()],
            primary_key: Vec::new(),
            estimated_rows: None,
        };
        let mut key = OrderedMap::new();
        key.insert("ctid".to_owned(), cell("(0,1)"));
        let mut request = changes("v");
        request.deletes = vec![DeleteChange { key }];
        let error = change_statements(&view, &request).expect_err("view");
        assert_eq!(
            error.to_string(),
            "This relation has no primary key and cannot be edited."
        );
    }

    #[test]
    fn assert_one_messages_match_the_reference() {
        assert_eq!(
            assert_one(0, "update").expect_err("zero").to_string(),
            "Could not update a row: it was not found. Someone else may have changed or deleted it. Refresh and try again."
        );
        assert_eq!(
            assert_one(3, "delete").expect_err("many").to_string(),
            "Refusing to delete 3 rows at once: the row key is not unique."
        );
        assert!(assert_one(1, "update").is_ok());
    }
}
