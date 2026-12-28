//! The server, its databases, the choices of the New database dialog and the database overview.

use postgres_types::Type;
use serde::{Deserialize, Serialize};

use super::{RelationKind, USER_SCHEMAS, iso_time, not_extension_member};
use crate::admin::databases::{LocaleProvider, VERSION_15, VERSION_16, VERSION_17, VERSION_18};
use crate::admin::error::AdminError;
use crate::postgres::{Connection, Letter, PgError, Query, Row};

/// The encodings a database can have (PostgreSQL docs, "Server Character Sets"), in the order the
/// dialog shows them. The server says which of them it knows: PostgreSQL 19 has no `MULE_INTERNAL`.
const DATABASE_ENCODINGS: [&str; 35] = [
    "UTF8",
    "SQL_ASCII",
    "LATIN1",
    "LATIN2",
    "LATIN3",
    "LATIN4",
    "LATIN5",
    "LATIN6",
    "LATIN7",
    "LATIN8",
    "LATIN9",
    "LATIN10",
    "WIN1250",
    "WIN1251",
    "WIN1252",
    "WIN1253",
    "WIN1254",
    "WIN1255",
    "WIN1256",
    "WIN1257",
    "WIN1258",
    "EUC_JP",
    "EUC_KR",
    "EUC_CN",
    "EUC_TW",
    "EUC_JIS_2004",
    "ISO_8859_5",
    "ISO_8859_6",
    "ISO_8859_7",
    "ISO_8859_8",
    "KOI8R",
    "KOI8U",
    "MULE_INTERNAL",
    "WIN866",
    "WIN874",
];

/// The locale provider of a database, as PostgreSQL 15 and later name it.
const PROVIDER: &str =
    "CASE datlocprovider WHEN 'i' THEN 'icu' WHEN 'b' THEN 'builtin' ELSE 'libc' END";

/// A server's version, role, encoding and size.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    /// `version()`.
    pub version: String,
    /// `server_version`, such as `17.2`.
    pub version_short: String,
    /// `current_user`.
    pub user: String,
    /// `current_database()`.
    pub database: String,
    /// The database encoding, such as `UTF8`.
    pub encoding: String,
    /// The session time zone.
    pub timezone: String,
    /// When the server started, as an ISO 8601 UTC text.
    pub started_at: String,
    /// `pg_database_size(current_database())`.
    pub database_size: i64,
    /// Whether the current role is a superuser.
    pub is_superuser: bool,
    /// Whether the role may run `CREATE DATABASE` (superuser or CREATEDB).
    pub can_create_database: bool,
    /// Whether the session is read-only by default.
    pub read_only: bool,
}

/// One database-level setting from `ALTER DATABASE ... SET`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseSetting {
    /// The setting name.
    pub name: String,
    /// The setting value.
    pub value: String,
}

/// A database on the server, with its settings and size.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseInfo {
    /// Database name.
    pub name: String,
    /// Size in bytes, or `null` when the role may not see it.
    pub size: Option<i64>,
    /// Owning role.
    pub owner: String,
    /// Whether this is the database of the current session.
    pub is_current: bool,
    /// Encoding, such as `UTF8`.
    pub encoding: String,
    /// Collation.
    pub collate: String,
    /// Character classification.
    pub ctype: String,
    /// Tablespace name.
    pub tablespace: String,
    /// Connection limit, or `null` for no limit.
    pub connection_limit: Option<i32>,
    /// Whether connections are allowed.
    pub allow_connections: bool,
    /// Whether this is a template.
    pub is_template: bool,
    /// The database comment.
    pub comment: Option<String>,
    /// Sessions connected to the database.
    pub sessions: i32,
    /// Whether the current role may change or drop the database.
    pub can_manage: bool,
    /// Settings set for the whole database.
    pub settings: Vec<DatabaseSetting>,
}

/// What a copy of `template1` inherits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateDefaults {
    /// Encoding.
    pub encoding: String,
    /// Collation.
    pub collate: String,
    /// Character classification.
    pub ctype: String,
    /// Locale provider: `libc`, `icu` or `builtin`.
    pub locale_provider: String,
}

