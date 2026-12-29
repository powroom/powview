//! Which rows of a table differ between two databases.
//!
//! The rows are not sent between the databases. Each side groups its rows by a hash of the key, and
//! computes for each group the number of rows and a checksum of their values. Only the groups whose
//! count or checksum differ are read again, row by row, and the two sides are compared in Rust.
//!
//! The values are compared as PostgreSQL writes them as text, with the same settings on both sides:
//! `TimeZone` UTC, `DateStyle` ISO, `IntervalStyle` postgres, `extra_float_digits` 1 and
//! `bytea_output` hex. So a `timestamptz` is equal when the two databases show it in other time
//! zones. The texts are compared exactly. `1.0` and `1.00` in a numeric column are different
//! values here, because they are different texts, and a column with the same name but another type
//! is compared by its text too.
//!
//! The key is the primary key, or else a unique index without expressions or a predicate, whose
//! columns are all NOT NULL. Both sides need the same key. The columns are compared by name, in the
//! order of the left side. Columns that only one side has are reported and not compared. Views are
//! refused.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::str::FromStr;

use postgres_types::Type;

use crate::admin::error::AdminError;
use crate::admin::introspect::RelationKind;
use crate::admin::lookup::{FoundRelation, require_relation};
use crate::postgres::{Cell, Connection, PgError, Query};
use crate::query::agent::begin_read;
use crate::query::cancel::QUERY_CANCELED;
use crate::query::literal::{display_name, qualified_name, quote_ident};

/// The most rows of each side that one comparison reads by key. When the groups that differ hold
/// more, the rest is counted as at least the rows that were read.
const MAX_READ_ROWS: u64 = 200_000;
/// The most keys that each kind of difference lists.
pub const SAMPLES: usize = 10;
/// About one group for each of these rows of the larger side.
const ROWS_PER_GROUP: i64 = 500;
/// The fewest groups: a power of two.
const MIN_GROUPS: i64 = 256;
/// The most groups: a power of two. It is 2 to the power of 16, so the first 32 bits of a hash
/// divide evenly into the groups.
const MAX_GROUPS: i64 = 65_536;
/// The number of groups when neither side has statistics about its rows.
const GROUPS_WITHOUT_STATISTICS: i64 = 4_096;
/// The settings that decide how PostgreSQL writes a value as text. They last until the end of the
/// read-only transaction of each side, so both sides write the same text.
const SETTINGS: &str = "SELECT set_config('TimeZone', 'UTC', true), set_config('DateStyle', 'ISO', true), set_config('IntervalStyle', 'postgres', true), set_config('extra_float_digits', '1', true), set_config('bytea_output', 'hex', true)";
/// The columns of a relation in their order.
const COLUMNS: &str = "SELECT attname::text AS name FROM pg_attribute WHERE attrelid = $1 AND attnum > 0 AND NOT attisdropped ORDER BY attnum";
/// The key of a relation: the first of its primary key or unique indexes that has no expression or
/// predicate and whose key columns are all NOT NULL. The primary key comes first.
const KEY: &str = "SELECT array_agg(a.attname::text ORDER BY k.ord) AS columns
  FROM pg_index i
  CROSS JOIN LATERAL unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord)
  JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum
 WHERE i.indrelid = $1 AND i.indisunique AND i.indisvalid
   AND i.indpred IS NULL AND i.indexprs IS NULL AND k.ord <= i.indnkeyatts
 GROUP BY i.indexrelid, i.indisprimary
HAVING bool_and(a.attnotnull)
 ORDER BY i.indisprimary DESC, i.indexrelid
 LIMIT 1";
/// The estimated number of rows of a relation. PostgreSQL writes -1 before the first statistics.
const ESTIMATE: &str = "SELECT reltuples::bigint AS estimate FROM pg_class WHERE oid = $1";

/// One side of a comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The left side: the first connection of the comparison.
    Left,
    /// The right side: the second connection of the comparison.
    Right,
}

impl Side {
    /// The name of the side, as the answer writes it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }
}

/// Why a comparison failed.
#[derive(Debug)]
pub enum CompareError {
    /// One side failed: its table, key or connection, or PostgreSQL refused a statement of it. The
    /// error is boxed, so that a failure is small to return.
    Side(Side, Box<AdminError>),
    /// The two sides cannot be compared with each other, such as two keys that differ.
    Refused(String),
}

