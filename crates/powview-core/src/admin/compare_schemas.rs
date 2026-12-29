//! What two databases or schemas have that the other one has not.
//!
//! [`read_structure`] reads the catalogs of one database or one schema into a [`Structure`]: each
//! object with its key and its definition as text. [`differences`] compares two structures.
//!
//! Two schemas with the same content under other names must compare as equal. The read puts the
//! compared schema and `pg_catalog` on the search path, so the definitions leave out the schema of
//! every object on it. Four kinds of definition write their own schema in any case, and
//! [`read_structure`] takes that prefix away. A whole database keeps the schema in each key, since
//! the names are the only way to tell its objects apart.
//!
//! A partition, or a table that inherits, repeats the columns, checks, indexes, triggers and keys of
//! its parent. Those are left out, so that one change of the parent is one difference. A column that
//! has another default than the parent, or another `NOT NULL`, is listed. What belongs to an
//! extension is left out with everything on its tables, because the extension is listed.

use std::collections::{BTreeMap, BTreeSet};

use postgres_types::{ToSql, Type};

use super::error::AdminError;
use super::introspect::{USER_FUNCTIONS, USER_SCHEMAS, no_user_schema, not_extension_member};
use crate::postgres::{Connection, Query, Row};
use crate::query::literal::{display_ident, display_name, quote_ident, quote_literal};

/// The kind of an object. The order is the order of the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// A schema. Only when a whole database is compared.
    Schema,
    /// An extension. Only when a whole database is compared.
    Extension,
    /// A table, a partitioned table or a foreign table.
    Table,
    /// A view.
    View,
    /// A materialized view.
    MaterializedView,
    /// A column of a table or of a materialized view.
    Column,
    /// A constraint that the table has itself.
    Constraint,
    /// An index that belongs to no constraint.
    Index,
    /// A trigger that is neither internal nor inherited from a parent table.
    Trigger,
    /// A row security policy.
    Policy,
    /// A function.
    Function,
    /// A procedure.
    Procedure,
    /// An aggregate.
    Aggregate,
    /// A sequence that no column owns.
    Sequence,
    /// An enum type.
    Enum,
    /// A domain.
    Domain,
    /// A composite type.
    Composite,
    /// A range type.
    Range,
}

impl Kind {
    /// The word that the answer uses for the kind.
    pub fn word(self) -> &'static str {
        match self {
            Self::Schema => "schema",
            Self::Extension => "extension",
            Self::Table => "table",
            Self::View => "view",
            Self::MaterializedView => "materialized view",
            Self::Column => "column",
            Self::Constraint => "constraint",
            Self::Index => "index",
            Self::Trigger => "trigger",
            Self::Policy => "policy",
            Self::Function => "function",
            Self::Procedure => "procedure",
            Self::Aggregate => "aggregate",
            Self::Sequence => "sequence",
            Self::Enum => "enum",
            Self::Domain => "domain",
            Self::Composite => "composite type",
            Self::Range => "range type",
        }
    }

    /// Whether the kind is a table, a view or a materialized view. Other objects belong to these.
    fn is_relation(self) -> bool {
        matches!(self, Self::Table | Self::View | Self::MaterializedView)
    }
}

/// What identifies an object: its kind, the table it belongs to, and its name. The names are
/// written as the answer shows them, with the schema when a whole database is compared.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    /// The kind of the object.
    pub kind: Kind,
    /// The table of a column, constraint, index, trigger or policy.
    pub table: Option<String>,
    /// The name of the object. A function has its argument types after its name.
    pub name: String,
}

/// The objects of a database or of one schema, each with its definition as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Structure {
    /// The database that was read.
    pub database: String,
    /// The schema that was read, or `None` for the whole database.
    pub schema: Option<String>,
    /// The objects in the order of their keys.
    pub objects: BTreeMap<Key, String>,
}

impl Structure {
    /// The number of objects of one kind.
    pub fn count(&self, kind: Kind) -> usize {
        self.objects.keys().filter(|key| key.kind == kind).count()
    }

    /// The names of the tables, views and materialized views.
    fn relations(&self) -> BTreeSet<&str> {
        self.objects
            .keys()
            .filter(|key| key.kind.is_relation())
            .map(|key| key.name.as_str())
            .collect()
    }
}

/// A difference between two structures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Difference {
    /// The object is only in the left structure.
    OnlyLeft(Key),
    /// The object is only in the right structure.
    OnlyRight(Key),
    /// The object is in both structures, with other definitions.
    Changed {
        /// The object.
        key: Key,
        /// Its definition on the left.
        left: String,
        /// Its definition on the right.
        right: String,
    },
}

impl Difference {
    /// The object that differs.
    pub fn key(&self) -> &Key {
        match self {
            Self::OnlyLeft(key) | Self::OnlyRight(key) | Self::Changed { key, .. } => key,
        }
    }
}

