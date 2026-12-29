//! Finding objects by a part of their name.
//!
//! A query is split into words at white space and dots. An object is found when every word occurs
//! in its full name, and at least one word occurs in its own name. So `orders` finds the table
//! `orders` but not its columns, and `orders status` finds the column `orders.status`.
//!
//! Partitions are left out, because their parent is found. The same goes for the columns and
//! indexes of partitions, dropped columns, internal triggers, and the row types and array types
//! that PostgreSQL makes for tables. What belongs to an extension is left out too, with everything
//! on its tables.

use postgres_types::Type;

use super::error::AdminError;
use super::introspect::{USER_FUNCTIONS, USER_SCHEMAS, not_extension_member};
use crate::postgres::{Connection, PgError, Row};

/// The most labels of an enum that a result shows.
const LABELS_SHOWN: usize = 10;

/// A kind of object that a search finds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectKind {
    /// Tables, foreign tables and partitioned tables.
    Table,
    /// Views and materialized views.
    View,
    /// Columns of tables and views.
    Column,
    /// Indexes of tables.
    Index,
    /// Functions and procedures.
    Function,
    /// Enums, domains, composite and range types.
    Type,
    /// Sequences.
    Sequence,
    /// Triggers.
    Trigger,
}

impl ObjectKind {
    /// Every kind, in the order that the results list them.
    pub const ALL: [Self; 8] = [
        Self::Table,
        Self::View,
        Self::Type,
        Self::Function,
        Self::Sequence,
        Self::Column,
        Self::Index,
        Self::Trigger,
    ];

    /// The word that names the kind in a result, and in the SQL of this module.
    pub fn code(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::View => "view",
            Self::Column => "column",
            Self::Index => "index",
            Self::Function => "function",
            Self::Type => "type",
            Self::Sequence => "sequence",
            Self::Trigger => "trigger",
        }
    }

    /// The kind with this code, or `None`.
    fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.code() == code)
    }
}

/// An object that a search found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMatch {
    /// The kind of the object.
    pub kind: ObjectKind,
    /// The schema of the object, or of the table that it belongs to.
    pub schema: String,
    /// The table of a column, an index or a trigger.
    pub table: Option<String>,
    /// The name of the object.
    pub name: String,
    /// What tells the object apart: the type of a column, the arguments and result of a function,
    /// the labels of an enum, or the kind of a domain, composite, range or foreign table.
    pub detail: Option<String>,
}

/// The words of a query: it is split at white space and at dots, and empty parts are dropped.
pub fn words(query: &str) -> Vec<&str> {
    query
        .split(|character: char| character.is_whitespace() || character == '.')
        .filter(|word| !word.is_empty())
        .collect()
}

/// Finds objects of the kinds that match every word, the best matches first, and the number of all
/// matches. Only `limit` objects are read.
///
/// # Errors
/// [`AdminError::Refused`] when there is no word, a word is empty or no kind is given, and
/// [`AdminError`] when PostgreSQL refuses the query.
pub async fn search_objects(
    connection: &mut Connection,
    words: &[&str],
    kinds: &[ObjectKind],
    limit: i64,
) -> Result<(Vec<SearchMatch>, i64), AdminError> {
    if words.is_empty() || words.iter().any(|word| word.is_empty()) {
        return Err(AdminError::Refused("Give a part of a name.".to_owned()));
    }
    if kinds.is_empty() {
        return Err(AdminError::Refused(
            "Name at least one kind, or leave kinds out.".to_owned(),
        ));
    }
    let codes: Vec<&str> = kinds.iter().map(|kind| kind.code()).collect();
    let rows = connection
        .query(
            &search_sql(),
            &[
                (&words, Type::TEXT_ARRAY),
                (&codes, Type::TEXT_ARRAY),
                (&limit, Type::INT8),
            ],
        )
        .await?;
    let total = match rows.first() {
        Some(row) => row.get("total")?,
        None => 0,
    };
    let found = rows
        .iter()
        .map(search_match)
        .collect::<Result<Vec<_>, PgError>>()?;
    Ok((found, total))
}

/// Reads one row of the query of [`search_objects`].
fn search_match(row: &Row) -> Result<SearchMatch, PgError> {
    let code: String = row.get("kind")?;
    let kind = ObjectKind::from_code(&code).ok_or_else(|| PgError::Value {
        column: "kind".to_owned(),
        source: format!("there is no object kind \"{code}\"").into(),
    })?;
    let labels: Option<Vec<String>> = row.get("labels")?;
    let detail = match labels {
        Some(labels) => Some(enum_detail(&labels)),
        None => row.get("detail")?,
    };
    Ok(SearchMatch {
        kind,
        schema: row.get("schema")?,
        table: row.get("table_name")?,
        name: row.get("name")?,
        detail,
    })
}

/// The detail of an enum: its first labels. The query reads one label more than is shown, so
/// that a longer list can be told apart.
fn enum_detail(labels: &[String]) -> String {
    let shown: Vec<&str> = labels
        .iter()
        .take(LABELS_SHOWN)
        .map(String::as_str)
        .collect();
    let more = if labels.len() > LABELS_SHOWN {
        ", …"
    } else {
        ""
    };
    format!("enum ({}{more})", shown.join(", "))
}