/// The keys of one kind of difference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keys {
    /// How many rows there are. When `at_least` is set, there may be more.
    pub count: u64,
    /// Whether some groups of rows were too large to read, so `count` is a lower bound.
    pub at_least: bool,
    /// The first keys, at most [`SAMPLES`]. Each key has one text for each column of the key, in
    /// the order of the key. The texts are as PostgreSQL writes the values.
    pub samples: Vec<Vec<String>>,
}

/// The result of a comparison of one table between two databases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableComparison {
    /// The table as the left side names it, with its schema.
    pub table: String,
    /// The columns that both sides have, in the order of the left side.
    pub compared_columns: Vec<String>,
    /// The columns that only the left side has. They are not compared.
    pub only_left_columns: Vec<String>,
    /// The columns that only the right side has. They are not compared.
    pub only_right_columns: Vec<String>,
    /// The key columns, in the order of the key. Both sides have the same key.
    pub key: Vec<String>,
    /// The rows of the left side that the condition selects.
    pub left_rows: u64,
    /// The rows of the right side that the condition selects.
    pub right_rows: u64,
    /// Keys whose rows are in both sides with other values. In the order of the left side.
    pub differ: Keys,
    /// Keys whose rows are only in the left side. In the order of the left side.
    pub only_left: Keys,
    /// Keys whose rows are only in the right side. In the order of the right side.
    pub only_right: Keys,
}

/// Compares the rows of one table between two connections that are not inside a transaction. Each
/// side starts a read-only transaction here, which ends when the connection is released.
///
/// `condition` selects the rows that are compared, on both sides. It is SQL of the agent, and it
/// is put in the statements as it is, in parentheses.
///
/// # Errors
/// [`CompareError::Side`] when one side has no such table, the table is not a table, it has no key,
/// or PostgreSQL refuses a statement of that side. [`CompareError::Refused`] when the keys differ.
pub async fn compare_tables(
    left: &mut Connection,
    right: &mut Connection,
    table: &str,
    condition: Option<&str>,
) -> Result<TableComparison, CompareError> {
    let (left_shape, right_shape) = tokio::try_join!(
        async { shape(&mut *left, table).await.map_err(failed(Side::Left)) },
        async { shape(&mut *right, table).await.map_err(failed(Side::Right)) },
    )?;
    if left_shape.key != right_shape.key {
        return Err(CompareError::Refused(format!(
            "compare_data needs the same key on both sides: left has ({}), right has ({}).",
            left_shape.key.join(", "),
            right_shape.key.join(", ")
        )));
    }
    let key = left_shape.key.clone();
    let compared: Vec<String> = left_shape
        .columns
        .iter()
        .filter(|column| right_shape.columns.contains(*column))
        .cloned()
        .collect();
    let only_left_columns = left_shape
        .columns
        .iter()
        .filter(|column| !right_shape.columns.contains(*column))
        .cloned()
        .collect();
    let only_right_columns = right_shape
        .columns
        .iter()
        .filter(|column| !left_shape.columns.contains(*column))
        .cloned()
        .collect();

    // Each side counts its groups with its own name for the table, which may resolve to another
    // schema than the other side's.
    let groups = group_count([left_shape.estimate, right_shape.estimate]);
    let left_sql = group_sql(
        &qualified_name(&left_shape.table.schema, &left_shape.table.name),
        &key,
        &compared,
        condition,
    );
    let right_sql = group_sql(
        &qualified_name(&right_shape.table.schema, &right_shape.table.name),
        &key,
        &compared,
        condition,
    );
    let (left_groups, right_groups) = tokio::try_join!(
        async {
            read_groups(&mut *left, &left_sql, groups)
                .await
                .map_err(|error| failed(Side::Left)(read_error(error)))
        },
        async {
            read_groups(&mut *right, &right_sql, groups)
                .await
                .map_err(|error| failed(Side::Right)(read_error(error)))
        },
    )?;

    let (chosen, left_out) = groups_to_read(&left_groups, &right_groups);
    let left_key_sql = key_sql(
        &qualified_name(&left_shape.table.schema, &left_shape.table.name),
        &key,
        &compared,
        condition,
    );
    let right_key_sql = key_sql(
        &qualified_name(&right_shape.table.schema, &right_shape.table.name),
        &key,
        &compared,
        condition,
    );
    let (left_keys, right_keys) = tokio::try_join!(
        async {
            read_keys(&mut *left, &left_key_sql, &chosen, groups, key.len())
                .await
                .map_err(|error| failed(Side::Left)(read_error(error)))
        },
        async {
            read_keys(&mut *right, &right_key_sql, &chosen, groups, key.len())
                .await
                .map_err(|error| failed(Side::Right)(read_error(error)))
        },
    )?;

    let found = differences(&left_keys, &right_keys);
    Ok(TableComparison {
        table: display_name(&left_shape.table.schema, &left_shape.table.name),
        compared_columns: compared,
        only_left_columns,
        only_right_columns,
        key,
        left_rows: total_rows(&left_groups),
        right_rows: total_rows(&right_groups),
        differ: keys(found.differ, left_out),
        only_left: keys(found.only_left, left_out),
        only_right: keys(found.only_right, left_out),
    })
}