/// The differences between two structures, in the order of the answer.
///
/// First the tables that exist on one side only. Then, table by table, the table itself if it
/// changed and its columns, constraints, indexes, triggers and policies. Then the other objects,
/// by kind and name. The objects of a table or view that exists on one side only are left out,
/// because the table is listed.
pub fn differences(left: &Structure, right: &Structure) -> Vec<Difference> {
    let (left_relations, right_relations) = (left.relations(), right.relations());
    let one_sided = |table: &str| left_relations.contains(table) != right_relations.contains(table);
    let keys: BTreeSet<&Key> = left.objects.keys().chain(right.objects.keys()).collect();
    let mut found: Vec<Difference> = keys
        .into_iter()
        .filter_map(|key| {
            let difference = match (left.objects.get(key), right.objects.get(key)) {
                (Some(left_definition), Some(right_definition))
                    if left_definition != right_definition =>
                {
                    Difference::Changed {
                        key: key.clone(),
                        left: left_definition.clone(),
                        right: right_definition.clone(),
                    }
                }
                (Some(_), None) => Difference::OnlyLeft(key.clone()),
                (None, Some(_)) => Difference::OnlyRight(key.clone()),
                _ => return None,
            };
            let hidden = key.table.as_deref().is_some_and(one_sided);
            (!hidden).then_some(difference)
        })
        .collect();
    found.sort_by(|a, b| position(a).cmp(&position(b)));
    found
}

/// The place of a difference in the answer: its group, the table it is listed under, its kind and
/// its name.
fn position(difference: &Difference) -> (u8, &str, Kind, &str) {
    let key = difference.key();
    let changed = matches!(difference, Difference::Changed { .. });
    match &key.table {
        Some(table) => (1, table, key.kind, &key.name),
        None if key.kind.is_relation() && changed => (1, &key.name, key.kind, &key.name),
        None if key.kind == Kind::Table => (0, "", key.kind, &key.name),
        None => (2, "", key.kind, &key.name),
    }
}

