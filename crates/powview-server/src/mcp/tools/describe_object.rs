//! `describe_object`: one object of a database in detail.

use std::borrow::Cow;

use powview_core::admin::describe::{
    ConstraintRow, IndexDetails, SequenceDetails, TableExtras, TriggerRow, index_details,
    sequence_details, table_extras, type_header, view_definition,
};
use powview_core::admin::error::AdminError;
use powview_core::admin::foreign_keys::{ForeignKeyInfo, foreign_keys_of};
use powview_core::admin::introspect::{
    ColumnInfo, Generated, Identity, IndexInfo, RelationDetails, RelationKind, TypeKind,
    function_definition, relation_details, type_definition,
};
use powview_core::admin::lookup::{FoundObject, FoundRelation, find_object};
use powview_core::postgres::Connection;
use powview_core::query::literal::{display_ident, display_name};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, DatabaseArg, MaxChars, ObjectArg};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{
    Budget, Text, column_refs, comment, counted, escape, names_list, not_validated, on_delete,
    table_ref,
};

/// The arguments of `describe_object`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DescribeObjectArgs {
    connection: ConnectionArg,
    database: Option<DatabaseArg>,
    name: ObjectArg,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = describe_object_router, vis = "pub(super)")]
impl McpServer {
    /// Describe one table, view, function, type, sequence or index. A table shows its columns, indexes, checks, triggers and foreign keys in both directions; the others show their definition.
    #[tool(annotations(
        title = "Describe an object",
        read_only_hint = true,
        open_world_hint = false
    ))]
    async fn describe_object(
        &self,
        caller: Caller,
        Parameters(args): Parameters<DescribeObjectArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let name: &str = &args.name;
            self.read(
                &caller,
                &args.connection,
                args.database.as_ref(),
                async |connection| describe(connection, name, budget).await,
            )
            .await
        })
        .await
    }
}

/// The description of the object that `name` means.
async fn describe(
    connection: &mut Connection,
    name: &str,
    budget: Budget,
) -> Result<Text, AdminError> {
    let Some(found) = find_object(connection, name).await? else {
        return Err(AdminError::NotFound(format!(
            "There is no object named {name}. search_objects finds objects by a part of their name."
        )));
    };
    Ok(match found {
        FoundObject::Relation(relation) => relation_text(connection, &relation, budget).await?,
        FoundObject::Index(oid) => index_text(budget, &index_details(connection, oid).await?),
        FoundObject::Sequence(oid) => {
            sequence_text(budget, &sequence_details(connection, oid).await?)
        }
        FoundObject::Functions(oids) => functions_text(connection, name, &oids, budget).await?,
        FoundObject::Type(oid) => type_text(connection, oid, budget).await?,
    })
}

/// A table, partitioned table, foreign table, view or materialized view.
async fn relation_text(
    connection: &mut Connection,
    relation: &FoundRelation,
    budget: Budget,
) -> Result<Text, AdminError> {
    let details = relation_details(connection, &relation.schema, &relation.name).await?;
    if matches!(
        details.kind,
        RelationKind::View | RelationKind::MaterializedView
    ) {
        let definition = view_definition(connection, relation.oid).await?;
        return Ok(view_text(budget, &details, &definition));
    }
    let extras = table_extras(connection, relation.oid).await?;
    let keys = foreign_keys_of(connection, relation.oid).await?;
    Ok(table_text(budget, &details, &extras, &keys))
}

/// The header line of an object, then its lines. When not everything fits, a long comment in the
/// header is cut too, and the header says how many lines are shown and how to see the others.
fn object_text(budget: Budget, header: &str, lines: &[String]) -> Text {
    let header = if budget.holds(lines, header) {
        Cow::Borrowed(header)
    } else {
        budget.part(header, 4)
    };
    budget.lines(lines, |shown| {
        format!("{header}{}", budget.lines_note(shown, lines.len()))
    })
}