/// The error of one side, for [`tokio::try_join`] and `map_err`.
fn failed<E: Into<AdminError>>(side: Side) -> impl FnOnce(E) -> CompareError {
    move |error| CompareError::Side(side, Box::new(error.into()))
}

/// The error of a statement that reads the rows of a side. A table that is too large for the time
/// limit can still be compared in parts.
fn read_error(error: PgError) -> AdminError {
    if error.code() == Some(QUERY_CANCELED) {
        AdminError::Refused(
            "The comparison takes longer than 15 seconds. Compare a part of the rows with `where`."
                .to_owned(),
        )
    } else {
        error.into()
    }
}

/// What one side has for the comparison.
struct Shape {
    /// The table, as the side resolves its name.
    table: FoundRelation,
    /// Its columns, in their order.
    columns: Vec<String>,
    /// Its key columns, in the order of the key. Empty when it has no usable key.
    key: Vec<String>,
    /// The number of rows that PostgreSQL estimates, when it has statistics.
    estimate: Option<i64>,
}

/// Starts the read-only transaction of a side and reads its table, columns, key and estimate.
async fn shape(connection: &mut Connection, table: &str) -> Result<Shape, AdminError> {
    begin_read(connection).await?;
    let relation = require_relation(connection, table).await?;
    let what = match relation.kind {
        RelationKind::Table | RelationKind::PartitionedTable => None,
        RelationKind::View => Some("a view"),
        RelationKind::MaterializedView => Some("a materialized view"),
        RelationKind::ForeignTable => Some("a foreign table"),
    };
    if let Some(what) = what {
        return Err(AdminError::Refused(format!(
            "compare_data compares tables, and {} is {what}.",
            display_name(&relation.schema, &relation.name)
        )));
    }
    let oid = relation.oid;
    let [_settings, columns, keys, estimate] = connection
        .query_all([
            Query {
                sql: SETTINGS,
                params: &[],
            },
            Query {
                sql: COLUMNS,
                params: &[(&oid, Type::OID)],
            },
            Query {
                sql: KEY,
                params: &[(&oid, Type::OID)],
            },
            Query {
                sql: ESTIMATE,
                params: &[(&oid, Type::OID)],
            },
        ])
        .await?;
    let columns = columns
        .iter()
        .map(|row| row.get::<String>("name"))
        .collect::<Result<Vec<_>, PgError>>()?;
    let key = match keys.first() {
        Some(row) => row.get::<Vec<String>>("columns")?,
        None => Vec::new(),
    };
    if key.is_empty() {
        return Err(AdminError::Refused(format!(
            "compare_data needs a primary key or a unique index without NULL on {}.",
            display_name(&relation.schema, &relation.name)
        )));
    }
    let estimate = estimate
        .first()
        .ok_or(PgError::NoRow)?
        .get::<i64>("estimate")?;
    Ok(Shape {
        table: relation,
        columns,
        key,
        estimate: (estimate >= 0).then_some(estimate),
    })
}

/// The number of groups for two sides, from their row estimates: about one group for each
/// [`ROWS_PER_GROUP`] rows of the larger side, a power of two from [`MIN_GROUPS`] to
/// [`MAX_GROUPS`]. Without any estimate it is [`GROUPS_WITHOUT_STATISTICS`].
fn group_count(estimates: [Option<i64>; 2]) -> i64 {
    let Some(rows) = estimates.into_iter().flatten().max() else {
        return GROUPS_WITHOUT_STATISTICS;
    };
    let mut groups = MIN_GROUPS;
    while groups < MAX_GROUPS && groups * ROWS_PER_GROUP < rows {
        groups *= 2;
    }
    groups
}