/// What this server takes for a new database. The dialog offers only these, so it needs no version
/// numbers. The create checks use the same version constants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSupport {
    /// The locale providers, in the order the dialog shows them: `libc`, then `icu` when the server
    /// has ICU locales, then `builtin`. Before PostgreSQL 15 only `libc`, which the dialog does not
    /// send as a clause.
    pub locale_providers: Vec<LocaleProvider>,
    /// The builtin locales the server takes; empty before PostgreSQL 17.
    pub builtin_locales: Vec<&'static str>,
    /// Whether ICU rules can be given (PostgreSQL 16 or newer).
    pub icu_rules: bool,
    /// Whether a collation version can be given (PostgreSQL 15 or newer).
    pub collation_version: bool,
    /// Whether a copy strategy can be given (PostgreSQL 15 or newer).
    pub strategy: bool,
    /// Whether an explicit OID can be given (PostgreSQL 15 or newer).
    pub oid: bool,
}

/// The choices for the New database dialog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseCreateOptions {
    /// Tablespaces a database can use.
    pub tablespaces: Vec<String>,
    /// Encodings `CREATE DATABASE` accepts.
    pub encodings: Vec<String>,
    /// libc locales, including `C` and `POSIX`.
    pub libc_locales: Vec<String>,
    /// ICU locales; empty before PostgreSQL 15.
    pub icu_locales: Vec<String>,
    /// What a copy of `template1` inherits.
    pub template_defaults: TemplateDefaults,
    /// The options this server takes.
    pub supports: CreateSupport,
}

/// Counts shown on the database overview page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OverviewCounts {
    /// Ordinary and partitioned tables, without partitions.
    pub tables: i32,
    /// Views.
    pub views: i32,
    /// Materialized views.
    pub matviews: i32,
    /// Functions, procedures, window functions and aggregates: everything in `pg_proc` that no
    /// extension owns.
    pub functions: i32,
    /// User schemas.
    pub schemas: i32,
}

/// One of the largest relations on the database overview page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LargestRelation {
    /// Schema name.
    pub schema: String,
    /// Relation name.
    pub name: String,
    /// Relation kind.
    pub kind: RelationKind,
    /// Total size in bytes. A partitioned table counts all of its partitions.
    pub bytes: i64,
    /// Row estimate, or `null`.
    pub rows: Option<i64>,
}

/// An installed extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtensionInfo {
    /// Extension name.
    pub name: String,
    /// Installed version.
    pub version: String,
}

/// The database overview page.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseOverview {
    /// Object counts.
    pub counts: OverviewCounts,
    /// The largest tables and materialized views.
    pub largest: Vec<LargestRelation>,
    /// Buffer cache hit ratio, or `null` when no blocks were read yet.
    pub cache_hit_ratio: Option<f64>,
    /// Installed extensions.
    pub extensions: Vec<ExtensionInfo>,
}

/// Splits the `name=value` entries of `pg_db_role_setting` at the first `=`.
///
/// Settings are sorted by name, by code point; this does not depend on a locale.
pub(crate) fn parse_settings(entries: Option<&[String]>) -> Vec<DatabaseSetting> {
    let mut settings: Vec<DatabaseSetting> = entries
        .unwrap_or_default()
        .iter()
        .map(|entry| match entry.split_once('=') {
            Some((name, value)) => DatabaseSetting {
                name: name.to_owned(),
                value: value.to_owned(),
            },
            None => DatabaseSetting {
                name: entry.clone(),
                value: String::new(),
            },
        })
        .collect();
    settings.sort_by(|left, right| left.name.cmp(&right.name));
    settings
}

/// Reads the version, the role, the encoding and the size of the current database.
///
/// # Errors
/// [`AdminError`] when PostgreSQL refuses the query.
pub async fn server_info(connection: &mut Connection) -> Result<ServerInfo, AdminError> {
    let started_at = iso_time("pg_postmaster_start_time()");
    let sql = format!(
        r#"SELECT version() AS version, current_setting('server_version') AS version_short, current_user AS "user",
                current_database() AS database, pg_encoding_to_char(d.encoding) AS encoding,
                current_setting('TimeZone') AS timezone, {started_at} AS started_at,
                pg_database_size(d.oid) AS database_size,
                r.rolsuper AS is_superuser, r.rolsuper OR r.rolcreatedb AS can_create_database,
                current_setting('default_transaction_read_only')::bool AS read_only
           FROM pg_database d, pg_roles r
          WHERE d.datname = current_database() AND r.rolname = current_user"#
    );
    let row = connection.query_one(&sql, &[]).await?;
    Ok(ServerInfo {
        version: row.get("version")?,
        version_short: row.get("version_short")?,
        user: row.get("user")?,
        database: row.get("database")?,
        encoding: row.get("encoding")?,
        timezone: row.get("timezone")?,
        started_at: row.get("started_at")?,
        database_size: row.get("database_size")?,
        is_superuser: row.get("is_superuser")?,
        can_create_database: row.get("can_create_database")?,
        read_only: row.get("read_only")?,
    })
}