/// The table: its columns, keys, indexes, checks, triggers and the foreign keys that refer to it.
fn table_text(
    budget: Budget,
    details: &RelationDetails,
    extras: &TableExtras,
    keys: &[ForeignKeyInfo],
) -> Text {
    let kind = match details.kind {
        RelationKind::PartitionedTable => "partitioned table",
        RelationKind::ForeignTable => "foreign table",
        _ => "table",
    };
    let rows = details.estimated_rows.map_or(String::new(), |rows| {
        format!(" ~{}", counted(rows, "row", "rows"))
    });
    let header = format!(
        "{} {kind}{rows}{}",
        escape(&display_name(&details.schema, &details.name)),
        comment(details.comment.as_deref()),
    );

    let mut lines = Vec::new();
    if let Some((schema, table)) = &extras.parent {
        let bounds = extras.bounds.as_deref().unwrap_or_default();
        lines.push(format!(
            "partition of {} {}",
            escape(&display_name(schema, table)),
            escape(bounds)
        ));
    }
    if let Some(key) = &extras.partition_key {
        lines.push(partitioning_line(key, extras.partitions));
    }
    lines.push("columns (not null unless marked null):".to_owned());
    for column in &details.columns {
        lines.push(column_line(column, details, keys, &extras.owned_sequences));
    }
    let key_lines = key_lines(details, keys);
    if !key_lines.is_empty() {
        lines.push("keys:".to_owned());
        lines.extend(key_lines);
    }
    if !details.indexes.is_empty() {
        lines.push("indexes:".to_owned());
        lines.extend(details.indexes.iter().map(index_line));
    }
    if !extras.constraints.is_empty() {
        lines.push("checks:".to_owned());
        lines.extend(extras.constraints.iter().map(constraint_line));
    }
    if !extras.triggers.is_empty() {
        lines.push("triggers:".to_owned());
        lines.extend(extras.triggers.iter().map(trigger_line));
    }
    let referenced: Vec<&ForeignKeyInfo> = keys
        .iter()
        .filter(|key| key.to_schema == details.schema && key.to_table == details.name)
        .collect();
    if !referenced.is_empty() {
        lines.push("referenced by:".to_owned());
        lines.extend(
            referenced
                .into_iter()
                .map(|key| referencing_line(key, &details.schema)),
        );
    }
    object_text(budget, &header, &lines)
}

/// The partition key and the number of partitions of a partitioned table. PostgreSQL writes the key
/// as `RANGE (created_at)`, and the method is shown in lower case.
fn partitioning_line(key: &str, partitions: i64) -> String {
    let (method, columns) = key.split_once(' ').unwrap_or((key, ""));
    format!(
        "partitioned by {} {}, {}",
        method.to_lowercase(),
        escape(columns),
        counted(partitions, "partition", "partitions"),
    )
}

/// One column: its name, its type, then the marks that apply to it, its comment last.
fn column_line(
    column: &ColumnInfo,
    details: &RelationDetails,
    keys: &[ForeignKeyInfo],
    owned_sequences: &[(i32, String)],
) -> String {
    let mut parts: Vec<String> = vec![
        escape(&display_ident(&column.name)).into_owned(),
        short_type(&column.type_name),
    ];
    if column.nullable {
        parts.push("null".to_owned());
    }
    // A key of several columns is written under `keys:`.
    if details.primary_key.len() == 1 && details.primary_key[0] == column.name {
        parts.push("pk".to_owned());
    }
    if column.is_unique {
        parts.push("unique".to_owned());
    }
    match column.identity {
        Identity::Always => parts.push("identity always".to_owned()),
        Identity::ByDefault => parts.push("identity".to_owned()),
        Identity::NotIdentity => {}
    }
    if let Some(expression) = &column.default_value {
        match column.generated {
            Generated::NotGenerated => {
                let serial = owned_sequences.iter().any(|(position, sequence)| {
                    *position == column.position && is_next_value(expression, sequence)
                });
                if serial {
                    parts.push("serial".to_owned());
                } else {
                    let value = without_cast(expression, &column.type_name);
                    parts.push(format!("default {}", escape(value)));
                }
            }
            Generated::Stored | Generated::Virtual => {
                parts.push(format!("generated: {}", escape(expression)));
            }
        }
    }
    if let Some(values) = &column.enum_values {
        let labels: Vec<String> = values
            .iter()
            .map(|label| escape(label).into_owned())
            .collect();
        parts.push(format!("({})", labels.join(", ")));
    }
    // A key of one column that starts at this column.
    if let Some(key) = keys.iter().find(|key| {
        is_from(key, details) && key.from_columns.len() == 1 && key.from_columns[0] == column.name
    }) {
        parts.push(format!(
            "-> {}{}{}",
            reference(key, &details.schema),
            on_delete(key.on_delete),
            not_validated(key.validated),
        ));
    }
    let mut line = parts.join(" ");
    line.push_str(&comment(column.comment.as_deref()));
    line
}

