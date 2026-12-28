//! Which rows of a relation are read, and in which order.
//!
//! A table page, its count, its export and the staged edits share these types and this SQL. A value
//! is written as a SQL literal with [`quote_literal`], so a statement that the page shows reads like
//! SQL and can be copied. A `where` text is SQL that the user typed, and it goes in unchanged.
//! Identifiers are quoted with [`quote_ident`].

use std::fmt;

use postgres_types::Type;
use serde::{Deserialize, Serialize};

use crate::admin::introspect::{HEAP_ONLY, RelationKind, RowIdentity};
use crate::postgres::{Connection, Letter, PgError};
use crate::query::literal::{escape_like, qualified_name, quote_ident, quote_literal};

/// A filter operator. The client's `FILTER_OPERATORS` in `src/lib/types.ts` must match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterOperator {
    /// Equal.
    Eq,
    /// Not equal, null-safe (`IS DISTINCT FROM`).
    Neq,
    /// Greater than.
    Gt,
    /// Greater than or equal.
    Gte,
    /// Less than.
    Lt,
    /// Less than or equal.
    Lte,
    /// Case-insensitive contains, on the text form of the column.
    Contains,
    /// Case-insensitive does-not-contain, on the text form of the column.
    NotContains,
    /// Case-insensitive prefix, on the text form of the column.
    StartsWith,
    /// Case-insensitive suffix, on the text form of the column.
    EndsWith,
    /// One of a comma-separated list.
    In,
    /// SQL NULL.
    IsNull,
    /// Not SQL NULL.
    NotNull,
}

/// One filter condition, the client's `Filter` in `src/lib/types.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    /// Column to filter on.
    pub column: String,
    /// Comparison to apply.
    pub op: FilterOperator,
    /// Filter value; a missing value is the empty string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

/// A sort direction, the client's `Sort.direction` in `src/lib/types.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortDirection {
    /// Ascending, nulls first.
    Asc,
    /// Descending, nulls last.
    Desc,
}

/// One sort column, the client's `Sort` in `src/lib/types.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sort {
    /// Column to sort on.
    pub column: String,
    /// Direction; see [`SortDirection`] for null placement.
    pub direction: SortDirection,
}

/// Which rows of a relation to show. All conditions apply together.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct RowFilter {
    /// Filters, combined with `AND`.
    pub filters: Vec<Filter>,
    /// A condition in SQL that the user typed, inserted verbatim inside parentheses. A text that is
    /// blank after trimming is no condition.
    #[serde(rename = "where", default)]
    pub where_clause: Option<String>,
    /// A text to look for in every column. A text that is blank after trimming is no condition.
    #[serde(default)]
    pub search: Option<String>,
}

/// Which rows of a relation to show, and in which order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct TableView {
    /// The conditions.
    #[serde(flatten)]
    pub rows: RowFilter,
    /// Sort columns. Empty means the default order: the primary key, or for a page of an ordinary
    /// table without one its row addresses. See [`ViewPurpose`].
    pub sort: Vec<Sort>,
}

/// The system columns that address one row version, with the type that each one is compared as.
/// A page of a table without a primary key selects them last, in this order. An edit compares each
/// one with its type.
pub const ROW_ADDRESS: [(&str, &str); 3] = [("tableoid", "oid"), ("ctid", "tid"), ("xmin", "xid")];

/// The order of a table without a primary key: the table and the place of a row. Within one snapshot a
/// place holds at most one visible row, so `xmin` is not needed to complete the order.
const ORDER_BY_ADDRESS: [&str; 2] = ["tableoid", "ctid"];

/// What a statement of a table view is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewPurpose {
    /// A page of the grid, cut out with `LIMIT` and `OFFSET`. Its rows are in a complete order where
    /// the relation has one: the primary key, or the row addresses of a table without a key, which
    /// the page then selects for the edits. A view, a foreign table and a partitioned table without
    /// a key have neither, so a row can show up on two pages when PostgreSQL reads them in another
    /// order the next time.
    Page,
    /// A whole export. Every row is read once. Without a sort, a table without a primary key is
    /// not ordered, and no row addresses are selected.
    Export,
}

