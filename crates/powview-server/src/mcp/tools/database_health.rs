//! `database_health`: problems in the structure and the upkeep of a database.

use powview_core::admin::health::{HealthStats, LIST_LIMIT, health_stats};
use powview_core::admin::structure::{
    DuplicateIndexes, ForeignKeyWithoutIndex, SequenceUse, StructureReport, TableName,
    structure_report,
};
use powview_core::query::literal::{display_ident, display_name};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, DatabaseArg, MaxChars};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Text, counted, escape, number, percent, size};

/// The arguments of `database_health`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DatabaseHealthArgs {
    connection: ConnectionArg,
    database: Option<DatabaseArg>,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = database_health_router, vis = "pub(super)")]
impl McpServer {
    /// Find problems of a database without reading table contents: foreign keys without an index, duplicate and unused indexes, tables without a primary key, sequences that are almost used up, overdue vacuum, and tables that are mostly read in full.
    #[tool(annotations(
        title = "Check database health",
        read_only_hint = true,
        open_world_hint = false
    ))]
    async fn database_health(
        &self,
        caller: Caller,
        Parameters(args): Parameters<DatabaseHealthArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let (database, stats, structure) = self
                .read(
                    &caller,
                    &args.connection,
                    args.database.as_ref(),
                    async |connection| {
                        let name: String = connection
                            .query_one("SELECT current_database() AS name", &[])
                            .await?
                            .get("name")?;
                        Ok((
                            name,
                            health_stats(connection).await?,
                            structure_report(connection).await?,
                        ))
                    },
                )
                .await?;
            Ok(health_text(budget, &database, &stats, &structure))
        })
        .await
    }
}

/// One check and its lines. The check has problems when `items` is not empty.
struct Section {
    /// The name of the check, for the line that lists the checks without problems.
    check: &'static str,
    /// The line before the items of the check.
    heading: &'static str,
    /// One line for each problem.
    items: Vec<String>,
    /// Whether there can be more problems than `items`, because the list was cut when it was read.
    cut: bool,
}