/// Reads the objects of a whole database, or of one schema when `schema` names it.
///
/// The read runs in the read-only transaction of the caller. It sets the search path first, so the
/// definitions leave out the schemas on it. The search path stays set until that transaction ends.
///
/// # Errors
/// [`AdminError::NotFound`] when the schema does not exist or is a system schema.
/// [`AdminError::Postgres`] when PostgreSQL refuses a query. [`AdminError::Refused`] when a
/// definition has a form that this module does not read.
pub async fn read_structure(
    connection: &mut Connection,
    schema: Option<&str>,
) -> Result<Structure, AdminError> {
    let search_path = match schema {
        Some(name) => format!("{}, pg_catalog", quote_ident(name)),
        None => "pg_catalog".to_owned(),
    };
    let scope = match schema {
        Some(_) => format!("n.nspname = $1 AND {USER_SCHEMAS}"),
        None => USER_SCHEMAS.to_owned(),
    };
    let named_schema = schema.unwrap_or_default();
    let named: Vec<(&(dyn ToSql + Sync), Type)> = match schema {
        Some(_) => vec![(&named_schema as &(dyn ToSql + Sync), Type::TEXT)],
        None => Vec::new(),
    };
    let search = search_path.as_str();
    let schemas_sql =
        format!("SELECT n.nspname AS name FROM pg_namespace n WHERE {scope} ORDER BY n.nspname");
    let relations_sql = format!(
        "SELECT n.nspname AS schema, c.relname AS name, c.relkind::text AS kind,
                c.relrowsecurity AS row_security,
                pg_get_partkeydef(c.oid) AS partition_key,
                CASE WHEN c.relispartition THEN
                  (SELECT i.inhparent::regclass::text FROM pg_inherits i WHERE i.inhrelid = c.oid)
                END AS partition_of,
                pg_get_expr(c.relpartbound, c.oid) AS bounds,
                CASE WHEN c.relkind IN ('v', 'm') THEN pg_get_viewdef(c.oid) END AS view_definition
           FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE c.relkind IN ('r', 'p', 'f', 'v', 'm') AND {scope}
            AND {}",
        not_extension_member("c.oid", "pg_class")
    );
    let columns_sql = format!(
        "SELECT n.nspname AS schema, c.relname AS table, a.attname AS name,
                format_type(a.atttypid, a.atttypmod) AS type,
                a.attnotnull AS not_null,
                a.attidentity::text AS identity,
                a.attgenerated::text AS generated,
                CASE WHEN a.attgenerated = '' THEN pg_get_expr(d.adbin, d.adrelid) END AS default_expr,
                CASE WHEN a.attgenerated <> '' THEN pg_get_expr(d.adbin, d.adrelid) END AS generated_expr
           FROM pg_attribute a
           JOIN pg_class c ON c.oid = a.attrelid
           JOIN pg_namespace n ON n.oid = c.relnamespace
           LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
          WHERE c.relkind IN ('r', 'p', 'f', 'm') AND a.attnum > 0 AND NOT a.attisdropped
            AND (a.attislocal OR NOT EXISTS (
                  SELECT 1 FROM pg_inherits i
                    JOIN pg_attribute pa ON pa.attrelid = i.inhparent AND pa.attname = a.attname
                    LEFT JOIN pg_attrdef pd ON pd.adrelid = pa.attrelid AND pd.adnum = pa.attnum
                   WHERE i.inhrelid = c.oid AND pa.attnotnull = a.attnotnull
                     AND pg_get_expr(pd.adbin, pd.adrelid)
                         IS NOT DISTINCT FROM pg_get_expr(d.adbin, d.adrelid)))
            AND {scope} AND {}",
        not_extension_member("c.oid", "pg_class")
    );
    let constraints_sql = format!(
        "SELECT n.nspname AS schema, c.relname AS table, con.conname AS name,
                pg_get_constraintdef(con.oid) AS definition
           FROM pg_constraint con
           JOIN pg_class c ON c.oid = con.conrelid
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE con.contype <> 'n' AND con.conparentid = 0 AND con.conislocal
            AND {scope} AND {}",
        not_extension_member("c.oid", "pg_class")
    );
    // A foreign key also names an index, the one of the table that it points to. Only an index that
    // enforces a constraint is left out, because the constraint is listed.
    let indexes_sql = format!(
        "SELECT n.nspname AS schema, ct.relname AS table, ci.relname AS name,
                quote_ident(ci.relname) AS quoted_name,
                quote_ident(n.nspname) || '.' || quote_ident(ct.relname) AS qualified_table,
                pg_get_indexdef(ci.oid) AS definition
           FROM pg_index ix
           JOIN pg_class ci ON ci.oid = ix.indexrelid
           JOIN pg_class ct ON ct.oid = ix.indrelid
           JOIN pg_namespace n ON n.oid = ct.relnamespace
          WHERE NOT EXISTS (SELECT 1 FROM pg_constraint con
                             WHERE con.conindid = ix.indexrelid AND con.contype IN ('p', 'u', 'x'))
            AND NOT ci.relispartition
            AND {scope} AND {}",
        not_extension_member("ct.oid", "pg_class")
    );
    let triggers_sql = format!(
        "SELECT n.nspname AS schema, ct.relname AS table, t.tgname AS name,
                quote_ident(t.tgname) AS quoted_name,
                quote_ident(n.nspname) || '.' || quote_ident(ct.relname) AS qualified_table,
                t.tgenabled::text AS enabled,
                pg_get_triggerdef(t.oid) AS definition
           FROM pg_trigger t
           JOIN pg_class ct ON ct.oid = t.tgrelid
           JOIN pg_namespace n ON n.oid = ct.relnamespace
          WHERE NOT t.tgisinternal AND t.tgparentid = 0
            AND {scope} AND {}",
        not_extension_member("ct.oid", "pg_class")
    );
    let policies_sql = format!(
        "SELECT n.nspname AS schema, c.relname AS table, p.polname AS name,
                p.polpermissive AS permissive,
                CASE p.polcmd WHEN 'r' THEN 'select' WHEN 'a' THEN 'insert'
                              WHEN 'w' THEN 'update' WHEN 'd' THEN 'delete' ELSE 'all' END AS command,
                array_to_string(ARRAY(
                  SELECT CASE WHEN r.role = 0 THEN 'public' ELSE quote_ident(pg_get_userbyid(r.role)) END
                    FROM unnest(p.polroles) WITH ORDINALITY AS r(role, position)
                   ORDER BY r.position), ', ') AS roles,
                pg_get_expr(p.polqual, p.polrelid) AS using_expr,
                pg_get_expr(p.polwithcheck, p.polrelid) AS check_expr
           FROM pg_policy p
           JOIN pg_class c ON c.oid = p.polrelid
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE {scope} AND {}",
        not_extension_member("c.oid", "pg_class")
    );
    let functions_sql = format!(
        "SELECT p.prokind::text AS kind, n.nspname AS schema, p.proname AS name,
                oidvectortypes(p.proargtypes) AS args,
                pg_get_function_result(p.oid) AS result,
                CASE WHEN p.prokind = 'a' THEN NULL ELSE pg_get_functiondef(p.oid) END AS definition,
                quote_ident(n.nspname) AS qualifier
           FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
          WHERE {scope} AND {USER_FUNCTIONS}"
    );
    let sequences_sql = format!(
        "SELECT n.nspname AS schema, c.relname AS name,
                format_type(s.seqtypid, NULL) AS type,
                s.seqstart AS start, s.seqincrement AS increment,
                s.seqmin AS minimum, s.seqmax AS maximum, s.seqcycle AS cycle
           FROM pg_sequence s
           JOIN pg_class c ON c.oid = s.seqrelid
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE NOT EXISTS (SELECT 1 FROM pg_depend d
                             WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                               AND d.deptype IN ('a', 'i'))
            AND {scope} AND {}",
        not_extension_member("c.oid", "pg_class")
    );
    let types_sql = format!(
        "SELECT n.nspname AS schema, t.typname AS name, t.typtype::text AS kind,
                CASE WHEN t.typtype = 'e' THEN ARRAY(
                  SELECT e.enumlabel::text FROM pg_enum e
                   WHERE e.enumtypid = t.oid ORDER BY e.enumsortorder)
                END AS labels,
                CASE WHEN t.typtype = 'd' THEN format_type(t.typbasetype, t.typtypmod) END AS base,
                CASE WHEN t.typtype = 'd' THEN t.typnotnull END AS not_null,
                CASE WHEN t.typtype = 'd' THEN t.typdefault END AS default_expr,
                CASE WHEN t.typtype = 'd' THEN (
                  SELECT string_agg(pg_get_constraintdef(c.oid), ' ' ORDER BY c.conname)
                    FROM pg_constraint c WHERE c.contypid = t.oid)
                END AS checks,
                CASE WHEN t.typtype = 'c' THEN (
                  SELECT string_agg(quote_ident(a.attname) || ' ' || format_type(a.atttypid, a.atttypmod),
                                    ', ' ORDER BY a.attnum)
                    FROM pg_attribute a
                   WHERE a.attrelid = t.typrelid AND a.attnum > 0 AND NOT a.attisdropped)
                END AS fields,
                CASE WHEN t.typtype = 'r' THEN (
                  SELECT format_type(r.rngsubtype, NULL) FROM pg_range r WHERE r.rngtypid = t.oid)
                END AS subtype
           FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
          WHERE t.typtype IN ('e', 'd', 'c', 'r')
            AND (t.typtype <> 'c' OR EXISTS (
                  SELECT 1 FROM pg_class rc WHERE rc.oid = t.typrelid AND rc.relkind = 'c'))
            AND {scope} AND {}",
        not_extension_member("t.oid", "pg_type")
    );
    let extensions_sql = "SELECT e.extname AS name, e.extversion AS version FROM pg_extension e";

    let [
        setting,
        schemas,
        extensions,
        relations,
        columns,
        constraints,
        indexes,
        triggers,
        policies,
        functions,
        sequences,
        types,
    ] = connection
        .query_all([
            Query {
                sql: "SELECT set_config('search_path', $1, true) AS search_path,
                             current_database()::text AS database",
                params: &[(&search, Type::TEXT)],
            },
            Query {
                sql: &schemas_sql,
                params: &named,
            },
            Query {
                sql: extensions_sql,
                params: &[],
            },
            Query {
                sql: &relations_sql,
                params: &named,
            },
            Query {
                sql: &columns_sql,
                params: &named,
            },
            Query {
                sql: &constraints_sql,
                params: &named,
            },
            Query {
                sql: &indexes_sql,
                params: &named,
            },
            Query {
                sql: &triggers_sql,
                params: &named,
            },
            Query {
                sql: &policies_sql,
                params: &named,
            },
            Query {
                sql: &functions_sql,
                params: &named,
            },
            Query {
                sql: &sequences_sql,
                params: &named,
            },
            Query {
                sql: &types_sql,
                params: &named,
            },
        ])
        .await?;

    let database: String = setting
        .first()
        .ok_or_else(|| AdminError::Refused("PostgreSQL gave no database name.".to_owned()))?
        .get("database")?;
    let qualify = schema.is_none();
    let mut objects = BTreeMap::new();
    if let Some(name) = schema {
        if schemas.is_empty() {
            return Err(no_user_schema(name));
        }
    } else {
        add_schemas(&mut objects, &schemas)?;
        add_extensions(&mut objects, &extensions)?;
    }
    add_relations(&mut objects, qualify, &relations)?;
    add_columns(&mut objects, qualify, &columns)?;
    add_constraints(&mut objects, qualify, &constraints)?;
    add_indexes(&mut objects, qualify, &indexes)?;
    add_triggers(&mut objects, qualify, &triggers)?;
    add_policies(&mut objects, qualify, &policies)?;
    add_functions(&mut objects, qualify, &functions)?;
    add_sequences(&mut objects, qualify, &sequences)?;
    add_types(&mut objects, qualify, &types)?;
    Ok(Structure {
        database,
        schema: schema.map(str::to_owned),
        objects,
    })
}