/// What a relation is made of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationShape {
    /// The kind of the relation, from `pg_class.relkind`.
    pub kind: RelationKind,
    /// The columns in attribute order.
    pub columns: Vec<String>,
    /// The columns of the primary key in key order. Empty without a primary key.
    pub primary_key: Vec<String>,
    /// The row estimate of the planner, or `None` for a relation that was never analyzed.
    pub estimated_rows: Option<i64>,
    /// Whether a statement may read `ctid` and `xmin`: the relation has no primary key, and all its
    /// rows, also those of its partitions and child tables, are stored in `heap`. With a primary
    /// key nothing reads them, so it is `false`.
    pub heap_only: bool,
}

impl RelationShape {
    /// Whether rows are edited by their [`ROW_ADDRESS`]: an ordinary table without a primary key.
    pub fn has_row_addresses(&self) -> bool {
        RowIdentity::of(self.kind, &self.primary_key, self.heap_only) == RowIdentity::Address
    }

    /// Checks that the relation has the column.
    ///
    /// # Errors
    /// [`ViewError::UnknownColumn`] when it does not.
    pub fn check_column(&self, name: &str) -> Result<(), ViewError> {
        if self.columns.iter().any(|column| column == name) {
            Ok(())
        } else {
            Err(ViewError::UnknownColumn(name.to_owned()))
        }
    }
}

/// Why the rows of a relation cannot be read.
#[derive(Debug)]
pub enum ViewError {
    /// There is no such table, partitioned table, view, materialized view or foreign table.
    NotFound {
        /// The schema that was asked for.
        schema: String,
        /// The relation that was asked for.
        table: String,
    },
    /// A filter or a sort names a column that the relation does not have.
    UnknownColumn(String),
    /// The page is 0, or the rows before it are more than PostgreSQL can skip: an `OFFSET` is a
    /// bigint.
    PageOutOfRange,
    /// PostgreSQL refused the statement, or the connection failed.
    Postgres(PgError),
}

impl fmt::Display for ViewError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { schema, table } => {
                write!(formatter, "Relation {schema}.{table} does not exist")
            }
            Self::UnknownColumn(column) => write!(formatter, "Unknown column \"{column}\""),
            Self::PageOutOfRange => formatter.write_str("The page is out of range."),
            Self::Postgres(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for ViewError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Postgres(error) => Some(error),
            Self::NotFound { .. } | Self::UnknownColumn(_) | Self::PageOutOfRange => None,
        }
    }
}

impl From<PgError> for ViewError {
    fn from(error: PgError) -> Self {
        Self::Postgres(error)
    }
}

/// The query for the catalog row of a relation. The relation kinds are the ones a table page can
/// show.
///
/// `in_heap` is about the relation itself. [`HEAP_ONLY`] also looks at the tables below it, which
/// would make this query take half as long again. [`relation_shape`] asks for it only when there
/// can be such tables and no primary key.
const SHAPE_SQL: &str = "SELECT c.oid, c.relkind AS kind,
       ARRAY(SELECT a.attname::text FROM pg_catalog.pg_attribute a
              WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
              ORDER BY a.attnum) AS columns,
       ARRAY(SELECT a.attname::text FROM pg_catalog.pg_constraint con
              CROSS JOIN LATERAL unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord)
              JOIN pg_catalog.pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum
             WHERE con.conrelid = c.oid AND con.contype = 'p'
             ORDER BY k.ord) AS primary_key,
       CASE WHEN c.reltuples >= 0 THEN c.reltuples::bigint END AS estimated_rows,
       c.relhassubclass AS has_children,
       EXISTS (SELECT FROM pg_catalog.pg_am am
                WHERE am.oid = c.relam AND am.amname = 'heap') AS in_heap
  FROM pg_catalog.pg_class c
  JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
 WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('r', 'p', 'v', 'm', 'f')";