/// The problems of the database, then the checks that found none. Each check lists at most
/// [`LIST_LIMIT`] of them.
fn health_text(
    budget: Budget,
    database: &str,
    stats: &HealthStats,
    structure: &StructureReport,
) -> Text {
    let sections = [
        Section {
            check: "foreign keys without an index",
            heading: "foreign keys without an index, so deletes and joins read the whole table:",
            items: structure
                .foreign_keys_without_index
                .iter()
                .map(foreign_key_line)
                .collect(),
            cut: false,
        },
        Section {
            check: "duplicate indexes",
            heading: "duplicate indexes, the same columns and options:",
            items: structure
                .duplicate_indexes
                .iter()
                .map(duplicate_line)
                .collect(),
            cut: false,
        },
        Section {
            check: "tables without a primary key",
            heading: "tables without a primary key:",
            items: structure
                .without_primary_key
                .iter()
                .map(table_line)
                .collect(),
            cut: false,
        },
        Section {
            check: "sequences almost used up",
            heading: "sequences almost used up:",
            items: structure.sequences.iter().map(sequence_line).collect(),
            cut: false,
        },
        Section {
            check: "unused indexes",
            heading: "unused indexes, never scanned since then:",
            items: stats
                .unused_indexes
                .iter()
                .map(|index| {
                    escape(&format!(
                        "{} on {} {}",
                        display_ident(&index.index),
                        display_name(&index.schema, &index.table),
                        size(index.bytes)
                    ))
                    .into_owned()
                })
                .collect(),
            cut: stats.unused_indexes.len() >= LIST_LIMIT,
        },
        Section {
            check: "overdue vacuum",
            heading: "overdue vacuum, many dead rows:",
            items: stats
                .vacuum
                .iter()
                .map(|table| {
                    let last = table.last_vacuum.as_deref().map_or_else(
                        || "never vacuumed".to_owned(),
                        |time| format!("last vacuum {}", day(time)),
                    );
                    escape(&format!(
                        "{}: {} dead rows, {} live; {last}",
                        display_name(&table.schema, &table.table),
                        number(table.dead_rows),
                        number(table.live_rows)
                    ))
                    .into_owned()
                })
                .collect(),
            cut: stats.vacuum.len() >= LIST_LIMIT,
        },
        Section {
            check: "tables read in full",
            heading: "tables read in full, mostly by sequential scans:",
            items: stats
                .full_reads
                .iter()
                .map(|table| {
                    escape(&format!(
                        "{}: {}, {}, {} read; {}",
                        display_name(&table.schema, &table.table),
                        counted(table.seq_scans, "sequential scan", "sequential scans"),
                        counted(table.index_scans, "index scan", "index scans"),
                        counted(table.rows_read, "row", "rows"),
                        counted(table.live_rows, "live row", "live rows")
                    ))
                    .into_owned()
                })
                .collect(),
            cut: stats.full_reads.len() >= LIST_LIMIT,
        },
    ];

    let problems: usize = sections.iter().map(|section| section.items.len()).sum();
    let passed: Vec<&str> = sections
        .iter()
        .filter(|section| section.items.is_empty())
        .map(|section| section.check)
        .collect();
    let mut lines = Vec::new();
    for section in &sections {
        if !section.items.is_empty() {
            lines.push(section.heading.to_owned());
            lines.extend(shown(section));
        }
    }
    if !passed.is_empty() {
        lines.push(format!("no problems: {}", passed.join(", ")));
    }

    let name = escape(&display_ident(database)).into_owned();
    let head = if problems == 0 {
        format!("no problems in {name}")
    } else {
        let at_least = if sections.iter().any(|section| section.cut) {
            "at least "
        } else {
            ""
        };
        format!(
            "{at_least}{} in {name}",
            counted(problems, "problem", "problems")
        )
    };
    let since = stats.stats_since.as_deref().map_or_else(
        || "use counts since the database was created".to_owned(),
        |time| format!("use counts since {}", day(time)),
    );
    budget.lines(&lines, |shown| {
        let note = budget.lines_note(shown, lines.len());
        format!("{head}; {since}{note}")
    })
}

/// The lines of one check: the first [`LIST_LIMIT`], and a line about the others when there are more.
fn shown(section: &Section) -> Vec<String> {
    let kept = section.items.len().min(LIST_LIMIT);
    let mut lines = section.items[..kept].to_vec();
    if section.items.len() > kept {
        lines.push(format!("and {} more", number(section.items.len() - kept)));
    } else if section.cut {
        lines.push(format!("only the first {} are listed", number(kept)));
    }
    lines
}

/// The day of an ISO time, such as `2026-12-01` of `2026-12-01T10:00:00.000Z`.
fn day(time: &str) -> &str {
    time.split('T').next().unwrap_or(time)
}

/// A foreign key: the columns and the table they point to, with the estimated rows of the table.
fn foreign_key_line(key: &ForeignKeyWithoutIndex) -> String {
    let table = display_name(&key.schema, &key.table);
    let from = match key.columns.as_slice() {
        [column] => format!("{table}.{}", display_ident(column)),
        columns => {
            let names: Vec<String> = columns.iter().map(|column| display_ident(column)).collect();
            format!("{table} ({})", names.join(", "))
        }
    };
    let rows = key.estimated_rows.map_or_else(String::new, |rows| {
        format!(", ~{}", counted(rows, "row", "rows"))
    });
    escape(&format!(
        "{from} -> {}{rows}",
        display_name(&key.referenced_schema, &key.referenced_table)
    ))
    .into_owned()
}

/// A group of duplicate indexes: the table, the names of its indexes and their columns.
fn duplicate_line(group: &DuplicateIndexes) -> String {
    let names: Vec<String> = group
        .indexes
        .iter()
        .map(|name| display_ident(name))
        .collect();
    escape(&format!(
        "{}: {} ({})",
        display_name(&group.schema, &group.table),
        names.join(", "),
        group.columns
    ))
    .into_owned()
}