/// The name of an object as the answer writes it: with its schema when a whole database is compared.
fn label(qualify: bool, schema: &str, name: &str) -> String {
    if qualify {
        display_name(schema, name)
    } else {
        display_ident(name)
    }
}

/// A value that PostgreSQL must give for a row, and that the row does not have.
fn missing(what: &str) -> AdminError {
    AdminError::Refused(format!("PostgreSQL gave no {what}."))
}

/// A definition that does not have the form that this module reads.
fn unexpected(name: &str) -> AdminError {
    AdminError::Refused(format!(
        "The definition of {name} has a form that compare_schemas does not read."
    ))
}

/// Adds the schemas. Owners are not compared, for schemas as for all other objects.
fn add_schemas(objects: &mut BTreeMap<Key, String>, rows: &[Row]) -> Result<(), AdminError> {
    for row in rows {
        let name: String = row.get("name")?;
        let key = Key {
            kind: Kind::Schema,
            table: None,
            name: display_ident(&name),
        };
        objects.insert(key, String::new());
    }
    Ok(())
}

/// Adds the extensions, with their versions.
fn add_extensions(objects: &mut BTreeMap<Key, String>, rows: &[Row]) -> Result<(), AdminError> {
    for row in rows {
        let name: String = row.get("name")?;
        let version: String = row.get("version")?;
        let key = Key {
            kind: Kind::Extension,
            table: None,
            name: display_ident(&name),
        };
        objects.insert(key, format!("version {version}"));
    }
    Ok(())
}