/// Lists databases with their settings and sizes.
///
/// By default only databases that accept connections and are not templates. `all` adds templates
/// and closed databases; `template0` is always hidden.
///
/// A database that is dropped meanwhile is no error: `pg_describe_object` looks it up the way
/// `pg_database_size` does, which refuses an unknown database since PostgreSQL 19. The rest of the
/// row uses object ids that may be gone.
///
/// # Errors
/// [`AdminError`] when PostgreSQL refuses the query.
pub async fn list_databases(
    connection: &mut Connection,
    all: bool,
) -> Result<Vec<DatabaseInfo>, AdminError> {
    let rows = connection
        .query(
            r#"SELECT d.datname AS name,
                CASE WHEN has_database_privilege(d.oid, 'CONNECT') AND pg_describe_object('pg_database'::regclass, d.oid, 0) IS NOT NULL
                     THEN pg_database_size(d.oid) END AS size,
                pg_get_userbyid(d.datdba) AS owner, d.datname = current_database() AS is_current,
                pg_encoding_to_char(d.encoding) AS encoding, d.datcollate AS collate, d.datctype AS ctype, t.spcname AS tablespace,
                CASE WHEN d.datconnlimit >= 0 THEN d.datconnlimit END AS connection_limit,
                d.datallowconn AS allow_connections, d.datistemplate AS is_template,
                shobj_description(d.oid, 'pg_database') AS comment,
                (SELECT count(*)::int FROM pg_stat_activity a WHERE a.datid = d.oid) AS sessions,
                pg_has_role(d.datdba, 'USAGE') AS can_manage,
                (SELECT s.setconfig FROM pg_db_role_setting s WHERE s.setdatabase = d.oid AND s.setrole = 0) AS settings
           FROM pg_database d JOIN pg_tablespace t ON t.oid = d.dattablespace
          WHERE d.datname <> 'template0' AND ($1 OR (d.datallowconn AND NOT d.datistemplate))
          ORDER BY d.datname"#,
            &[(&all, Type::BOOL)],
        )
        .await?;
    let databases = rows
        .iter()
        .map(database_info)
        .collect::<Result<Vec<_>, PgError>>()?;
    Ok(databases)
}

/// Reads one row of [`list_databases`].
fn database_info(row: &Row) -> Result<DatabaseInfo, PgError> {
    let settings: Option<Vec<String>> = row.get("settings")?;
    Ok(DatabaseInfo {
        name: row.get("name")?,
        size: row.get("size")?,
        owner: row.get("owner")?,
        is_current: row.get("is_current")?,
        encoding: row.get("encoding")?,
        collate: row.get("collate")?,
        ctype: row.get("ctype")?,
        tablespace: row.get("tablespace")?,
        connection_limit: row.get("connection_limit")?,
        allow_connections: row.get("allow_connections")?,
        is_template: row.get("is_template")?,
        comment: row.get("comment")?,
        sessions: row.get("sessions")?,
        can_manage: row.get("can_manage")?,
        settings: parse_settings(settings.as_deref()),
    })
}

/// Role names that can own a database, without PostgreSQL's built-in `pg_` roles.
///
/// # Errors
/// [`AdminError`] when PostgreSQL refuses the query.
pub async fn list_roles(connection: &mut Connection) -> Result<Vec<String>, AdminError> {
    let rows = connection
        .query(
            "SELECT rolname AS name FROM pg_roles WHERE rolname !~ '^pg_' ORDER BY rolname",
            &[],
        )
        .await?;
    let names = rows
        .iter()
        .map(|row| row.get::<String>("name"))
        .collect::<Result<Vec<_>, PgError>>()?;
    Ok(names)
}