/// The SQL of [`search_objects`]. Each object of every kind is one row of `found`. The words are
/// `$1`, the kinds are `$2` and the limit is `$3`.
fn search_sql() -> String {
    let relations = not_extension_member("c.oid", "pg_class");
    let types = not_extension_member("t.oid", "pg_type");
    format!(
        r#"WITH words AS (SELECT lower(word) AS word FROM unnest($1::text[]) AS u(word)),
found AS (
  SELECT 'table' AS kind, 0 AS kind_rank, n.nspname::text AS schema, NULL::text AS table_name,
         c.relname::text AS name, n.nspname::text || '.' || c.relname::text AS full_name,
         CASE c.relkind WHEN 'f' THEN 'foreign table' WHEN 'p' THEN 'partitioned table' END AS detail,
         NULL::text[] AS labels
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE c.relkind IN ('r', 'p', 'f') AND NOT c.relispartition AND {USER_SCHEMAS} AND {relations}
  UNION ALL
  SELECT 'view', 1, n.nspname::text, NULL::text, c.relname::text,
         n.nspname::text || '.' || c.relname::text,
         CASE c.relkind WHEN 'm' THEN 'materialized view' END, NULL::text[]
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE c.relkind IN ('v', 'm') AND NOT c.relispartition AND {USER_SCHEMAS} AND {relations}
  UNION ALL
  SELECT 'type', 2, n.nspname::text, NULL::text, t.typname::text,
         n.nspname::text || '.' || t.typname::text,
         CASE t.typtype WHEN 'd' THEN 'domain' WHEN 'c' THEN 'composite' WHEN 'r' THEN 'range' END,
         CASE WHEN t.typtype = 'e' THEN ARRAY(
           SELECT e.enumlabel::text FROM pg_enum e WHERE e.enumtypid = t.oid
            ORDER BY e.enumsortorder LIMIT {labels}) END
    FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
   WHERE (t.typtype IN ('e', 'd', 'r')
          OR (t.typtype = 'c' AND (SELECT relkind FROM pg_class WHERE oid = t.typrelid) = 'c'))
     AND {USER_SCHEMAS} AND {types}
  UNION ALL
  SELECT 'function', 3, n.nspname::text, NULL::text, p.proname::text,
         n.nspname::text || '.' || p.proname::text,
         '(' || pg_get_function_identity_arguments(p.oid) || ')'
           || CASE WHEN p.prokind = 'p' THEN '' ELSE ' returns ' || pg_get_function_result(p.oid) END,
         NULL::text[]
    FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
   WHERE {USER_SCHEMAS} AND {USER_FUNCTIONS}
  UNION ALL
  SELECT 'sequence', 4, n.nspname::text, NULL::text, c.relname::text,
         n.nspname::text || '.' || c.relname::text, NULL::text, NULL::text[]
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE c.relkind = 'S' AND {USER_SCHEMAS} AND {relations}
  UNION ALL
  SELECT 'column', 5, n.nspname::text, c.relname::text, a.attname::text,
         n.nspname::text || '.' || c.relname::text || '.' || a.attname::text,
         format_type(a.atttypid, a.atttypmod), NULL::text[]
    FROM pg_attribute a
    JOIN pg_class c ON c.oid = a.attrelid
    JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND NOT c.relispartition
     AND a.attnum > 0 AND NOT a.attisdropped AND {USER_SCHEMAS} AND {relations}
  UNION ALL
  SELECT 'index', 6, n.nspname::text, c.relname::text, ic.relname::text,
         n.nspname::text || '.' || c.relname::text || '.' || ic.relname::text, NULL::text, NULL::text[]
    FROM pg_index i
    JOIN pg_class ic ON ic.oid = i.indexrelid
    JOIN pg_class c ON c.oid = i.indrelid
    JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE NOT ic.relispartition AND {USER_SCHEMAS} AND {relations}
  UNION ALL
  SELECT 'trigger', 7, n.nspname::text, c.relname::text, t.tgname::text,
         n.nspname::text || '.' || c.relname::text || '.' || t.tgname::text, NULL::text, NULL::text[]
    FROM pg_trigger t
    JOIN pg_class c ON c.oid = t.tgrelid
    JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE NOT t.tgisinternal AND t.tgparentid = 0 AND {USER_SCHEMAS} AND {relations}
),
matches AS (
  SELECT f.* FROM found f
   WHERE f.kind = ANY($2::text[])
     AND NOT EXISTS (SELECT FROM words w WHERE position(w.word IN lower(f.full_name)) = 0)
     AND EXISTS (SELECT FROM words w WHERE position(w.word IN lower(f.name)) > 0)
)
SELECT m.kind, m.schema, m.table_name, m.name, m.detail, m.labels, count(*) OVER () AS total
  FROM matches m
 ORDER BY CASE WHEN EXISTS (SELECT FROM words w WHERE w.word = lower(m.name)) THEN 0
               WHEN EXISTS (SELECT FROM words w WHERE starts_with(lower(m.name), w.word)) THEN 1
               ELSE 2 END,
          m.kind_rank, m.full_name COLLATE "C", m.detail COLLATE "C"
 LIMIT $3"#,
        labels = LABELS_SHOWN + 1,
    )
}