/// Adds the tables, partitioned and foreign tables, views and materialized views.
///
/// A table is its kind word, its partition key, for a partition its parent and bounds, and whether
/// its row security is on. A view or a materialized view is its query.
fn add_relations(
    objects: &mut BTreeMap<Key, String>,
    qualify: bool,
    rows: &[Row],
) -> Result<(), AdminError> {
    for row in rows {
        let schema: String = row.get("schema")?;
        let name: String = row.get("name")?;
        let kind: String = row.get("kind")?;
        let shown = label(qualify, &schema, &name);
        let (kind, definition) = match kind.as_str() {
            "r" | "p" | "f" => {
                let word = match kind.as_str() {
                    "r" => "table",
                    "p" => "partitioned table",
                    _ => "foreign table",
                };
                let mut definition = word.to_owned();
                if let Some(key) = row.get::<Option<String>>("partition_key")? {
                    definition.push_str(&format!(" partition by {key}"));
                }
                let parent: Option<String> = row.get("partition_of")?;
                if let Some(parent) = parent {
                    let bounds: String = row
                        .get::<Option<String>>("bounds")?
                        .ok_or_else(|| missing("bounds of a partition"))?;
                    definition.push_str(&format!(" partition of {parent} {bounds}"));
                }
                if row.get::<bool>("row_security")? {
                    definition.push_str(" with row security");
                }
                (Kind::Table, definition)
            }
            "v" => (
                Kind::View,
                row.get::<Option<String>>("view_definition")?
                    .ok_or_else(|| missing("query of the view"))?,
            ),
            "m" => (
                Kind::MaterializedView,
                row.get::<Option<String>>("view_definition")?
                    .ok_or_else(|| missing("query of the materialized view"))?,
            ),
            other => {
                return Err(AdminError::Refused(format!(
                    "The relation {shown} has the kind \"{other}\", which compare_schemas does not read."
                )));
            }
        };
        let key = Key {
            kind,
            table: None,
            name: shown,
        };
        objects.insert(key, definition);
    }
    Ok(())
}

/// Adds the columns of tables and materialized views.
///
/// A column is its type, `not null`, its identity or generation, and its default.
fn add_columns(
    objects: &mut BTreeMap<Key, String>,
    qualify: bool,
    rows: &[Row],
) -> Result<(), AdminError> {
    for row in rows {
        let schema: String = row.get("schema")?;
        let table: String = row.get("table")?;
        let name: String = row.get("name")?;
        let mut parts = vec![row.get::<String>("type")?];
        if row.get::<bool>("not_null")? {
            parts.push("not null".to_owned());
        }
        match row.get::<String>("identity")?.as_str() {
            "" => {}
            "a" => parts.push("generated always as identity".to_owned()),
            "d" => parts.push("generated by default as identity".to_owned()),
            other => {
                return Err(AdminError::Refused(format!(
                    "The identity \"{other}\" of {table}.{name} is not one that compare_schemas reads."
                )));
            }
        }
        match row.get::<String>("generated")?.as_str() {
            "" => {
                if let Some(default) = row.get::<Option<String>>("default_expr")? {
                    parts.push(format!("default {default}"));
                }
            }
            kind @ ("s" | "v") => {
                let expression: String = row
                    .get::<Option<String>>("generated_expr")?
                    .ok_or_else(|| missing("expression of a generated column"))?;
                let storage = if kind == "s" { "stored" } else { "virtual" };
                parts.push(format!("generated always as ({expression}) {storage}"));
            }
            other => {
                return Err(AdminError::Refused(format!(
                    "The generation \"{other}\" of {table}.{name} is not one that compare_schemas reads."
                )));
            }
        }
        let key = Key {
            kind: Kind::Column,
            table: Some(label(qualify, &schema, &table)),
            name: display_ident(&name),
        };
        objects.insert(key, parts.join(" "));
    }
    Ok(())
}