/// Whether a default takes the next value of `sequence`. A column that owns such a sequence is a
/// `serial` column.
fn is_next_value(expression: &str, sequence: &str) -> bool {
    expression == format!("nextval('{}'::regclass)", sequence.replace('\'', "''"))
}

/// The expression of a default without its cast to the type of the column, when it is a plain
/// string literal such as `'pending'::order_status`. Any other expression is returned as it is.
fn without_cast<'a>(expression: &'a str, type_name: &str) -> &'a str {
    let plain = without_typmod(type_name);
    for name in [type_name, plain.as_str()] {
        if let Some(literal) = expression.strip_suffix(&format!("::{name}"))
            && is_string_literal(literal)
        {
            return literal;
        }
    }
    expression
}

/// Whether the text is one string literal, with every quote inside it doubled.
fn is_string_literal(text: &str) -> bool {
    let Some(inner) = text
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
    else {
        return false;
    };
    let mut characters = inner.chars();
    while let Some(character) = characters.next() {
        if character == '\'' && characters.next() != Some('\'') {
            return false;
        }
    }
    true
}

/// The type without its length or precision: `character varying(20)` is `character varying`.
fn without_typmod(type_name: &str) -> String {
    match (type_name.find('('), type_name.find(')')) {
        (Some(open), Some(close)) if open < close => {
            format!("{}{}", &type_name[..open], &type_name[close + 1..])
        }
        _ => type_name.to_owned(),
    }
}

/// A type with the short name that the statements use: `timestamptz`, `varchar(20)`, `time`.
/// The length or precision stays where PostgreSQL writes it, and an array keeps its `[]`.
fn short_type(type_name: &str) -> String {
    if let Some(element) = type_name.strip_suffix("[]") {
        return format!("{}[]", short_type(element));
    }
    let typmod = match (type_name.find('('), type_name.find(')')) {
        (Some(open), Some(close)) if open < close => &type_name[open..=close],
        _ => "",
    };
    let base = without_typmod(type_name);
    let short = match base.as_str() {
        "timestamp with time zone" => "timestamptz",
        "timestamp without time zone" => "timestamp",
        "time with time zone" => "timetz",
        "time without time zone" => "time",
        "character varying" => "varchar",
        "character" => "char",
        "bit varying" => "varbit",
        other => other,
    };
    format!("{short}{typmod}")
}

/// The keys of several columns: the primary key and the foreign keys that start at this table.
fn key_lines(details: &RelationDetails, keys: &[ForeignKeyInfo]) -> Vec<String> {
    let mut lines = Vec::new();
    if details.primary_key.len() > 1 {
        lines.push(format!(
            "primary key ({})",
            names_list(&details.primary_key)
        ));
    }
    for key in keys
        .iter()
        .filter(|key| is_from(key, details) && key.from_columns.len() > 1)
    {
        lines.push(format!(
            "({}) -> {}{}{}",
            names_list(&key.from_columns),
            reference(key, &details.schema),
            on_delete(key.on_delete),
            not_validated(key.validated),
        ));
    }
    lines
}

/// The referenced table and its columns, as a key writes them: `customers(id)`.
fn reference(key: &ForeignKeyInfo, here: &str) -> String {
    format!(
        "{}({})",
        table_ref(&key.to_schema, &key.to_table, here),
        names_list(&key.to_columns)
    )
}

/// Whether a foreign key starts at the table.
fn is_from(key: &ForeignKeyInfo, details: &RelationDetails) -> bool {
    key.from_schema == details.schema && key.from_table == details.name
}

/// A foreign key that refers to the table: the referring columns, and what a delete does.
fn referencing_line(key: &ForeignKeyInfo, here: &str) -> String {
    format!(
        "{}.{}{}{}",
        table_ref(&key.from_schema, &key.from_table, here),
        column_refs(&key.from_columns),
        on_delete(key.on_delete),
        not_validated(key.validated),
    )
}