/// Reads the shape of a relation.
///
/// # Errors
/// [`ViewError::NotFound`] when the relation does not exist, and [`ViewError::Postgres`] when the
/// catalog query fails.
pub async fn relation_shape(
    connection: &mut Connection,
    schema: &str,
    table: &str,
) -> Result<RelationShape, ViewError> {
    let not_found = || ViewError::NotFound {
        schema: schema.to_owned(),
        table: table.to_owned(),
    };
    let rows = connection
        .query(SHAPE_SQL, &[(&schema, Type::TEXT), (&table, Type::TEXT)])
        .await?;
    let row = rows.first().ok_or_else(not_found)?;
    let primary_key: Vec<String> = row.get("primary_key")?;
    let heap_only = if !primary_key.is_empty() {
        false
    } else if row.get("has_children")? {
        let oid: u32 = row.get("oid")?;
        let sql =
            format!("SELECT {HEAP_ONLY} AS heap_only FROM pg_catalog.pg_class c WHERE c.oid = $1");
        let rows = connection.query(&sql, &[(&oid, Type::OID)]).await?;
        rows.first().ok_or_else(not_found)?.get("heap_only")?
    } else {
        row.get("in_heap")?
    };
    Ok(RelationShape {
        kind: row.get::<Letter<RelationKind>>("kind")?.0,
        columns: row.get("columns")?,
        primary_key,
        estimated_rows: row.get("estimated_rows")?,
        heap_only,
    })
}

/// One filter as a condition. Every value is a literal from [`quote_literal`].
fn filter_condition(filter: &Filter) -> String {
    let column = quote_ident(&filter.column);
    let value = filter.value.as_deref().unwrap_or("");
    match filter.op {
        FilterOperator::Eq => format!("{column} = {}", quote_literal(value)),
        FilterOperator::Neq => format!("{column} IS DISTINCT FROM {}", quote_literal(value)),
        FilterOperator::Gt => format!("{column} > {}", quote_literal(value)),
        FilterOperator::Gte => format!("{column} >= {}", quote_literal(value)),
        FilterOperator::Lt => format!("{column} < {}", quote_literal(value)),
        FilterOperator::Lte => format!("{column} <= {}", quote_literal(value)),
        FilterOperator::Contains => {
            let pattern = format!("%{}%", escape_like(value));
            format!("{column}::text ILIKE {}", quote_literal(&pattern))
        }
        FilterOperator::NotContains => {
            let pattern = format!("%{}%", escape_like(value));
            format!("{column}::text NOT ILIKE {}", quote_literal(&pattern))
        }
        FilterOperator::StartsWith => {
            let pattern = format!("{}%", escape_like(value));
            format!("{column}::text ILIKE {}", quote_literal(&pattern))
        }
        FilterOperator::EndsWith => {
            let pattern = format!("%{}", escape_like(value));
            format!("{column}::text ILIKE {}", quote_literal(&pattern))
        }
        FilterOperator::In => {
            let list: Vec<String> = value
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(quote_literal)
                .collect();
            if list.is_empty() {
                "false".to_owned()
            } else {
                format!("{column}::text IN ({})", list.join(", "))
            }
        }
        FilterOperator::IsNull => format!("{column} IS NULL"),
        FilterOperator::NotNull => format!("{column} IS NOT NULL"),
    }
}

/// The `WHERE` clause of a view: `" WHERE ..."`, or an empty text when no condition applies.
///
/// The filters, the raw condition and the search are combined with `AND`. The search matches
/// every column of the relation. An `in` filter with no items matches nothing.
///
/// # Errors
/// [`ViewError::UnknownColumn`] when a filter names a column that the relation does not have.
pub fn where_clause(shape: &RelationShape, rows: &RowFilter) -> Result<String, ViewError> {
    let mut parts = Vec::new();
    for filter in &rows.filters {
        shape.check_column(&filter.column)?;
        parts.push(filter_condition(filter));
    }

    if let Some(fragment) = rows.where_clause.as_deref() {
        let fragment = fragment.trim();
        if !fragment.is_empty() {
            parts.push(format!("({fragment})"));
        }
    }

    if let Some(search) = rows.search.as_deref().map(str::trim)
        && !search.is_empty()
        && !shape.columns.is_empty()
    {
        let literal = quote_literal(&format!("%{}%", escape_like(search)));
        let matches: Vec<String> = shape
            .columns
            .iter()
            .map(|column| format!("{}::text ILIKE {literal}", quote_ident(column)))
            .collect();
        parts.push(format!("({})", matches.join(" OR ")));
    }

    Ok(if parts.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", parts.join(" AND "))
    })
}