/// The choices for the New database dialog.
///
/// A database can only use ICU from PostgreSQL 15 on, so there are no ICU locales before it. The
/// catalog column with the ICU locale has another name from PostgreSQL 17 on.
///
/// # Errors
/// [`AdminError`] when PostgreSQL refuses a query, or `template1` cannot be read.
pub async fn database_create_options(
    connection: &mut Connection,
) -> Result<DatabaseCreateOptions, AdminError> {
    let version_num = connection.server_version();
    let (icu_locale, provider) = if version_num >= VERSION_17 {
        ("colllocale", PROVIDER)
    } else if version_num >= VERSION_15 {
        ("colliculocale", PROVIDER)
    } else {
        ("NULL::text", "'libc'")
    };

    let tablespaces_sql =
        "SELECT spcname AS name FROM pg_tablespace WHERE spcname <> 'pg_global' ORDER BY spcname";
    let libc_sql = r#"SELECT collcollate COLLATE "C" AS locale FROM pg_collation WHERE collprovider = 'c' AND collcollate IS NOT NULL
         UNION VALUES ('C'), ('POSIX') ORDER BY locale"#;
    let icu_sql = format!(
        r#"SELECT DISTINCT {icu_locale} COLLATE "C" AS locale FROM pg_collation WHERE collprovider = 'i' AND {icu_locale} IS NOT NULL ORDER BY locale"#
    );
    let template_sql = format!(
        r#"SELECT pg_encoding_to_char(encoding) AS encoding, datcollate AS collate, datctype AS ctype, {provider} AS provider
           FROM pg_database WHERE datname = 'template1'"#
    );

    let encodings_sql =
        "SELECT name FROM unnest($1::text[]) WITH ORDINALITY AS encoding (name, place)
          WHERE pg_char_to_encoding(name) >= 0 ORDER BY place";

    let [
        tablespace_rows,
        libc_rows,
        icu_rows,
        template_rows,
        encoding_rows,
    ] = connection
        .query_all([
            Query {
                sql: tablespaces_sql,
                params: &[],
            },
            Query {
                sql: libc_sql,
                params: &[],
            },
            Query {
                sql: &icu_sql,
                params: &[],
            },
            Query {
                sql: &template_sql,
                params: &[],
            },
            Query {
                sql: encodings_sql,
                params: &[(&DATABASE_ENCODINGS.as_slice(), Type::TEXT_ARRAY)],
            },
        ])
        .await?;

    let tablespaces = tablespace_rows
        .iter()
        .map(|row| row.get::<String>("name"))
        .collect::<Result<Vec<_>, PgError>>()?;
    let libc_locales = locale_rows(&libc_rows)?;
    let icu_locales = locale_rows(&icu_rows)?;
    let defaults = template_rows.first().ok_or_else(|| {
        AdminError::NotFound("Could not read the defaults of template1".to_owned())
    })?;
    let mut locale_providers = vec![LocaleProvider::Libc];
    let mut builtin_locales = Vec::new();
    if version_num >= VERSION_15 && !icu_locales.is_empty() {
        locale_providers.push(LocaleProvider::Icu);
    }
    if version_num >= VERSION_17 {
        locale_providers.push(LocaleProvider::Builtin);
        builtin_locales.extend(["C", "C.UTF-8"]);
    }
    if version_num >= VERSION_18 {
        builtin_locales.push("PG_UNICODE_FAST");
    }
    Ok(DatabaseCreateOptions {
        tablespaces,
        encodings: encoding_rows
            .iter()
            .map(|row| row.get::<String>("name"))
            .collect::<Result<_, PgError>>()?,
        libc_locales,
        icu_locales,
        template_defaults: TemplateDefaults {
            encoding: defaults.get("encoding")?,
            collate: defaults.get("collate")?,
            ctype: defaults.get("ctype")?,
            locale_provider: defaults.get("provider")?,
        },
        supports: CreateSupport {
            locale_providers,
            builtin_locales,
            icu_rules: version_num >= VERSION_16,
            collation_version: version_num >= VERSION_15,
            strategy: version_num >= VERSION_15,
            oid: version_num >= VERSION_15,
        },
    })
}

/// The `locale` column of a locale query, in the order the query sorted it.
fn locale_rows(rows: &[Row]) -> Result<Vec<String>, PgError> {
    rows.iter().map(|row| row.get::<String>("locale")).collect()
}