/// An index: its name, `unique` when it is, and its columns, method and predicate. The method is
/// written only when it is not btree.
fn index_line(index: &IndexInfo) -> String {
    let unique = if index.is_unique { " unique" } else { "" };
    format!(
        "{}{unique} {}",
        escape(&display_ident(&index.name)),
        escape(&index_clause(&index.definition)),
    )
}

/// The part of `CREATE INDEX` after the table: `(id)` for btree, `using gin (tags)` for another
/// method. `pg_get_indexdef` always writes `USING`; a definition without it is returned as it is.
fn index_clause(definition: &str) -> String {
    match definition.split_once(" USING ") {
        Some((_, using)) => match using.split_once(' ') {
            Some(("btree", rest)) => rest.to_owned(),
            _ => format!("using {using}"),
        },
        None => definition.to_owned(),
    }
}

/// A check constraint with its expression, or an exclusion constraint with its definition.
fn constraint_line(constraint: &ConstraintRow) -> String {
    format!(
        "{} {}{}",
        escape(&display_ident(&constraint.name)),
        escape(&constraint.definition),
        not_validated(constraint.validated),
    )
}

/// A trigger: its name, its timing, events and condition, the function it runs, and `disabled` when
/// it is off.
fn trigger_line(trigger: &TriggerRow) -> String {
    let condition = trigger
        .condition
        .as_deref()
        .map_or_else(String::new, |condition| {
            format!(" when {}", escape(condition))
        });
    let disabled = if trigger.enabled { "" } else { " disabled" };
    format!(
        "{} {} {}{condition}: {}{disabled}",
        escape(&display_ident(&trigger.name)),
        trigger.timing,
        escape(&trigger.events),
        escape(&trigger.function),
    )
}

/// A view or a materialized view: its columns, then its definition, with the line breaks it has.
fn view_text(budget: Budget, details: &RelationDetails, definition: &str) -> Text {
    let kind = match details.kind {
        RelationKind::MaterializedView => "materialized view",
        _ => "view",
    };
    let header = format!(
        "{} {kind}{}",
        escape(&display_name(&details.schema, &details.name)),
        comment(details.comment.as_deref()),
    );
    let mut lines = vec!["columns:".to_owned()];
    for column in &details.columns {
        lines.push(format!(
            "{} {}{}",
            escape(&display_ident(&column.name)),
            short_type(&column.type_name),
            comment(column.comment.as_deref()),
        ));
    }
    lines.push("definition:".to_owned());
    lines.extend(definition.trim().lines().map(str::to_owned));
    object_text(budget, &header, &lines)
}

/// An index, with the table that it indexes and its `CREATE INDEX` statement.
fn index_text(budget: Budget, index: &IndexDetails) -> Text {
    let header = format!(
        "{} index on {}{}",
        escape(&display_name(&index.schema, &index.name)),
        escape(&display_name(&index.table_schema, &index.table)),
        comment(index.comment.as_deref()),
    );
    object_text(budget, &header, &[escape(&index.definition).into_owned()])
}

/// A sequence: its type, its last value, its limits, and the column it belongs to.
fn sequence_text(budget: Budget, sequence: &SequenceDetails) -> Text {
    let owner = match &sequence.owner {
        None => String::new(),
        Some(owner) => {
            let column = format!(
                "{}.{}",
                escape(&display_name(&owner.table_schema, &owner.table)),
                escape(&display_ident(&owner.column)),
            );
            if owner.is_identity {
                format!(", identity of {column}")
            } else {
                format!(", owned by {column}")
            }
        }
    };
    let header = format!(
        "{} sequence{owner}",
        escape(&display_name(&sequence.schema, &sequence.name))
    );
    let last = match (sequence.last_value, sequence.can_read) {
        (Some(value), _) => format!("last value {value}"),
        (None, false) => "last value hidden: no SELECT privilege on it".to_owned(),
        (None, true) => "no value given out yet".to_owned(),
    };
    let lines = [
        format!("type {}", escape(&sequence.type_name)),
        last,
        format!("start {}", sequence.start),
        format!("increment {}", sequence.increment),
        format!("minimum {}", sequence.minimum),
        format!("maximum {}", sequence.maximum),
        format!("cache {}", sequence.cache),
        if sequence.cycle { "cycle" } else { "no cycle" }.to_owned(),
    ];
    object_text(budget, &header, &lines)
}