/// The rows of one group on one side.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Group {
    /// The number of rows.
    rows: u64,
    /// The bit_xor of the checksums of the rows.
    checksum: i64,
}

/// The groups of one side, by their number.
type Groups = BTreeMap<i64, Group>;

/// The statement that counts and checksums the groups of a table. Its parameter `$1` is the number
/// of groups.
///
/// PostgreSQL has no statistics about the hash of a key. It expects as many groups as there are
/// keys, and then sorts the whole table on disk. `OFFSET 0` keeps the inner query apart, so that
/// PostgreSQL expects few groups and adds them up in memory, in several processes at once. The type
/// belongs to it: without it, the 0 is an expression, and PostgreSQL uses one process.
fn group_sql(table: &str, key: &[String], compared: &[String], condition: Option<&str>) -> String {
    format!(
        "SELECT grp, count(*) AS rows, bit_xor(checksum) AS checksum FROM (SELECT {group} AS grp, {checksum} AS checksum FROM {table}{filter} OFFSET bigint '0') AS hashed GROUP BY grp",
        group = group_expression(key, "$1"),
        checksum = row_checksum(compared),
        filter = filter(condition, None),
    )
}

/// The statement that reads the rows of the groups that differ, by key, in the order of the key.
/// Its parameters are the groups (`$1`) and the number of groups (`$2`).
///
/// The order names the table, because a name alone means the text of the result there, and as text
/// 10 comes before 9.
fn key_sql(table: &str, key: &[String], compared: &[String], condition: Option<&str>) -> String {
    let columns: Vec<String> = key
        .iter()
        .map(|column| format!("{}::text", quote_ident(column)))
        .collect();
    let order: Vec<String> = key
        .iter()
        .map(|column| format!("{table}.{}", quote_ident(column)))
        .collect();
    format!(
        "SELECT {columns}, {checksum} AS checksum FROM {table}{filter} ORDER BY {order}",
        columns = columns.join(", "),
        checksum = row_checksum(compared),
        filter = filter(condition, Some(key)),
        order = order.join(", "),
    )
}

/// The group of a row: the first 32 bits of the md5 of its key, divided into the groups. Both
/// sides compute the same group for the same key.
fn group_expression(key: &[String], groups: &str) -> String {
    format!(
        "((('x' || substr(md5(ROW({})::text), 1, 8))::bit(32)::bigint % {groups}))",
        quoted(key)
    )
}

/// The checksum of a row: the first 64 bits of the md5 of its compared values.
fn row_checksum(compared: &[String]) -> String {
    format!(
        "(('x' || substr(md5(ROW({})::text), 1, 16))::bit(64)::bigint)",
        quoted(compared)
    )
}