/// Adds the constraints that a table has itself. Constraints that a partition gets from its parent
/// are left out, and so are the not-null constraints that PostgreSQL 18 keeps in `pg_constraint`.
fn add_constraints(
    objects: &mut BTreeMap<Key, String>,
    qualify: bool,
    rows: &[Row],
) -> Result<(), AdminError> {
    for row in rows {
        let schema: String = row.get("schema")?;
        let table: String = row.get("table")?;
        let name: String = row.get("name")?;
        let key = Key {
            kind: Kind::Constraint,
            table: Some(label(qualify, &schema, &table)),
            name: display_ident(&name),
        };
        objects.insert(key, row.get("definition")?);
    }
    Ok(())
}

/// Adds the indexes that belong to no constraint. The definition leaves out the name of the index,
/// its table and its schema.
fn add_indexes(
    objects: &mut BTreeMap<Key, String>,
    qualify: bool,
    rows: &[Row],
) -> Result<(), AdminError> {
    for row in rows {
        let schema: String = row.get("schema")?;
        let table: String = row.get("table")?;
        let name: String = row.get("name")?;
        let quoted_name: String = row.get("quoted_name")?;
        let qualified_table: String = row.get("qualified_table")?;
        let definition: String = row.get("definition")?;
        let body = index_body(&definition, &quoted_name, &qualified_table)
            .ok_or_else(|| unexpected(&format!("the index {name}")))?;
        let key = Key {
            kind: Kind::Index,
            table: Some(label(qualify, &schema, &table)),
            name: display_ident(&name),
        };
        objects.insert(key, body);
    }
    Ok(())
}

/// Adds the triggers that are not internal. The definition has neither the header nor the table,
/// and ends with `disabled` when the trigger is off.
fn add_triggers(
    objects: &mut BTreeMap<Key, String>,
    qualify: bool,
    rows: &[Row],
) -> Result<(), AdminError> {
    for row in rows {
        let schema: String = row.get("schema")?;
        let table: String = row.get("table")?;
        let name: String = row.get("name")?;
        let quoted_name: String = row.get("quoted_name")?;
        let qualified_table: String = row.get("qualified_table")?;
        let definition: String = row.get("definition")?;
        let mut body = trigger_body(&definition, &quoted_name, &qualified_table)
            .ok_or_else(|| unexpected(&format!("the trigger {name}")))?;
        if row.get::<String>("enabled")? == "D" {
            body.push_str(" disabled");
        }
        let key = Key {
            kind: Kind::Trigger,
            table: Some(label(qualify, &schema, &table)),
            name: display_ident(&name),
        };
        objects.insert(key, body);
    }
    Ok(())
}

/// Adds the row security policies: whether they are permissive, their command, roles and
/// expressions.
fn add_policies(
    objects: &mut BTreeMap<Key, String>,
    qualify: bool,
    rows: &[Row],
) -> Result<(), AdminError> {
    for row in rows {
        let schema: String = row.get("schema")?;
        let table: String = row.get("table")?;
        let name: String = row.get("name")?;
        let permissive = if row.get::<bool>("permissive")? {
            "permissive"
        } else {
            "restrictive"
        };
        let mut definition = format!(
            "as {permissive} for {} to {}",
            row.get::<String>("command")?,
            row.get::<String>("roles")?
        );
        if let Some(expression) = row.get::<Option<String>>("using_expr")? {
            definition.push_str(&format!(" using ({expression})"));
        }
        if let Some(expression) = row.get::<Option<String>>("check_expr")? {
            definition.push_str(&format!(" with check ({expression})"));
        }
        let key = Key {
            kind: Kind::Policy,
            table: Some(label(qualify, &schema, &table)),
            name: display_ident(&name),
        };
        objects.insert(key, definition);
    }
    Ok(())
}

/// Adds the functions, procedures and aggregates. Their argument types are part of the name. A
/// function or procedure is its whole definition; an aggregate is its result type.
fn add_functions(
    objects: &mut BTreeMap<Key, String>,
    qualify: bool,
    rows: &[Row],
) -> Result<(), AdminError> {
    for row in rows {
        let schema: String = row.get("schema")?;
        let name: String = row.get("name")?;
        let args: String = row.get("args")?;
        let shown = format!("{}({args})", label(qualify, &schema, &name));
        let (kind, definition) = match row.get::<String>("kind")?.as_str() {
            "f" | "w" => (Kind::Function, row.get::<Option<String>>("definition")?),
            "p" => (Kind::Procedure, row.get::<Option<String>>("definition")?),
            "a" => {
                let result: String = row
                    .get::<Option<String>>("result")?
                    .ok_or_else(|| missing("result type of an aggregate"))?;
                (Kind::Aggregate, Some(format!("returns {result}")))
            }
            other => {
                return Err(AdminError::Refused(format!(
                    "The function {shown} has the kind \"{other}\", which compare_schemas does not read."
                )));
            }
        };
        let definition = definition.ok_or_else(|| missing(&format!("definition of {shown}")))?;
        let definition = if kind == Kind::Aggregate {
            definition
        } else {
            let qualifier: String = row.get("qualifier")?;
            unqualified_function(&definition, &qualifier)
                .ok_or_else(|| unexpected(&format!("the function {shown}")))?
        };
        let key = Key {
            kind,
            table: None,
            name: shown,
        };
        objects.insert(key, definition);
    }
    Ok(())
}