/// A table without a primary key.
fn table_line(table: &TableName) -> String {
    escape(&display_name(&table.schema, &table.table)).into_owned()
}

/// A sequence with the column that owns it, and the part of its range that is used.
fn sequence_line(sequence: &SequenceUse) -> String {
    let name = display_name(&sequence.schema, &sequence.name);
    let used = percent(sequence.share);
    let text = match &sequence.owner {
        Some(owner) => format!(
            "{name} for {}.{} {}: {used} used",
            display_name(&owner.schema, &owner.table),
            display_ident(&owner.column),
            owner.column_type
        ),
        None => format!("{name}: {used} used"),
    };
    escape(&text).into_owned()
}

#[cfg(test)]
mod tests {
    use powview_core::admin::health::VacuumRow;
    use powview_core::admin::structure::SequenceOwner;

    use super::*;

    fn empty_structure() -> StructureReport {
        StructureReport {
            foreign_keys_without_index: Vec::new(),
            duplicate_indexes: Vec::new(),
            without_primary_key: Vec::new(),
            sequences: Vec::new(),
        }
    }

    fn empty_stats(since: Option<&str>) -> HealthStats {
        HealthStats {
            stats_since: since.map(str::to_owned),
            unused_indexes: Vec::new(),
            vacuum: Vec::new(),
            full_reads: Vec::new(),
        }
    }

    fn key(table: &str, columns: &[&str]) -> ForeignKeyWithoutIndex {
        ForeignKeyWithoutIndex {
            schema: "public".to_owned(),
            table: table.to_owned(),
            columns: columns.iter().map(|column| (*column).to_owned()).collect(),
            referenced_schema: "public".to_owned(),
            referenced_table: "variants".to_owned(),
            estimated_rows: Some(50_000),
        }
    }

    #[test]
    fn a_database_without_problems_lists_the_checks_it_passed() {
        let text = health_text(
            Budget::default(),
            "shop",
            &empty_stats(Some("2026-12-01T10:00:00.000Z")),
            &empty_structure(),
        )
        .into_inner();
        assert_eq!(
            text,
            "no problems in shop; use counts since 2026-12-01\n\
             no problems: foreign keys without an index, duplicate indexes, tables without a primary key, sequences almost used up, unused indexes, overdue vacuum, tables read in full"
        );
    }

    #[test]
    fn problems_are_grouped_by_check_with_schemas_and_the_checks_that_passed() {
        let mut structure = empty_structure();
        structure.foreign_keys_without_index = vec![key("order_items", &["variant_id"])];
        structure.duplicate_indexes = vec![DuplicateIndexes {
            schema: "public".to_owned(),
            table: "order_items".to_owned(),
            columns: "order_id".to_owned(),
            indexes: vec![
                "order_items_order_again".to_owned(),
                "order_items_order_idx".to_owned(),
            ],
        }];
        structure.without_primary_key = vec![TableName {
            schema: "public".to_owned(),
            table: "import_staging".to_owned(),
        }];
        structure.sequences = vec![SequenceUse {
            schema: "public".to_owned(),
            name: "orders_id_seq".to_owned(),
            owner: Some(SequenceOwner {
                schema: "public".to_owned(),
                table: "orders".to_owned(),
                column: "id".to_owned(),
                column_type: "integer".to_owned(),
            }),
            last_value: 1_881_000_000,
            limit: 2_147_483_647,
            share: 0.876,
        }];
        let mut stats = empty_stats(None);
        stats.unused_indexes = vec![powview_core::admin::health::UnusedIndex {
            schema: "public".to_owned(),
            table: "orders".to_owned(),
            index: "orders_note_idx".to_owned(),
            bytes: 12 * 1024 * 1024,
        }];
        stats.vacuum = vec![VacuumRow {
            schema: "public".to_owned(),
            table: "changed".to_owned(),
            dead_rows: 1_500,
            live_rows: 500,
            last_vacuum: None,
        }];
        let text = health_text(Budget::default(), "shop", &stats, &structure).into_inner();
        assert_eq!(
            text,
            "6 problems in shop; use counts since the database was created\n\
             foreign keys without an index, so deletes and joins read the whole table:\n\
             public.order_items.variant_id -> public.variants, ~50,000 rows\n\
             duplicate indexes, the same columns and options:\n\
             public.order_items: order_items_order_again, order_items_order_idx (order_id)\n\
             tables without a primary key:\n\
             public.import_staging\n\
             sequences almost used up:\n\
             public.orders_id_seq for public.orders.id integer: 88% used\n\
             unused indexes, never scanned since then:\n\
             orders_note_idx on public.orders 12 MB\n\
             overdue vacuum, many dead rows:\n\
             public.changed: 1,500 dead rows, 500 live; never vacuumed\n\
             no problems: tables read in full"
        );
    }