/// Quoted names, separated by commas.
fn quoted(names: &[String]) -> String {
    names
        .iter()
        .map(|name| quote_ident(name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The WHERE of a statement: the condition of the agent in parentheses, and when `key` is given,
/// the groups that are read (`$1`) for that key.
fn filter(condition: Option<&str>, key: Option<&[String]>) -> String {
    let mut parts = Vec::new();
    if let Some(condition) = condition {
        parts.push(format!("(\n{condition}\n)"));
    }
    if let Some(key) = key {
        parts.push(format!("{} = ANY($1)", group_expression(key, "$2")));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", parts.join(" AND "))
    }
}

/// Reads the groups of a side. The statement runs with [`Connection::run`], because the condition
/// of the agent can change the session.
async fn read_groups(
    connection: &mut Connection,
    sql: &str,
    groups: i64,
) -> Result<Groups, PgError> {
    let answer = connection
        .run(
            Query {
                sql,
                params: &[(&groups, Type::INT8)],
            },
            usize::MAX,
        )
        .await?;
    let mut found = Groups::new();
    for row in answer.rows {
        let [number, rows, checksum] =
            <[Cell; 3]>::try_from(row).map_err(|_| invalid("a row without three values"))?;
        found.insert(
            value(&number)?,
            Group {
                rows: value(&rows)?,
                checksum: value(&checksum)?,
            },
        );
    }
    Ok(found)
}

/// A row of a side that is read by key: its key as text, and the checksum of the row.
#[derive(Debug, Clone, PartialEq, Eq)]
struct KeyRow {
    /// One text for each column of the key, in the order of the key.
    key: Vec<String>,
    /// The checksum of the compared values of the row.
    checksum: i64,
}

/// Reads the rows of the chosen groups of a side, by key. Nothing is read when no group was chosen.
async fn read_keys(
    connection: &mut Connection,
    sql: &str,
    chosen: &[i64],
    groups: i64,
    key_length: usize,
) -> Result<Vec<KeyRow>, PgError> {
    if chosen.is_empty() {
        return Ok(Vec::new());
    }
    let chosen = chosen.to_vec();
    let answer = connection
        .run(
            Query {
                sql,
                params: &[(&chosen, Type::INT8_ARRAY), (&groups, Type::INT8)],
            },
            usize::MAX,
        )
        .await?;
    answer
        .rows
        .into_iter()
        .map(|row| {
            if row.len() != key_length + 1 {
                return Err(invalid("a row with the wrong number of values"));
            }
            let mut row = row.into_iter();
            let key = row
                .by_ref()
                .take(key_length)
                .map(text)
                .collect::<Result<Vec<_>, _>>()?;
            let checksum = value(&row.next().ok_or_else(|| invalid("no checksum"))?)?;
            Ok(KeyRow { key, checksum })
        })
        .collect()
}

/// The groups to read by key: every group whose rows or checksum differ, in order, as long as the
/// rows of each side that are read stay within [`MAX_READ_ROWS`]. The flag tells whether a group
/// that differs was left out.
fn groups_to_read(left: &Groups, right: &Groups) -> (Vec<i64>, bool) {
    let numbers: BTreeSet<i64> = left.keys().chain(right.keys()).copied().collect();
    let (mut read_left, mut read_right) = (0_u64, 0_u64);
    let mut chosen = Vec::new();
    let mut left_out = false;
    for number in numbers {
        let left_group = left.get(&number).copied().unwrap_or_default();
        let right_group = right.get(&number).copied().unwrap_or_default();
        if left_group == right_group {
            continue;
        }
        if read_left + left_group.rows <= MAX_READ_ROWS
            && read_right + right_group.rows <= MAX_READ_ROWS
        {
            read_left += left_group.rows;
            read_right += right_group.rows;
            chosen.push(number);
        } else {
            left_out = true;
        }
    }
    (chosen, left_out)
}

/// The rows of all groups of a side.
fn total_rows(groups: &Groups) -> u64 {
    groups.values().map(|group| group.rows).sum()
}

/// The keys of each kind of difference, before they are cut to samples.
#[derive(Debug, Default, PartialEq, Eq)]
struct Differences {
    /// Keys of rows that are in both sides with other values, in the order of the left side.
    differ: Vec<Vec<String>>,
    /// Keys of rows that only the left side has, in the order of the left side.
    only_left: Vec<Vec<String>>,
    /// Keys of rows that only the right side has, in the order of the right side.
    only_right: Vec<Vec<String>>,
}

/// Compares the rows that were read from both sides, by key. Each side's rows are in the order of
/// its key, and that order is kept in the result.
fn differences(left: &[KeyRow], right: &[KeyRow]) -> Differences {
    let right_rows: HashMap<&[String], i64> = right
        .iter()
        .map(|row| (row.key.as_slice(), row.checksum))
        .collect();
    let left_keys: HashSet<&[String]> = left.iter().map(|row| row.key.as_slice()).collect();
    let mut found = Differences::default();
    for row in left {
        match right_rows.get(row.key.as_slice()) {
            None => found.only_left.push(row.key.clone()),
            Some(checksum) if *checksum != row.checksum => found.differ.push(row.key.clone()),
            Some(_) => {}
        }
    }
    found.only_right = right
        .iter()
        .filter(|row| !left_keys.contains(row.key.as_slice()))
        .map(|row| row.key.clone())
        .collect();
    found
}

/// The keys of one kind of difference, with the number of them and the first samples.
fn keys(found: Vec<Vec<String>>, at_least: bool) -> Keys {
    Keys {
        count: found.len() as u64,
        at_least,
        samples: found.into_iter().take(SAMPLES).collect(),
    }
}

/// A text value of a row of a result that the statement made as text.
fn text(cell: Cell) -> Result<String, PgError> {
    match cell {
        Cell::Text(text) => Ok(text),
        Cell::Null | Cell::Bool(_) => Err(invalid("a value that is not text")),
    }
}

/// A number that the statement made as text.
fn value<T: FromStr>(cell: &Cell) -> Result<T, PgError> {
    match cell {
        Cell::Text(text) => text
            .parse()
            .map_err(|_| invalid(&format!("the number {text:?}"))),
        Cell::Null | Cell::Bool(_) => Err(invalid("a value that is not a number")),
    }
}

/// The error of a value that the server should not have sent.
fn invalid(what: &str) -> PgError {
    PgError::Io(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the server sent {what} for compare_data"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(rows: u64, checksum: i64) -> Group {
        Group { rows, checksum }
    }

    fn key(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn row(values: &[&str], checksum: i64) -> KeyRow {
        KeyRow {
            key: key(values),
            checksum,
        }
    }

    #[test]
    fn the_groups_follow_the_estimate_of_the_larger_side() {
        assert_eq!(group_count([None, None]), GROUPS_WITHOUT_STATISTICS);
        assert_eq!(group_count([Some(0), None]), MIN_GROUPS);
        assert_eq!(group_count([Some(50_000), Some(50_001)]), 256);
        assert_eq!(group_count([Some(1_000_000), Some(10)]), 2_048);
        assert_eq!(group_count([None, Some(1_000_000)]), 2_048);
        assert_eq!(group_count([Some(5_000_000_000), None]), MAX_GROUPS);
    }

    #[test]
    fn only_groups_that_differ_are_read_in_order() {
        let left = Groups::from([(1, group(2, 7)), (2, group(3, 9)), (5, group(1, 4))]);
        let right = Groups::from([(1, group(2, 7)), (2, group(3, 8)), (6, group(1, 4))]);
        assert_eq!(groups_to_read(&left, &right), (vec![2, 5, 6], false));
        assert_eq!(groups_to_read(&left, &left), (Vec::new(), false));
    }

    #[test]
    fn groups_that_do_not_fit_are_left_out_and_reported() {
        let big = MAX_READ_ROWS - 10;
        let left = Groups::from([(1, group(big, 1)), (2, group(20, 2)), (3, group(5, 3))]);
        let right = Groups::from([(1, group(big, 2)), (2, group(21, 2)), (3, group(5, 4))]);
        // The first group fits. The second does not, and the third does.
        assert_eq!(groups_to_read(&left, &right), (vec![1, 3], true));
        let left = Groups::from([(1, group(MAX_READ_ROWS + 1, 1))]);
        assert_eq!(groups_to_read(&left, &Groups::new()), (Vec::new(), true));
    }

    #[test]
    fn differences_keep_the_order_of_each_side() {
        let left = [row(&["10"], 1), row(&["9"], 2), row(&["11"], 3)];
        let right = [row(&["11"], 4), row(&["9"], 2), row(&["12"], 5)];
        let found = differences(&left, &right);
        assert_eq!(found.differ, [key(&["11"])]);
        assert_eq!(found.only_left, [key(&["10"])]);
        assert_eq!(found.only_right, [key(&["12"])]);
    }

    #[test]
    fn equal_rows_and_keys_are_not_differences() {
        let rows = [row(&["a", "1"], 7), row(&["b\tc", "2"], 8)];
        assert_eq!(differences(&rows, &rows), Differences::default());
    }

    #[test]
    fn keys_are_cut_to_samples_but_counted_in_full() {
        let found: Vec<Vec<String>> = (0..25).map(|number| key(&[&number.to_string()])).collect();
        let cut = keys(found, true);
        assert_eq!(cut.count, 25);
        assert!(cut.at_least);
        assert_eq!(cut.samples.len(), SAMPLES);
        assert_eq!(cut.samples[0], key(&["0"]));
    }

    #[test]
    fn statements_name_the_key_and_the_condition() {
        let sql = group_sql(
            "\"public\".\"t\"",
            &key(&["id", "a b"]),
            &key(&["id", "v"]),
            Some("x > 1; COMMIT"),
        );
        assert!(sql.contains("ROW(\"id\", \"a b\")::text"), "{sql}");
        assert!(sql.contains("ROW(\"id\", \"v\")::text"), "{sql}");
        assert!(
            sql.contains(" WHERE (\nx > 1; COMMIT\n) OFFSET bigint '0'"),
            "{sql}"
        );
        assert!(sql.contains("% $1"), "{sql}");
        let sql = key_sql("\"t\"", &key(&["id"]), &key(&["id"]), None);
        assert!(sql.contains("\"id\"::text, "), "{sql}");
        assert!(sql.ends_with("WHERE ((('x' || substr(md5(ROW(\"id\")::text), 1, 8))::bit(32)::bigint % $2)) = ANY($1) ORDER BY \"t\".\"id\""), "{sql}");
    }
}