/// One sort column as an `ORDER BY` term.
fn sort_term(sort: &Sort) -> String {
    let direction = match sort.direction {
        SortDirection::Desc => "DESC NULLS LAST",
        SortDirection::Asc => "ASC NULLS FIRST",
    };
    format!("{} {direction}", quote_ident(&sort.column))
}

/// The `ORDER BY` clause of a view, or an empty text when the statement is not ordered.
///
/// An explicit sort comes first. Rows with equal sort values have no fixed order in PostgreSQL,
/// so the sort is completed with the columns that make the order complete:
///
/// - a table or partitioned table with a primary key: the key columns that the sort does not name,
///   in key order;
/// - an ordinary table or partitioned table without one: `tableoid, ctid`, when all rows are stored
///   in `heap`. `ctid` alone is not enough, because each partition or child table has its own places;
/// - anything else: nothing, because pow/view knows no key of a view or a foreign table.
///
/// The added columns are plain ascending, because a key is never null.
///
/// Without a sort, a table or partitioned table with a primary key is ordered by that key. A page
/// of an ordinary table without one is ordered by `tableoid, ctid`. A partitioned table without a
/// key stays without an order: ordering it would read every partition to show the first page. An
/// export of such a table is not ordered either, because it reads every row once. A view, a
/// materialized view and a foreign table are not ordered by default.
fn order_by(sort: &[Sort], shape: &RelationShape, purpose: ViewPurpose) -> String {
    let ordered = matches!(
        shape.kind,
        RelationKind::Table | RelationKind::PartitionedTable
    );
    let mut terms: Vec<String> = sort.iter().map(sort_term).collect();
    if !terms.is_empty() {
        if ordered && !shape.primary_key.is_empty() {
            let named: Vec<&str> = sort.iter().map(|sort| sort.column.as_str()).collect();
            terms.extend(
                shape
                    .primary_key
                    .iter()
                    .filter(|column| !named.contains(&column.as_str()))
                    .map(|column| quote_ident(column)),
            );
        } else if ordered && shape.heap_only {
            terms.extend(ORDER_BY_ADDRESS.map(str::to_owned));
        }
    } else if ordered && !shape.primary_key.is_empty() {
        terms = shape
            .primary_key
            .iter()
            .map(|column| quote_ident(column))
            .collect();
    } else if shape.has_row_addresses() && purpose == ViewPurpose::Page {
        terms = ORDER_BY_ADDRESS.map(str::to_owned).to_vec();
    }
    if terms.is_empty() {
        String::new()
    } else {
        format!(" ORDER BY {}", terms.join(", "))
    }
}