/// Adds the sequences that no column owns, with their type and their limits.
fn add_sequences(
    objects: &mut BTreeMap<Key, String>,
    qualify: bool,
    rows: &[Row],
) -> Result<(), AdminError> {
    for row in rows {
        let schema: String = row.get("schema")?;
        let name: String = row.get("name")?;
        let cycle = if row.get::<bool>("cycle")? {
            "cycle"
        } else {
            "no cycle"
        };
        let definition = format!(
            "as {} start {} increment {} minvalue {} maxvalue {} {cycle}",
            row.get::<String>("type")?,
            row.get::<i64>("start")?,
            row.get::<i64>("increment")?,
            row.get::<i64>("minimum")?,
            row.get::<i64>("maximum")?,
        );
        let key = Key {
            kind: Kind::Sequence,
            table: None,
            name: label(qualify, &schema, &name),
        };
        objects.insert(key, definition);
    }
    Ok(())
}

/// Adds the enum types, domains, composite types and range types. An enum is its labels in order, a
/// domain its base type, `not null`, default and checks, a composite type its fields, and a range
/// type its subtype.
fn add_types(
    objects: &mut BTreeMap<Key, String>,
    qualify: bool,
    rows: &[Row],
) -> Result<(), AdminError> {
    for row in rows {
        let schema: String = row.get("schema")?;
        let name: String = row.get("name")?;
        let shown = label(qualify, &schema, &name);
        let (kind, definition) = match row.get::<String>("kind")?.as_str() {
            "e" => {
                let labels: Vec<String> = row
                    .get::<Option<Vec<String>>>("labels")?
                    .ok_or_else(|| missing(&format!("labels of {shown}")))?;
                let quoted: Vec<String> = labels.iter().map(|text| quote_literal(text)).collect();
                (Kind::Enum, format!("({})", quoted.join(", ")))
            }
            "d" => {
                let mut parts = vec![row.get::<String>("base")?];
                if row.get::<Option<bool>>("not_null")? == Some(true) {
                    parts.push("not null".to_owned());
                }
                if let Some(default) = row.get::<Option<String>>("default_expr")? {
                    parts.push(format!("default {default}"));
                }
                if let Some(checks) = row.get::<Option<String>>("checks")? {
                    parts.push(checks);
                }
                (Kind::Domain, parts.join(" "))
            }
            "c" => {
                let fields: String = row
                    .get::<Option<String>>("fields")?
                    .ok_or_else(|| missing(&format!("fields of {shown}")))?;
                (Kind::Composite, format!("({fields})"))
            }
            "r" => {
                let subtype: String = row
                    .get::<Option<String>>("subtype")?
                    .ok_or_else(|| missing(&format!("subtype of {shown}")))?;
                (Kind::Range, format!("of {subtype}"))
            }
            other => {
                return Err(AdminError::Refused(format!(
                    "The type {shown} has the kind \"{other}\", which compare_schemas does not read."
                )));
            }
        };
        let key = Key {
            kind,
            table: None,
            name: shown,
        };
        objects.insert(key, definition);
    }
    Ok(())
}

/// The index without its name and its table, which PostgreSQL writes with its schema:
/// `CREATE UNIQUE INDEX name ON table USING btree (id)` becomes `UNIQUE USING btree (id)`. An index
/// of a partitioned table has `ONLY` in front of its table.
fn index_body(definition: &str, name: &str, table: &str) -> Option<String> {
    [("CREATE INDEX ", ""), ("CREATE UNIQUE INDEX ", "UNIQUE ")]
        .into_iter()
        .find_map(|(start, unique)| {
            let rest = definition
                .strip_prefix(start)?
                .strip_prefix(name)?
                .strip_prefix(" ON ")?;
            let rest = rest.strip_prefix("ONLY ").unwrap_or(rest);
            let body = rest.strip_prefix(table)?.strip_prefix(' ')?;
            Some(format!("{unique}{body}"))
        })
}

/// The trigger without its header and its table, which the key names: `BEFORE INSERT FOR EACH
/// ROW EXECUTE FUNCTION trg()`.
fn trigger_body(definition: &str, name: &str, table: &str) -> Option<String> {
    ["CREATE TRIGGER ", "CREATE CONSTRAINT TRIGGER "]
        .into_iter()
        .find_map(|start| {
            let rest = definition
                .strip_prefix(start)?
                .strip_prefix(name)?
                .strip_prefix(' ')?;
            let (timing, after) = rest.split_once(format!(" ON {table} ").as_str())?;
            Some(format!("{timing} {after}"))
        })
}