/// Counts, the largest relations, the cache hit ratio and the extensions of the current database.
///
/// # Errors
/// [`AdminError`] when PostgreSQL refuses a query.
pub async fn database_overview(
    connection: &mut Connection,
) -> Result<DatabaseOverview, AdminError> {
    let functions = not_extension_member("p.oid", "pg_proc");
    let relations = not_extension_member("c.oid", "pg_class");
    let counts_sql = format!(
        r#"SELECT r.*,
               (SELECT count(*)::int FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
                 WHERE {USER_SCHEMAS} AND {functions}) AS functions,
               (SELECT count(*)::int FROM pg_namespace n WHERE {USER_SCHEMAS}) AS schemas
          FROM (SELECT count(*) FILTER (WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition)::int AS tables,
                       count(*) FILTER (WHERE c.relkind = 'v')::int AS views,
                       count(*) FILTER (WHERE c.relkind = 'm')::int AS matviews
                  FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE {USER_SCHEMAS} AND {relations}) r"#
    );
    let largest_sql = format!(
        r#"SELECT n.nspname AS schema, c.relname AS name, c.relkind AS kind,
                -- a table that is dropped meanwhile has no size
                coalesce(CASE WHEN c.relkind = 'p' THEN t.bytes ELSE pg_total_relation_size(c.oid) END, 0) AS bytes,
                CASE WHEN c.relkind = 'p' THEN t.rows
                     WHEN c.reltuples >= 0 THEN c.reltuples::bigint END AS rows
           FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
           -- a partitioned table counts with all of its partitions (which are not listed on their own)
           CROSS JOIN LATERAL (
             -- a partition that was never analyzed has no row estimate (-1); none of them gives NULL
             SELECT coalesce(sum(pg_total_relation_size(p.relid)), 0)::bigint AS bytes,
                    (sum(pc.reltuples) FILTER (WHERE pc.reltuples >= 0))::bigint AS rows
               FROM pg_partition_tree(c.oid) p JOIN pg_class pc ON pc.oid = p.relid WHERE p.isleaf
           ) t
          WHERE c.relkind IN ('r', 'p', 'm') AND NOT c.relispartition AND {USER_SCHEMAS}
          ORDER BY bytes DESC
          LIMIT 8"#
    );
    let cache_sql =
        "SELECT round(100.0 * blks_hit / nullif(blks_hit + blks_read, 0), 2)::float8 AS ratio
           FROM pg_stat_database WHERE datname = current_database()";
    let extensions_sql =
        "SELECT extname AS name, extversion AS version FROM pg_extension ORDER BY extname";

    let [count_rows, largest_rows, cache_rows, extension_rows] = connection
        .query_all([
            Query {
                sql: &counts_sql,
                params: &[],
            },
            Query {
                sql: &largest_sql,
                params: &[],
            },
            Query {
                sql: cache_sql,
                params: &[],
            },
            Query {
                sql: extensions_sql,
                params: &[],
            },
        ])
        .await?;

    let count_row = count_rows.first().ok_or(PgError::NoRow)?;
    let counts = OverviewCounts {
        tables: count_row.get("tables")?,
        views: count_row.get("views")?,
        matviews: count_row.get("matviews")?,
        functions: count_row.get("functions")?,
        schemas: count_row.get("schemas")?,
    };
    let largest = largest_rows
        .iter()
        .map(largest_relation)
        .collect::<Result<Vec<_>, PgError>>()?;
    let cache_hit_ratio = match cache_rows.first() {
        Some(row) => row.get::<Option<f64>>("ratio")?,
        None => None,
    };
    let extensions = extension_rows
        .iter()
        .map(|row| {
            Ok::<_, PgError>(ExtensionInfo {
                name: row.get("name")?,
                version: row.get("version")?,
            })
        })
        .collect::<Result<Vec<_>, PgError>>()?;

    Ok(DatabaseOverview {
        counts,
        largest,
        cache_hit_ratio,
        extensions,
    })
}

/// Reads one row of the largest relations of [`database_overview`].
fn largest_relation(row: &Row) -> Result<LargestRelation, PgError> {
    Ok(LargestRelation {
        schema: row.get("schema")?,
        name: row.get("name")?,
        kind: row.get::<Letter<RelationKind>>("kind")?.0,
        bytes: row.get("bytes")?,
        rows: row.get("rows")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_settings_at_the_first_equals_and_sorts() {
        let entries = vec![
            "timezone=UTC".to_owned(),
            "search_path=public, extensions".to_owned(),
            "flag".to_owned(),
            "a=b=c".to_owned(),
        ];
        let settings = parse_settings(Some(&entries));
        assert_eq!(
            settings,
            vec![
                DatabaseSetting {
                    name: "a".to_owned(),
                    value: "b=c".to_owned()
                },
                DatabaseSetting {
                    name: "flag".to_owned(),
                    value: String::new()
                },
                DatabaseSetting {
                    name: "search_path".to_owned(),
                    value: "public, extensions".to_owned()
                },
                DatabaseSetting {
                    name: "timezone".to_owned(),
                    value: "UTC".to_owned()
                },
            ]
        );
        assert!(parse_settings(None).is_empty());
    }
}