/// The `SELECT` of a table view: the rows of the relation with the filters, search and sort.
///
/// A page of a table without a primary key also selects its [`ROW_ADDRESS`] as the last three
/// columns. An export selects the columns only.
///
/// # Errors
/// [`ViewError::UnknownColumn`] when a filter or a sort names a column that the relation does not
/// have.
pub fn view_query(
    schema: &str,
    table: &str,
    shape: &RelationShape,
    view: &TableView,
    purpose: ViewPurpose,
) -> Result<String, ViewError> {
    for sort in &view.sort {
        shape.check_column(&sort.column)?;
    }
    let condition = where_clause(shape, &view.rows)?;
    let select = if purpose == ViewPurpose::Page && shape.has_row_addresses() {
        let addresses = ROW_ADDRESS.map(|(name, _)| name).join(", ");
        format!("*, {addresses}")
    } else {
        "*".to_owned()
    };
    Ok(format!(
        "SELECT {select} FROM {}{condition}{}",
        qualified_name(schema, table),
        order_by(&view.sort, shape, purpose)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn orders() -> RelationShape {
        RelationShape {
            kind: RelationKind::Table,
            columns: ["id", "status", "name", "created", "total"]
                .map(str::to_owned)
                .to_vec(),
            primary_key: vec!["id".to_owned()],
            estimated_rows: Some(10),
            heap_only: false,
        }
    }

    fn no_view() -> TableView {
        TableView::default()
    }

    fn filtered(filter: Filter) -> TableView {
        TableView {
            rows: RowFilter {
                filters: vec![filter],
                ..RowFilter::default()
            },
            ..no_view()
        }
    }

    fn filter(column: &str, op: FilterOperator, value: Option<&str>) -> Filter {
        Filter {
            column: column.to_owned(),
            op,
            value: value.map(str::to_owned),
        }
    }

    fn text_of(view: &TableView) -> String {
        view_query("public", "orders", &orders(), view, ViewPurpose::Page).expect("built")
    }

    #[test]
    fn no_view_uses_the_primary_key_order() {
        assert_eq!(
            text_of(&no_view()),
            "SELECT * FROM \"public\".\"orders\" ORDER BY \"id\""
        );
    }

    #[test]
    fn filters_use_sql_literals_and_null_safe_comparisons() {
        let view = TableView {
            rows: RowFilter {
                filters: vec![
                    filter("status", FilterOperator::Eq, Some("paid")),
                    filter("name", FilterOperator::Neq, Some("Ada")),
                    filter("total", FilterOperator::IsNull, None),
                ],
                ..RowFilter::default()
            },
            ..no_view()
        };
        assert_eq!(
            text_of(&view),
            "SELECT * FROM \"public\".\"orders\" WHERE \"status\" = 'paid' AND \"name\" IS DISTINCT FROM 'Ada' AND \"total\" IS NULL ORDER BY \"id\""
        );
    }

    #[test]
    fn a_value_is_a_literal_that_cannot_end_early() {
        let text = text_of(&filtered(filter(
            "name",
            FilterOperator::Eq,
            Some("it's a $pv$ b"),
        )));
        assert!(text.contains("\"name\" = 'it''s a $pv$ b'"), "{text}");
    }

    #[test]
    fn backslashes_use_the_escape_string_form() {
        let text = text_of(&filtered(filter(
            "name",
            FilterOperator::Eq,
            Some("back\\slash"),
        )));
        assert!(text.contains("\"name\" = E'back\\\\slash'"), "{text}");
    }

    #[test]
    fn every_comparison_operator_is_emitted() {
        let operators = [
            (FilterOperator::Gt, ">"),
            (FilterOperator::Gte, ">="),
            (FilterOperator::Lt, "<"),
            (FilterOperator::Lte, "<="),
        ];
        for (op, sql) in operators {
            let text = text_of(&filtered(filter("total", op, Some("10"))));
            assert!(text.contains(&format!("\"total\" {sql} '10'")), "{text}");
        }
        let text = text_of(&filtered(filter("total", FilterOperator::NotNull, None)));
        assert!(text.contains("\"total\" IS NOT NULL"), "{text}");
    }

    #[test]
    fn contains_escapes_like_wildcards_in_the_value() {
        let text = text_of(&filtered(filter(
            "name",
            FilterOperator::Contains,
            Some("50%_off\\x"),
        )));
        assert!(
            text.contains("\"name\"::text ILIKE E'%50\\\\%\\\\_off\\\\\\\\x%'"),
            "{text}"
        );
    }

    #[test]
    fn not_contains_and_the_prefix_and_suffix_operators_place_wildcards() {
        let view = TableView {
            rows: RowFilter {
                filters: vec![
                    filter("name", FilterOperator::NotContains, Some("Ad")),
                    filter("name", FilterOperator::StartsWith, Some("Ad")),
                    filter("name", FilterOperator::EndsWith, Some("a")),
                ],
                ..RowFilter::default()
            },
            ..no_view()
        };
        let text = text_of(&view);
        assert!(text.contains("\"name\"::text NOT ILIKE '%Ad%'"), "{text}");
        assert!(text.contains("\"name\"::text ILIKE 'Ad%'"), "{text}");
        assert!(text.contains("\"name\"::text ILIKE '%a'"), "{text}");
    }

    #[test]
    fn in_splits_on_commas_trims_and_drops_empties() {
        let text = text_of(&filtered(filter(
            "status",
            FilterOperator::In,
            Some(" paid, shipped,, "),
        )));
        assert!(
            text.contains("\"status\"::text IN ('paid', 'shipped')"),
            "{text}"
        );
    }

    #[test]
    fn an_empty_in_list_matches_nothing() {
        let text = text_of(&filtered(filter("status", FilterOperator::In, Some(" , "))));
        assert!(text.contains("WHERE false"), "{text}");
        assert!(!text.contains("IN ("), "{text}");
    }

    #[test]
    fn a_raw_where_fragment_is_trimmed_and_parenthesised() {
        let view = TableView {
            rows: RowFilter {
                filters: vec![filter("status", FilterOperator::Eq, Some("paid"))],
                where_clause: Some("  total > 10 OR total IS NULL \u{00A0}".to_owned()),
                search: None,
            },
            ..no_view()
        };
        assert!(
            text_of(&view).contains("WHERE \"status\" = 'paid' AND (total > 10 OR total IS NULL)"),
            "{}",
            text_of(&view)
        );
    }

    #[test]
    fn a_whitespace_only_where_fragment_is_dropped() {
        for fragment in ["", "   ", "\u{3000}\u{3000}"] {
            let view = TableView {
                rows: RowFilter {
                    where_clause: Some(fragment.to_owned()),
                    ..RowFilter::default()
                },
                ..no_view()
            };
            assert_eq!(
                text_of(&view),
                "SELECT * FROM \"public\".\"orders\" ORDER BY \"id\""
            );
        }
    }

    #[test]
    fn search_matches_every_column_with_one_escaped_pattern() {
        let view = TableView {
            rows: RowFilter {
                search: Some(" ada ".to_owned()),
                ..RowFilter::default()
            },
            ..no_view()
        };
        assert!(
            text_of(&view).contains(
                "(\"id\"::text ILIKE '%ada%' OR \"status\"::text ILIKE '%ada%' OR \"name\"::text ILIKE '%ada%' OR \"created\"::text ILIKE '%ada%' OR \"total\"::text ILIKE '%ada%')"
            ),
            "{}",
            text_of(&view)
        );
    }

    #[test]
    fn search_escapes_wildcards_and_ignores_unicode_whitespace() {
        let view = TableView {
            rows: RowFilter {
                search: Some("\u{3000}50%_\u{3000}".to_owned()),
                ..RowFilter::default()
            },
            ..no_view()
        };
        assert!(
            text_of(&view).contains("E'%50\\\\%\\\\_%'"),
            "{}",
            text_of(&view)
        );
    }

    #[test]
    fn an_explicit_sort_replaces_the_primary_key_order() {
        let view = TableView {
            sort: vec![
                Sort {
                    column: "created".to_owned(),
                    direction: SortDirection::Desc,
                },
                Sort {
                    column: "id".to_owned(),
                    direction: SortDirection::Asc,
                },
            ],
            ..no_view()
        };
        assert_eq!(
            text_of(&view),
            "SELECT * FROM \"public\".\"orders\" ORDER BY \"created\" DESC NULLS LAST, \"id\" ASC NULLS FIRST"
        );
    }

    fn heap() -> RelationShape {
        RelationShape {
            primary_key: Vec::new(),
            heap_only: true,
            ..orders()
        }
    }

    fn partitioned_without_key() -> RelationShape {
        RelationShape {
            kind: RelationKind::PartitionedTable,
            primary_key: Vec::new(),
            heap_only: true,
            ..orders()
        }
    }

    fn sorted_by(column: &str, direction: SortDirection) -> TableView {
        TableView {
            sort: vec![Sort {
                column: column.to_owned(),
                direction,
            }],
            ..no_view()
        }
    }

    #[test]
    fn a_page_of_a_table_without_a_primary_key_selects_and_orders_by_its_addresses() {
        assert!(heap().has_row_addresses());
        assert_eq!(
            view_query("public", "orders", &heap(), &no_view(), ViewPurpose::Page).expect("built"),
            "SELECT *, tableoid, ctid, xmin FROM \"public\".\"orders\" ORDER BY tableoid, ctid"
        );
    }

    #[test]
    fn an_export_of_a_table_without_a_key_has_no_order_and_no_addresses() {
        assert_eq!(
            view_query("public", "orders", &heap(), &no_view(), ViewPurpose::Export)
                .expect("built"),
            "SELECT * FROM \"public\".\"orders\""
        );
    }

    #[test]
    fn an_export_of_a_table_with_a_key_keeps_the_key_order_without_addresses() {
        assert_eq!(
            view_query(
                "public",
                "orders",
                &orders(),
                &no_view(),
                ViewPurpose::Export
            )
            .expect("built"),
            "SELECT * FROM \"public\".\"orders\" ORDER BY \"id\""
        );
    }

    #[test]
    fn a_partitioned_table_without_a_key_has_no_default_order_and_no_addresses() {
        let shape = partitioned_without_key();
        assert!(!shape.has_row_addresses());
        assert_eq!(
            view_query("public", "p", &shape, &no_view(), ViewPurpose::Page).expect("built"),
            "SELECT * FROM \"public\".\"p\""
        );
    }

    #[test]
    fn a_sort_on_a_table_without_a_key_is_completed_by_its_addresses() {
        let view = sorted_by("name", SortDirection::Desc);
        assert_eq!(
            view_query("public", "orders", &heap(), &view, ViewPurpose::Page).expect("built"),
            "SELECT *, tableoid, ctid, xmin FROM \"public\".\"orders\" ORDER BY \"name\" DESC NULLS LAST, tableoid, ctid"
        );
        assert_eq!(
            view_query(
                "public",
                "p",
                &partitioned_without_key(),
                &view,
                ViewPurpose::Page
            )
            .expect("built"),
            "SELECT * FROM \"public\".\"p\" ORDER BY \"name\" DESC NULLS LAST, tableoid, ctid"
        );
    }

    #[test]
    fn a_sort_on_the_key_does_not_repeat_the_key() {
        assert_eq!(
            text_of(&sorted_by("id", SortDirection::Desc)),
            "SELECT * FROM \"public\".\"orders\" ORDER BY \"id\" DESC NULLS LAST"
        );
    }

    #[test]
    fn a_sort_on_part_of_a_composite_key_adds_the_rest_of_the_key_in_key_order() {
        let pairs = RelationShape {
            kind: RelationKind::Table,
            columns: ["a", "b", "c"].map(str::to_owned).to_vec(),
            primary_key: vec!["a".to_owned(), "b".to_owned()],
            estimated_rows: None,
            heap_only: false,
        };
        assert_eq!(
            view_query(
                "public",
                "pairs",
                &pairs,
                &sorted_by("b", SortDirection::Desc),
                ViewPurpose::Page
            )
            .expect("built"),
            "SELECT * FROM \"public\".\"pairs\" ORDER BY \"b\" DESC NULLS LAST, \"a\""
        );
    }

    #[test]
    fn a_sort_on_a_partitioned_table_with_a_key_adds_the_key() {
        let shape = RelationShape {
            kind: RelationKind::PartitionedTable,
            ..orders()
        };
        assert_eq!(
            view_query(
                "public",
                "p",
                &shape,
                &sorted_by("name", SortDirection::Asc),
                ViewPurpose::Page
            )
            .expect("built"),
            "SELECT * FROM \"public\".\"p\" ORDER BY \"name\" ASC NULLS FIRST, \"id\""
        );
    }

    #[test]
    fn an_export_with_a_sort_is_completed_like_a_page() {
        assert_eq!(
            view_query(
                "public",
                "orders",
                &heap(),
                &sorted_by("name", SortDirection::Asc),
                ViewPurpose::Export
            )
            .expect("built"),
            "SELECT * FROM \"public\".\"orders\" ORDER BY \"name\" ASC NULLS FIRST, tableoid, ctid"
        );
    }

    #[test]
    fn a_view_is_not_ordered_unless_asked_and_a_sort_is_not_completed() {
        let view_shape = RelationShape {
            kind: RelationKind::View,
            primary_key: Vec::new(),
            ..orders()
        };
        assert!(!view_shape.has_row_addresses());
        assert_eq!(
            view_query(
                "public",
                "v_orders",
                &view_shape,
                &no_view(),
                ViewPurpose::Page
            )
            .expect("built"),
            "SELECT * FROM \"public\".\"v_orders\""
        );
        assert_eq!(
            view_query(
                "public",
                "v_orders",
                &view_shape,
                &sorted_by("name", SortDirection::Asc),
                ViewPurpose::Page
            )
            .expect("built"),
            "SELECT * FROM \"public\".\"v_orders\" ORDER BY \"name\" ASC NULLS FIRST"
        );
    }

    #[test]
    fn an_unknown_filter_or_sort_column_is_rejected_before_sql_is_built() {
        let error = view_query(
            "public",
            "orders",
            &orders(),
            &filtered(filter("nope", FilterOperator::Eq, Some("x"))),
            ViewPurpose::Page,
        )
        .expect_err("bad");
        assert_eq!(error.to_string(), "Unknown column \"nope\"");

        let sort_view = TableView {
            sort: vec![Sort {
                column: "nope".to_owned(),
                direction: SortDirection::Asc,
            }],
            ..no_view()
        };
        let error = view_query("public", "orders", &orders(), &sort_view, ViewPurpose::Page)
            .expect_err("bad");
        assert_eq!(error.to_string(), "Unknown column \"nope\"");
    }

    #[test]
    fn identifiers_are_quoted_so_a_quote_cannot_break_out() {
        let odd = RelationShape {
            kind: RelationKind::Table,
            columns: vec!["a\"b".to_owned()],
            primary_key: vec!["a\"b".to_owned()],
            estimated_rows: None,
            heap_only: false,
        };
        let view = filtered(filter("a\"b", FilterOperator::Eq, Some("x")));
        assert_eq!(
            view_query("public", "odd", &odd, &view, ViewPurpose::Page).expect("built"),
            "SELECT * FROM \"public\".\"odd\" WHERE \"a\"\"b\" = 'x' ORDER BY \"a\"\"b\""
        );
    }

    #[test]
    fn the_where_clause_is_empty_without_conditions() {
        assert_eq!(
            where_clause(&orders(), &RowFilter::default()).expect("built"),
            ""
        );
    }

    #[test]
    fn the_request_shape_deserializes_with_the_client_names() {
        let view: TableView = serde_json::from_value(serde_json::json!({
            "filters": [{ "column": "name", "op": "not_contains", "value": "x" }],
            "where": "total > 10",
            "search": "ada",
            "sort": [{ "column": "id", "direction": "desc" }]
        }))
        .expect("valid view");
        assert_eq!(view.sort[0].direction, SortDirection::Desc);
        assert_eq!(view.rows.filters[0].op, FilterOperator::NotContains);
        assert_eq!(view.rows.where_clause.as_deref(), Some("total > 10"));
        assert_eq!(view.rows.search.as_deref(), Some("ada"));
    }

    #[test]
    fn an_unknown_filter_operator_or_sort_direction_is_rejected() {
        assert!(
            serde_json::from_value::<Filter>(serde_json::json!({ "column": "a", "op": "like" }))
                .is_err()
        );
        assert!(
            serde_json::from_value::<Sort>(serde_json::json!({ "column": "a", "direction": "up" }))
                .is_err()
        );
        assert!(
            serde_json::from_value::<Sort>(
                serde_json::json!({ "column": "a", "direction": "asc" })
            )
            .is_ok()
        );
    }
}