    #[test]
    fn a_long_list_ends_with_how_many_more_there_are() {
        let mut structure = empty_structure();
        structure.foreign_keys_without_index = (0..33)
            .map(|index| key(&format!("child_{index}"), &["parent_id"]))
            .collect();
        let text =
            health_text(Budget::default(), "shop", &empty_stats(None), &structure).into_inner();
        let lines: Vec<&str> = text.lines().collect();
        // The status, the heading, 20 lines, the line with the rest, and the checks that passed.
        assert_eq!(
            lines[2],
            "public.child_0.parent_id -> public.variants, ~50,000 rows"
        );
        assert_eq!(
            lines[21],
            "public.child_19.parent_id -> public.variants, ~50,000 rows"
        );
        assert_eq!(lines[22], "and 13 more");
        assert!(
            lines[23].starts_with("no problems: duplicate indexes"),
            "{text}"
        );
    }

    #[test]
    fn a_list_that_was_cut_when_it_was_read_says_so() {
        let mut stats = empty_stats(None);
        stats.vacuum = (0..LIST_LIMIT)
            .map(|index| VacuumRow {
                schema: "public".to_owned(),
                table: format!("changed_{index}"),
                dead_rows: 1_500,
                live_rows: 500,
                last_vacuum: None,
            })
            .collect();
        let text = health_text(Budget::default(), "shop", &stats, &empty_structure()).into_inner();
        assert!(text.starts_with("at least 20 problems in shop;"), "{text}");
        assert!(text.contains("\nonly the first 20 are listed\n"), "{text}");
        stats.vacuum.pop();
        let text = health_text(Budget::default(), "shop", &stats, &empty_structure()).into_inner();
        assert!(text.starts_with("19 problems in shop;"), "{text}");
        assert!(!text.contains("only the first"), "{text}");
    }

    #[test]
    fn a_name_with_a_line_break_stays_on_one_line() {
        let mut structure = empty_structure();
        structure.without_primary_key = vec![TableName {
            schema: "public".to_owned(),
            table: "odd\nname".to_owned(),
        }];
        let text =
            health_text(Budget::default(), "shop", &empty_stats(None), &structure).into_inner();
        assert!(text.contains("\"odd\\nname\""), "{text}");
        assert_eq!(text.lines().count(), 4, "{text}");
    }

    #[test]
    fn lines_that_do_not_fit_are_cut_and_the_status_says_so() {
        let mut structure = empty_structure();
        structure.foreign_keys_without_index = (0..30)
            .map(|index| {
                key(
                    &format!("child_{index}_{}", "x".repeat(150)),
                    &["parent_id"],
                )
            })
            .collect();
        let text =
            health_text(Budget::new(700), "shop", &empty_stats(None), &structure).into_inner();
        assert!(text.chars().count() <= 700);
        assert!(
            text.lines()
                .next()
                .is_some_and(|line| line.ends_with(" lines: raise max_chars")),
            "{text}"
        );
    }
}