/// The function or procedure without the schema before its name, which PostgreSQL writes in any
/// case: `CREATE OR REPLACE FUNCTION schema.name(` becomes `CREATE OR REPLACE FUNCTION name(`.
fn unqualified_function(definition: &str, qualifier: &str) -> Option<String> {
    ["FUNCTION", "PROCEDURE"].into_iter().find_map(|kind| {
        let rest = definition.strip_prefix(&format!("CREATE OR REPLACE {kind} {qualifier}."))?;
        Some(format!("CREATE OR REPLACE {kind} {rest}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(kind: Kind, table: Option<&str>, name: &str) -> Key {
        Key {
            kind,
            table: table.map(str::to_owned),
            name: name.to_owned(),
        }
    }

    fn structure(objects: &[(Key, &str)]) -> Structure {
        Structure {
            database: "shop".to_owned(),
            schema: None,
            objects: objects
                .iter()
                .map(|(key, definition)| (key.clone(), (*definition).to_owned()))
                .collect(),
        }
    }

    #[test]
    fn the_objects_of_a_table_on_one_side_are_not_listed_again() {
        let left = structure(&[
            (key(Kind::Table, None, "orders"), "table"),
            (key(Kind::Column, Some("orders"), "id"), "bigint not null"),
            (
                key(Kind::Index, Some("orders"), "orders_pkey"),
                "USING btree (id)",
            ),
            (
                key(Kind::View, None, "orders_view"),
                "SELECT id FROM orders;",
            ),
            (key(Kind::Table, None, "shared"), "table"),
        ]);
        let right = structure(&[(key(Kind::Table, None, "shared"), "table")]);
        assert_eq!(
            differences(&left, &right),
            vec![
                Difference::OnlyLeft(key(Kind::Table, None, "orders")),
                Difference::OnlyLeft(key(Kind::View, None, "orders_view")),
            ]
        );
    }

    #[test]
    fn differences_are_in_the_order_of_the_answer() {
        let left = structure(&[
            (key(Kind::Table, None, "a"), "table"),
            (key(Kind::Table, None, "b"), "partitioned table"),
            (key(Kind::Column, Some("b"), "x"), "integer"),
            (key(Kind::Constraint, Some("b"), "b_check"), "CHECK (x > 0)"),
            (key(Kind::View, None, "v"), "SELECT 1;"),
            (key(Kind::Function, None, "f(bigint)"), "body 1"),
            (key(Kind::Sequence, None, "s"), "as bigint"),
        ]);
        let right = structure(&[
            (key(Kind::Table, None, "b"), "table"),
            (
                key(Kind::Constraint, Some("b"), "b_check"),
                "CHECK (x >= 0)",
            ),
            (key(Kind::Index, Some("b"), "b_idx"), "USING btree (x)"),
            (key(Kind::Function, None, "f(bigint)"), "body 2"),
        ]);
        let found = differences(&left, &right);
        let names: Vec<&str> = found
            .iter()
            .map(|found| found.key().name.as_str())
            .collect();
        assert_eq!(
            names,
            ["a", "b", "x", "b_check", "b_idx", "v", "f(bigint)", "s"]
        );
        assert!(matches!(found[1], Difference::Changed { .. }));
        assert!(matches!(found[2], Difference::OnlyLeft(_)));
        assert!(matches!(found[4], Difference::OnlyRight(_)));
        assert!(matches!(found[6], Difference::Changed { .. }));
    }

    #[test]
    fn the_definitions_lose_the_schema_that_postgresql_writes_in_any_case() {
        assert_eq!(
            index_body(
                "CREATE INDEX ix_items ON sales.items USING btree (order_id)",
                "ix_items",
                "sales.items"
            )
            .as_deref(),
            Some("USING btree (order_id)")
        );
        assert_eq!(
            index_body(
                "CREATE UNIQUE INDEX \"a ON s.t\" ON ONLY \"s\".t USING btree (x)",
                "\"a ON s.t\"",
                "\"s\".t"
            )
            .as_deref(),
            Some("UNIQUE USING btree (x)")
        );
        assert_eq!(
            index_body(
                "CREATE INDEX ix ON other.items USING btree (x)",
                "ix",
                "sales.items"
            ),
            None
        );
        assert_eq!(
            trigger_body(
                "CREATE TRIGGER tr BEFORE INSERT ON sales.orders FOR EACH ROW EXECUTE FUNCTION trg()",
                "tr",
                "sales.orders"
            )
            .as_deref(),
            Some("BEFORE INSERT FOR EACH ROW EXECUTE FUNCTION trg()")
        );
        assert_eq!(
            unqualified_function(
                "CREATE OR REPLACE FUNCTION sales.order_total(a bigint)\n RETURNS bigint",
                "sales"
            )
            .as_deref(),
            Some("CREATE OR REPLACE FUNCTION order_total(a bigint)\n RETURNS bigint")
        );
        assert_eq!(
            unqualified_function("CREATE OR REPLACE FUNCTION f()", "sales"),
            None
        );
    }
}