/// Every function or procedure with the name, one definition after the other.
async fn functions_text(
    connection: &mut Connection,
    name: &str,
    oids: &[u32],
    budget: Budget,
) -> Result<Text, AdminError> {
    let mut lines = Vec::new();
    for (index, oid) in oids.iter().enumerate() {
        if index > 0 {
            lines.push(String::new());
        }
        let definition = function_definition(connection, *oid).await?;
        lines.extend(definition.trim_end().lines().map(str::to_owned));
    }
    let header = counted(
        oids.len(),
        &format!("function named {}", escape(name)),
        &format!("functions named {}", escape(name)),
    );
    Ok(object_text(budget, &header, &lines))
}

/// An enum, domain, composite or range type, with its `CREATE` statement.
async fn type_text(
    connection: &mut Connection,
    oid: u32,
    budget: Budget,
) -> Result<Text, AdminError> {
    let header_info = type_header(connection, oid).await?;
    let kind = match header_info.kind {
        TypeKind::Enum => "enum",
        TypeKind::Domain => "domain",
        TypeKind::Composite => "composite type",
        TypeKind::Range => "range type",
    };
    let header = format!(
        "{} {kind}{}",
        escape(&display_name(&header_info.schema, &header_info.name)),
        comment(header_info.comment.as_deref()),
    );
    let definition = type_definition(connection, oid).await?;
    let lines: Vec<String> = definition.trim_end().lines().map(str::to_owned).collect();
    Ok(object_text(budget, &header, &lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_are_written_with_their_short_names() {
        let written = [
            "integer",
            "bigint",
            "timestamp with time zone",
            "timestamp(3) with time zone",
            "timestamp without time zone",
            "time with time zone",
            "time without time zone",
            "character varying(20)",
            "character(3)",
            "bit varying(5)",
            "numeric(12,2)",
            "integer[]",
            "character varying(20)[]",
            "order_status",
            "double precision",
        ]
        .map(short_type);
        assert_eq!(
            written,
            [
                "integer",
                "bigint",
                "timestamptz",
                "timestamptz(3)",
                "timestamp",
                "timetz",
                "time",
                "varchar(20)",
                "char(3)",
                "varbit(5)",
                "numeric(12,2)",
                "integer[]",
                "varchar(20)[]",
                "order_status",
                "double precision",
            ]
        );
    }

    #[test]
    fn a_default_loses_only_a_plain_cast_to_its_type() {
        assert_eq!(
            without_cast("'pending'::order_status", "order_status"),
            "'pending'"
        );
        assert_eq!(
            without_cast("'x'::character varying", "character varying(20)"),
            "'x'"
        );
        assert_eq!(without_cast("'it''s'::text", "text"), "'it''s'");
        // Two literals joined by an operator are not one literal: the text stays as it is.
        assert_eq!(
            without_cast("'a'::text || 'b'::text", "text"),
            "'a'::text || 'b'::text"
        );
        assert_eq!(without_cast("now()", "timestamp with time zone"), "now()");
        assert_eq!(without_cast("'x'::integer", "text"), "'x'::integer");
    }

    #[test]
    fn a_default_is_the_next_value_of_its_own_sequence_only() {
        let default = "nextval('orders_id_seq'::regclass)";
        assert!(is_next_value(default, "orders_id_seq"));
        assert!(!is_next_value(default, "other_seq"));
        assert!(is_next_value("nextval('\"it''s\"'::regclass)", "\"it's\""));
    }

    #[test]
    fn an_index_is_written_without_its_table() {
        assert_eq!(
            index_clause("CREATE INDEX i ON public.t USING btree (customer_id, created_at DESC)"),
            "(customer_id, created_at DESC)"
        );
        assert_eq!(
            index_clause("CREATE INDEX i ON public.t USING gin (tags)"),
            "using gin (tags)"
        );
        assert_eq!(
            index_clause("CREATE INDEX i ON public.t USING btree (a) WHERE (active)"),
            "(a) WHERE (active)"
        );
    }

    #[test]
    fn a_partitioning_key_keeps_its_column_names() {
        assert_eq!(
            partitioning_line("RANGE (Created_At)", 4),
            "partitioned by range (Created_At), 4 partitions"
        );
    }
}
