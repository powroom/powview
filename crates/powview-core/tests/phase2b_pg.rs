//! PostgreSQL integration tests for Phase 2B (introspection, diagram, health,
//! activity).
//!
//! Set `POWVIEW_TEST_DATABASE_URL` to a superuser connection on a disposable
//! database. The tests create and drop schemas named `p2b_*`; they never touch
//! `public`. Without the variable every test skips, so `cargo test
//! -p powview-core` stays green on a machine without PostgreSQL.
//!
//! The health test needs `pg_stat_statements` preloaded:
//!
//! ```text
//! docker run -d --name p2b-pg -p 127.0.0.1:55434:5432 \
//!   -e POSTGRES_USER=demo -e POSTGRES_PASSWORD=demo -e POSTGRES_DB=shop \
//!   postgres:17-alpine -c shared_preload_libraries=pg_stat_statements
//! POWVIEW_TEST_DATABASE_URL=postgres://demo:demo@127.0.0.1:55434/shop \
//!   cargo test -p powview-core --test phase2b_pg
//! ```

use std::time::Duration;

use powview_core::activity::list_activity;
use powview_core::diagram::schema_diagram;
use powview_core::health::{StatementsStatus, get_database_health};
use powview_core::introspect::{
    ConstraintKind, FunctionKind, RelationKind, RowIdentity, TypeKind, get_completion_schema,
    get_database_create_options, get_database_overview, get_function_definition, get_relation_ddl,
    get_relation_details, get_server_info, get_type_definition, list_all_databases,
    list_all_relations, list_databases, list_roles, list_schema_objects, list_schemas,
    server_version_num,
};
use powview_core::literal::quote_ident;
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{Connection, PgConnection};

fn database_url() -> Option<String> {
    match std::env::var("POWVIEW_TEST_DATABASE_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ => {
            eprintln!(
                "skipping: set POWVIEW_TEST_DATABASE_URL to run the PostgreSQL integration tests"
            );
            None
        }
    }
}

async fn connect() -> Option<PgPool> {
    let url = database_url()?;
    Some(
        PgPoolOptions::new()
            .max_connections(4)
            .connect(&url)
            .await
            .expect("connects to POWVIEW_TEST_DATABASE_URL"),
    )
}

async fn run(pool: &PgPool, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap_or_else(|error| panic!("{error}\n{sql}"));
}

async fn run_script(pool: &PgPool, script: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(script))
        .execute(pool)
        .await
        .unwrap_or_else(|error| panic!("{error}\n{script}"));
}

fn schema_name(suffix: &str) -> String {
    format!("p2b_{}_{suffix}", std::process::id())
}

#[tokio::test]
async fn server_and_database_lists_match_the_reference() {
    let Some(pool) = connect().await else {
        return;
    };

    let server = get_server_info(&pool).await.expect("server info");
    // Verified fixtures are PostgreSQL 16 and 17; fail loudly anywhere else
    // so a new major gets conscious verification instead of silent passing.
    assert!(
        server.version.starts_with("PostgreSQL 16") || server.version.starts_with("PostgreSQL 17"),
        "{}",
        server.version
    );
    assert_eq!(server.user, "demo");
    assert_eq!(server.database, "shop");
    assert_eq!(server.encoding, "UTF8");
    assert!(!server.timezone.is_empty());
    assert!(!server.started_at.is_empty());
    assert!(server.database_size > 0);
    assert!(server.is_superuser);
    assert!(server.can_create_db);
    assert!(!server.read_only);

    let version = server_version_num(&pool).await.expect("version");
    assert!(version >= 160_000, "{version}");

    let roles = list_roles(&pool).await.expect("roles");
    assert!(roles.iter().any(|role| role == "demo"));
    assert!(!roles.iter().any(|role| role.starts_with("pg_")));

    // A database setting exercises pg_db_role_setting and parse_settings.
    run(&pool, "ALTER DATABASE shop SET TimeZone = 'UTC'").await;
    let default_databases = list_databases(&pool, false).await.expect("databases");
    let shop = default_databases
        .iter()
        .find(|database| database.name == "shop")
        .expect("shop is listed");
    assert_eq!(shop.owner, "demo");
    assert!(shop.is_current);
    assert_eq!(shop.encoding, "UTF8");
    assert_eq!(shop.tablespace, "pg_default");
    assert!(shop.size.unwrap_or_default() > 0);
    assert!(shop.allow_connections);
    assert!(!shop.is_template);
    assert!(shop.can_manage);
    assert!(
        shop.settings
            .iter()
            .any(|setting| setting.name.eq_ignore_ascii_case("timezone") && setting.value == "UTC"),
        "{:?}",
        shop.settings
    );
    assert!(
        !default_databases
            .iter()
            .any(|database| database.name == "template1")
    );
    run(&pool, "ALTER DATABASE shop RESET TimeZone").await;

    let all_databases = list_all_databases(&pool).await.expect("all databases");
    assert!(
        all_databases
            .iter()
            .any(|database| database.name == "template1")
    );
    assert!(
        !all_databases
            .iter()
            .any(|database| database.name == "template0")
    );

    let options = get_database_create_options(&pool)
        .await
        .expect("create options");
    assert_eq!(options.version_num, version);
    assert!(options.tablespaces.iter().any(|name| name == "pg_default"));
    assert_eq!(options.encodings.len(), 35);
    assert_eq!(options.encodings[0], "UTF8");
    assert!(options.libc_locales.iter().any(|locale| locale == "C"));
    assert!(options.libc_locales.iter().any(|locale| locale == "POSIX"));
    let mut libc = options.libc_locales.clone();
    libc.sort();
    assert_eq!(libc, options.libc_locales);
    let mut icu = options.icu_locales.clone();
    icu.sort();
    assert_eq!(icu, options.icu_locales);
    assert_eq!(options.template_defaults.encoding, "UTF8");
    assert!(
        ["libc", "icu", "builtin"].contains(&options.template_defaults.locale_provider.as_str())
    );

    let schemas = list_schemas(&pool).await.expect("schemas");
    assert_eq!(schemas[0].name, "public");
    assert!(
        schemas
            .iter()
            .any(|schema| schema.name == "pg_catalog" && schema.is_system)
    );

    let overview = get_database_overview(&pool).await.expect("overview");
    assert!(overview.counts.schemas >= 1);
    assert!(
        overview
            .extensions
            .iter()
            .any(|extension| extension.name == "plpgsql")
    );
    if let Some(ratio) = overview.cache_hit_ratio {
        assert!((0.0..=100.0).contains(&ratio), "{ratio}");
    }
}

#[tokio::test]
async fn catalog_objects_details_and_ddl_match_the_reference() {
    let Some(pool) = connect().await else {
        return;
    };
    let schema = schema_name("intro");
    let quoted = quote_ident(&schema);
    let script = format!(
        r#"
DROP SCHEMA IF EXISTS {quoted} CASCADE;
CREATE SCHEMA {quoted};
COMMENT ON SCHEMA {quoted} IS 'p2b schema';
CREATE TYPE {quoted}.status AS ENUM ('new','done');
CREATE DOMAIN {quoted}.positive AS integer CHECK (VALUE > 0);
CREATE TYPE {quoted}.pair AS (a integer, b text);
CREATE TYPE {quoted}.span AS RANGE (SUBTYPE = int4);
CREATE TABLE {quoted}.items (
  id serial PRIMARY KEY,
  name text NOT NULL UNIQUE,
  status {quoted}.status NOT NULL DEFAULT 'new',
  price numeric(12,2),
  qty {quoted}.positive,
  tags text[],
  pair {quoted}.pair,
  span {quoted}.span,
  parent_id integer REFERENCES {quoted}.items(id)
);
COMMENT ON TABLE {quoted}.items IS 'items comment';
COMMENT ON COLUMN {quoted}.items.name IS 'item name';
CREATE INDEX items_price_idx ON {quoted}.items (price);
CREATE INDEX items_lower_name_idx ON {quoted}.items (lower(name));
CREATE FUNCTION {quoted}.add_one(i integer) RETURNS integer LANGUAGE sql AS $$ SELECT i + 1 $$;
CREATE PROCEDURE {quoted}.noop() LANGUAGE plpgsql AS $$ BEGIN END $$;
CREATE AGGREGATE {quoted}.my_sum(integer) (SFUNC = int4pl, STYPE = integer);
CREATE SEQUENCE {quoted}.item_seq;
CREATE VIEW {quoted}.items_view AS SELECT id, name FROM {quoted}.items;
COMMENT ON VIEW {quoted}.items_view IS 'view comment';
CREATE MATERIALIZED VIEW {quoted}.items_mat AS SELECT count(*) AS n FROM {quoted}.items;
CREATE TABLE {quoted}.measurements (id integer, at date) PARTITION BY RANGE (at);
CREATE TABLE {quoted}.measurements_2026 PARTITION OF {quoted}.measurements
  FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
CREATE FUNCTION {quoted}.touch() RETURNS trigger LANGUAGE plpgsql AS
  $$ BEGIN NEW.name := NEW.name; RETURN NEW; END $$;
CREATE TRIGGER items_touch BEFORE UPDATE ON {quoted}.items
  FOR EACH ROW EXECUTE FUNCTION {quoted}.touch();
CREATE TABLE {quoted}.logs (id integer, note text);
INSERT INTO {quoted}.items(name) VALUES ('one'),('two');
ANALYZE {quoted}.items;
"#
    );
    run_script(&pool, &script).await;

    let schemas = list_schemas(&pool).await.expect("schemas");
    let info = schemas
        .iter()
        .find(|entry| entry.name == schema)
        .expect("schema is listed");
    assert_eq!(info.owner, "demo");
    assert_eq!(info.comment.as_deref(), Some("p2b schema"));
    assert!(!info.is_system);
    assert_eq!(info.relation_count, 6);

    let objects = list_schema_objects(&pool, &schema)
        .await
        .expect("schema objects");
    let items = objects
        .relations
        .iter()
        .find(|relation| relation.name == "items")
        .expect("items relation");
    assert_eq!(items.kind, RelationKind::R);
    assert!(!items.is_partition);
    assert_eq!(items.comment.as_deref(), Some("items comment"));
    let measurements = objects
        .relations
        .iter()
        .find(|relation| relation.name == "measurements")
        .expect("measurements relation");
    assert_eq!(measurements.kind, RelationKind::P);
    let partition = objects
        .relations
        .iter()
        .find(|relation| relation.name == "measurements_2026")
        .expect("partition relation");
    assert!(partition.is_partition);
    assert_eq!(
        partition
            .partition_of
            .as_ref()
            .and_then(|name| name.as_deref()),
        Some("measurements")
    );
    let view = objects
        .relations
        .iter()
        .find(|relation| relation.name == "items_view")
        .expect("view relation");
    assert_eq!(view.kind, RelationKind::V);
    let matview = objects
        .relations
        .iter()
        .find(|relation| relation.name == "items_mat")
        .expect("matview relation");
    assert_eq!(matview.kind, RelationKind::M);

    let add_one = objects
        .functions
        .iter()
        .find(|function| function.name == "add_one")
        .expect("add_one function");
    assert_eq!(add_one.kind, FunctionKind::F);
    assert_eq!(add_one.language, "sql");
    assert_eq!(add_one.args, "i integer");
    assert_eq!(add_one.result.as_deref(), Some("integer"));
    let noop = objects
        .functions
        .iter()
        .find(|function| function.name == "noop")
        .expect("noop procedure");
    assert_eq!(noop.kind, FunctionKind::P);
    let aggregate = objects
        .functions
        .iter()
        .find(|function| function.name == "my_sum")
        .expect("my_sum aggregate");
    assert_eq!(aggregate.kind, FunctionKind::A);

    assert!(
        objects
            .sequences
            .iter()
            .any(|sequence| sequence.name == "item_seq")
    );
    let status_type = objects
        .types
        .iter()
        .find(|entry| entry.name == "status")
        .expect("status type");
    assert_eq!(status_type.kind, TypeKind::E);
    assert_eq!(
        status_type.labels.as_deref(),
        Some(["new".to_owned(), "done".to_owned()].as_slice())
    );
    assert_eq!(
        objects
            .types
            .iter()
            .find(|entry| entry.name == "positive")
            .expect("positive domain")
            .kind,
        TypeKind::D
    );
    assert_eq!(
        objects
            .types
            .iter()
            .find(|entry| entry.name == "pair")
            .expect("pair composite")
            .kind,
        TypeKind::C
    );
    assert_eq!(
        objects
            .types
            .iter()
            .find(|entry| entry.name == "span")
            .expect("span range")
            .kind,
        TypeKind::R
    );

    let all = list_all_relations(&pool).await.expect("all relations");
    assert!(
        all.iter()
            .any(|relation| relation.schema == schema && relation.name == "items")
    );
    assert!(all.iter().any(|relation| relation.schema == schema
        && relation.name == "measurements_2026"
        && relation.is_partition));
    assert!(
        all.iter()
            .filter(|relation| relation.schema == schema)
            .all(|relation| relation.partition_of.is_none())
    );

    let details = get_relation_details(&pool, &schema, "items")
        .await
        .expect("items details");
    assert_eq!(details.kind, RelationKind::R);
    assert_eq!(details.owner, "demo");
    assert_eq!(details.comment.as_deref(), Some("items comment"));
    assert_eq!(details.row_identity, RowIdentity::Pk);
    assert!(details.editable);
    assert_eq!(details.primary_key, vec!["id"]);
    assert!(details.table_bytes > 0);
    assert!(details.index_bytes > 0);
    assert!(details.total_bytes >= details.table_bytes + details.index_bytes);
    assert!(details.stats.is_some());
    assert_eq!(details.referenced_by.len(), 1);
    assert_eq!(details.referenced_by[0].table, "items");
    assert_eq!(details.referenced_by[0].columns, vec!["parent_id"]);
    assert_eq!(details.referenced_by[0].ref_columns, vec!["id"]);
    assert_eq!(details.triggers.len(), 1);
    assert_eq!(details.triggers[0].name, "items_touch");
    assert!(details.triggers[0].enabled);

    let id = details
        .columns
        .iter()
        .find(|column| column.name == "id")
        .expect("id column");
    assert!(id.is_primary_key);
    assert!(!id.nullable);
    assert_eq!(id.udt_name, "int4");
    assert!(id.default_value.is_some());

    let name = details
        .columns
        .iter()
        .find(|column| column.name == "name")
        .expect("name column");
    assert!(name.is_unique);
    assert_eq!(name.comment.as_deref(), Some("item name"));

    let status = details
        .columns
        .iter()
        .find(|column| column.name == "status")
        .expect("status column");
    assert_eq!(
        status.enum_values.as_deref(),
        Some(["new".to_owned(), "done".to_owned()].as_slice())
    );

    let tags = details
        .columns
        .iter()
        .find(|column| column.name == "tags")
        .expect("tags column");
    assert_eq!(tags.udt_name, "text[]");

    let parent = details
        .columns
        .iter()
        .find(|column| column.name == "parent_id")
        .expect("parent_id column");
    let foreign_key = parent.foreign_key.as_ref().expect("foreign key");
    assert_eq!(foreign_key.schema, schema);
    assert_eq!(foreign_key.table, "items");
    assert_eq!(foreign_key.column, "id");

    let primary = details
        .constraints
        .iter()
        .find(|constraint| constraint.kind == ConstraintKind::P)
        .expect("primary key");
    assert_eq!(primary.name, "items_pkey");
    assert_eq!(primary.columns, vec!["id"]);
    let unique = details
        .constraints
        .iter()
        .find(|constraint| constraint.kind == ConstraintKind::U)
        .expect("unique constraint");
    assert_eq!(unique.columns, vec!["name"]);
    let foreign = details
        .constraints
        .iter()
        .find(|constraint| constraint.kind == ConstraintKind::F)
        .expect("foreign key constraint");
    assert_eq!(foreign.ref_table.as_deref(), Some("items"));
    assert_eq!(
        foreign.ref_columns.as_deref(),
        Some(["id".to_owned()].as_slice())
    );

    let price_index = details
        .indexes
        .iter()
        .find(|index| index.name == "items_price_idx")
        .expect("price index");
    assert!(!price_index.is_constraint);
    assert!(!price_index.is_primary);
    assert!(price_index.size > 0);
    assert_eq!(price_index.columns, vec!["price"]);
    let expression_index = details
        .indexes
        .iter()
        .find(|index| index.name == "items_lower_name_idx")
        .expect("expression index");
    assert_eq!(expression_index.columns, vec!["lower(name)"]);

    let ddl = get_relation_ddl(&pool, &schema, "items")
        .await
        .expect("items ddl");
    assert!(
        ddl.starts_with(&format!("CREATE TABLE {quoted}.\"items\" (\n")),
        "{ddl}"
    );
    assert!(ddl.contains("  \"id\" integer DEFAULT nextval("), "{ddl}");
    assert!(
        ddl.contains("CONSTRAINT \"items_pkey\" PRIMARY KEY (id)"),
        "{ddl}"
    );
    assert!(
        ddl.contains("CONSTRAINT \"items_name_key\" UNIQUE (name)"),
        "{ddl}"
    );
    assert!(
        ddl.contains("CONSTRAINT \"items_parent_id_fkey\" FOREIGN KEY (parent_id)"),
        "{ddl}"
    );
    assert!(ddl.contains("items_price_idx"), "{ddl}");
    assert!(ddl.contains("items_lower_name_idx"), "{ddl}");
    assert!(ddl.contains("CREATE TRIGGER items_touch"), "{ddl}");
    assert!(
        ddl.contains(&format!(
            "COMMENT ON TABLE {quoted}.\"items\" IS 'items comment';"
        )),
        "{ddl}"
    );
    assert!(
        ddl.contains(&format!(
            "COMMENT ON COLUMN {quoted}.\"items\".\"name\" IS 'item name';"
        )),
        "{ddl}"
    );
    assert!(ddl.ends_with('\n'), "{ddl}");

    let view_ddl = get_relation_ddl(&pool, &schema, "items_view")
        .await
        .expect("view ddl");
    assert!(
        view_ddl.starts_with(&format!(
            "CREATE OR REPLACE VIEW {quoted}.\"items_view\" AS\n"
        )),
        "{view_ddl}"
    );
    assert!(view_ddl.ends_with(";\n"), "{view_ddl}");
    assert!(
        view_ddl.contains(&format!(
            "COMMENT ON VIEW {quoted}.\"items_view\" IS 'view comment';"
        )),
        "{view_ddl}"
    );

    let matview_ddl = get_relation_ddl(&pool, &schema, "items_mat")
        .await
        .expect("matview ddl");
    assert!(
        matview_ddl.starts_with(&format!(
            "CREATE MATERIALIZED VIEW {quoted}.\"items_mat\" AS\n"
        )),
        "{matview_ddl}"
    );
    assert!(matview_ddl.contains("WITH DATA;"), "{matview_ddl}");

    let partition_ddl = get_relation_ddl(&pool, &schema, "measurements_2026")
        .await
        .expect("partition ddl");
    assert!(
        partition_ddl.starts_with(&format!(
            "CREATE TABLE {quoted}.\"measurements_2026\" PARTITION OF "
        )),
        "{partition_ddl}"
    );
    assert!(
        partition_ddl.contains("FOR VALUES FROM ('2026-01-01') TO ('2027-01-01')"),
        "{partition_ddl}"
    );

    let logs = get_relation_details(&pool, &schema, "logs")
        .await
        .expect("logs details");
    assert!(logs.primary_key.is_empty());
    assert_eq!(logs.row_identity, RowIdentity::Ctid);
    assert!(logs.editable);

    let view = get_relation_details(&pool, &schema, "items_view")
        .await
        .expect("view details");
    assert_eq!(view.row_identity, RowIdentity::NoIdentity);
    assert!(!view.editable);

    let function = objects
        .functions
        .iter()
        .find(|function| function.name == "add_one")
        .expect("add_one");
    let function_ddl = get_function_definition(&pool, function.oid)
        .await
        .expect("function definition");
    assert!(
        function_ddl.starts_with("CREATE OR REPLACE FUNCTION "),
        "{function_ddl}"
    );
    assert!(function_ddl.contains("add_one"), "{function_ddl}");
    assert!(function_ddl.ends_with(";\n"), "{function_ddl}");

    let aggregate_ddl = get_function_definition(&pool, aggregate.oid)
        .await
        .expect("aggregate definition");
    assert!(
        aggregate_ddl.starts_with(&format!("-- Aggregate {schema}.my_sum(")),
        "{aggregate_ddl}"
    );
    assert!(
        aggregate_ddl.contains("Definition is not available via pg_get_functiondef."),
        "{aggregate_ddl}"
    );

    let enum_ddl = get_type_definition(&pool, status_type.oid)
        .await
        .expect("enum definition");
    assert_eq!(
        enum_ddl,
        format!("CREATE TYPE {quoted}.\"status\" AS ENUM (\n  'new',\n  'done'\n);\n")
    );
    let domain_type = objects
        .types
        .iter()
        .find(|entry| entry.name == "positive")
        .expect("positive domain");
    let domain_ddl = get_type_definition(&pool, domain_type.oid)
        .await
        .expect("domain definition");
    assert!(
        domain_ddl.starts_with(&format!("CREATE DOMAIN {quoted}.\"positive\" AS integer\n")),
        "{domain_ddl}"
    );
    assert!(domain_ddl.contains("CHECK"), "{domain_ddl}");
    let composite_type = objects
        .types
        .iter()
        .find(|entry| entry.name == "pair")
        .expect("pair composite");
    let composite_ddl = get_type_definition(&pool, composite_type.oid)
        .await
        .expect("composite definition");
    assert_eq!(
        composite_ddl,
        format!("CREATE TYPE {quoted}.\"pair\" AS (\n  a integer,\n  b text\n);\n")
    );
    let range_type = objects
        .types
        .iter()
        .find(|entry| entry.name == "span")
        .expect("span range");
    let range_ddl = get_type_definition(&pool, range_type.oid)
        .await
        .expect("range definition");
    assert_eq!(
        range_ddl,
        format!("CREATE TYPE {quoted}.\"span\" AS RANGE (SUBTYPE = integer);\n")
    );

    let completion = get_completion_schema(&pool).await.expect("completion");
    assert!(completion.schemas.iter().any(|entry| entry == &schema));
    let completion_items = completion
        .tables
        .iter()
        .find(|table| table.schema == schema && table.name == "items")
        .expect("items in completion");
    assert_eq!(
        completion_items.columns,
        vec![
            "id",
            "name",
            "status",
            "price",
            "qty",
            "tags",
            "pair",
            "span",
            "parent_id"
        ]
    );

    let error = get_relation_details(&pool, "nope", "nope")
        .await
        .expect_err("missing relation");
    assert_eq!(error.to_string(), "Relation nope.nope does not exist");
    let error = get_function_definition(&pool, 1)
        .await
        .expect_err("missing function");
    assert_eq!(error.to_string(), "Function not found");
    let error = get_type_definition(&pool, 1)
        .await
        .expect_err("missing type");
    assert_eq!(error.to_string(), "Type not found");

    run(&pool, &format!("DROP SCHEMA {quoted} CASCADE")).await;
}

#[tokio::test]
async fn diagram_reads_tables_columns_and_foreign_keys() {
    let Some(pool) = connect().await else {
        return;
    };
    let schema = schema_name("diagram");
    let other = schema_name("diagram_other");
    let quoted = quote_ident(&schema);
    let other_quoted = quote_ident(&other);
    let script = format!(
        r#"
DROP SCHEMA IF EXISTS {quoted} CASCADE;
DROP SCHEMA IF EXISTS {other_quoted} CASCADE;
CREATE SCHEMA {quoted};
CREATE SCHEMA {other_quoted};
CREATE TABLE {other_quoted}.people (id integer PRIMARY KEY, name text);
CREATE TABLE {quoted}.authors (id integer PRIMARY KEY, name text NOT NULL);
CREATE TABLE {quoted}.books (
  id integer PRIMARY KEY,
  author_id integer REFERENCES {quoted}.authors(id),
  person_id integer REFERENCES {other_quoted}.people(id),
  title text
);
CREATE VIEW {quoted}.book_titles AS SELECT id, title FROM {quoted}.books;
CREATE TABLE {quoted}.events (id integer, at date) PARTITION BY RANGE (at);
CREATE TABLE {quoted}.events_2026 PARTITION OF {quoted}.events
  FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
ANALYZE {quoted}.authors;
ANALYZE {quoted}.books;
"#
    );
    run_script(&pool, &script).await;

    let diagram = schema_diagram(&pool, &schema).await.expect("diagram");
    assert_eq!(diagram.schema, schema);
    assert!(!diagram.truncated);
    let names: Vec<&str> = diagram
        .tables
        .iter()
        .map(|table| table.name.as_str())
        .collect();
    assert_eq!(names, vec!["authors", "book_titles", "books", "events"]);
    assert!(!names.contains(&"events_2026"));

    let authors = diagram
        .tables
        .iter()
        .find(|table| table.name == "authors")
        .expect("authors table");
    assert_eq!(authors.kind, RelationKind::R);
    assert_eq!(authors.columns.len(), 2);
    assert_eq!(authors.columns[0].name, "id");
    assert_eq!(authors.columns[0].type_name, "integer");
    assert!(!authors.columns[0].nullable);
    assert!(authors.columns[0].is_primary_key);
    assert!(!authors.columns[0].is_foreign_key);
    assert_eq!(authors.columns[1].name, "name");
    assert!(!authors.columns[1].nullable);

    let books = diagram
        .tables
        .iter()
        .find(|table| table.name == "books")
        .expect("books table");
    let author_id = books
        .columns
        .iter()
        .find(|column| column.name == "author_id")
        .expect("author_id column");
    assert!(author_id.is_foreign_key);
    assert!(!author_id.is_primary_key);

    assert_eq!(diagram.foreign_keys.len(), 2);
    let authors_fk = diagram
        .foreign_keys
        .iter()
        .find(|foreign_key| foreign_key.name == "books_author_id_fkey")
        .expect("authors foreign key");
    assert_eq!(authors_fk.from_table, "books");
    assert_eq!(authors_fk.from_columns, vec!["author_id"]);
    assert_eq!(authors_fk.to_schema, schema);
    assert_eq!(authors_fk.to_table, "authors");
    assert_eq!(authors_fk.to_columns, vec!["id"]);
    let people_fk = diagram
        .foreign_keys
        .iter()
        .find(|foreign_key| foreign_key.name == "books_person_id_fkey")
        .expect("people foreign key");
    assert_eq!(people_fk.to_schema, other);
    assert_eq!(people_fk.to_table, "people");

    run(&pool, &format!("DROP SCHEMA {quoted} CASCADE")).await;
    run(&pool, &format!("DROP SCHEMA {other_quoted} CASCADE")).await;
}

#[tokio::test]
async fn health_reports_statistics_and_missing_extensions() {
    let Some(pool) = connect().await else {
        return;
    };
    run(&pool, "CREATE EXTENSION IF NOT EXISTS pg_stat_statements").await;

    let schema = schema_name("health");
    let quoted = quote_ident(&schema);
    let script = format!(
        r#"
DROP SCHEMA IF EXISTS {quoted} CASCADE;
CREATE SCHEMA {quoted};
CREATE TABLE {quoted}.unused (id integer PRIMARY KEY, note text);
CREATE INDEX unused_note_idx ON {quoted}.unused (note);
CREATE TABLE {quoted}.vacuum_test (id integer);
ALTER TABLE {quoted}.vacuum_test SET (autovacuum_enabled = false);
INSERT INTO {quoted}.vacuum_test SELECT generate_series(1, 2000);
DELETE FROM {quoted}.vacuum_test WHERE id <= 1500;
CREATE TABLE {quoted}.full_reads (id integer, pad text);
INSERT INTO {quoted}.full_reads SELECT g, 'x' FROM generate_series(1, 10000) g;
ANALYZE {quoted}.full_reads;
"#
    );
    run_script(&pool, &script).await;
    for _ in 0..60 {
        run(&pool, &format!("SELECT count(*) FROM {quoted}.full_reads")).await;
    }
    // Statistics are collected asynchronously; force a flush and retry until
    // both sections have caught up.
    let mut report = None;
    for _ in 0..30 {
        run(&pool, "SELECT pg_stat_force_next_flush()").await;
        let health = get_database_health(&pool).await.expect("health");
        let has_vacuum = health
            .vacuum
            .iter()
            .any(|row| row.schema == schema && row.table == "vacuum_test");
        let has_full_reads = health
            .full_reads
            .iter()
            .any(|row| row.schema == schema && row.table == "full_reads");
        if has_vacuum && has_full_reads {
            report = Some(health);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let health = report.expect("statistics caught up");

    assert!(
        health
            .stats_since
            .as_deref()
            .is_none_or(|value| value.len() == 24 && value.ends_with('Z')),
        "{:?}",
        health.stats_since
    );
    assert_eq!(health.statements.status, StatementsStatus::Ok);
    assert_eq!(health.statements.message, None);
    assert!(!health.statements.rows.is_empty());
    assert!(health.statements.rows.iter().all(|row| row.share >= 0.0));

    let unused = health
        .unused_indexes
        .iter()
        .find(|index| index.schema == schema && index.index == "unused_note_idx")
        .expect("unused index");
    assert_eq!(unused.table, "unused");
    assert!(unused.bytes > 0);
    assert!(
        !health
            .unused_indexes
            .iter()
            .any(|index| index.index == "unused_pkey")
    );

    let vacuum = health
        .vacuum
        .iter()
        .find(|row| row.schema == schema && row.table == "vacuum_test")
        .expect("vacuum row");
    assert!(vacuum.dead_rows >= 1000, "{vacuum:?}");
    assert!(vacuum.live_rows <= 2000, "{vacuum:?}");
    assert!(
        vacuum
            .last_vacuum
            .as_deref()
            .is_none_or(|value| value.len() == 24 && value.ends_with('Z')),
        "{vacuum:?}"
    );

    let full_reads = health
        .full_reads
        .iter()
        .find(|row| row.schema == schema && row.table == "full_reads")
        .expect("full reads row");
    assert!(full_reads.seq_scans >= 50, "{full_reads:?}");
    assert!(full_reads.index_scans <= full_reads.seq_scans);
    assert!(full_reads.rows_read > 0);
    assert!(full_reads.live_rows >= 10_000);

    // A database without the extension reports not-installed; the other
    // sections still load.
    let url = database_url().expect("url");
    let postgres_url = format!(
        "{}/postgres",
        url.rsplit_once('/').expect("database path").0
    );
    let postgres = PgPoolOptions::new()
        .max_connections(2)
        .connect(&postgres_url)
        .await
        .expect("connects to postgres database");
    let health = get_database_health(&postgres)
        .await
        .expect("health without extension");
    assert_eq!(health.statements.status, StatementsStatus::NotInstalled);
    assert_eq!(health.statements.message, None);
    assert!(health.statements.rows.is_empty());

    run(&pool, &format!("DROP SCHEMA {quoted} CASCADE")).await;
}

#[tokio::test]
async fn activity_lists_a_running_query_and_marks_powview() {
    let Some(pool) = connect().await else {
        return;
    };
    let url = database_url().expect("url");
    let sleeper = tokio::spawn(async move {
        let mut connection = PgConnection::connect(&url).await.expect("sleeper connects");
        sqlx::query("SET application_name = 'powview'")
            .execute(&mut connection)
            .await
            .expect("sets application name");
        sqlx::query("SELECT pg_sleep(4)")
            .execute(&mut connection)
            .await
            .expect("sleeps");
    });

    let mut found = None;
    for _ in 0..40 {
        let rows = list_activity(&pool, "shop", false).await.expect("activity");
        if let Some(row) = rows.into_iter().find(|row| {
            row.query.contains("pg_sleep")
                && row.state.as_deref() == Some("active")
                && row.duration_ms.is_some()
        }) {
            found = Some(row);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let row = found.expect("the sleeping backend is listed");
    assert_eq!(row.datname.as_deref(), Some("shop"));
    assert_eq!(row.usename.as_deref(), Some("demo"));
    assert_eq!(row.application_name.as_deref(), Some("powview"));
    assert_eq!(row.state.as_deref(), Some("active"));
    // A clock step can make this slightly negative; the reference does not clamp it.
    assert!(
        row.duration_ms
            .is_some_and(|milliseconds| milliseconds.abs() < 60_000.0),
        "{row:?}"
    );
    assert!(row.blocked_by.is_empty());
    assert!(row.is_powview);
    assert!(
        row.backend_start
            .as_deref()
            .is_some_and(|value| value.ends_with('Z')),
        "{row:?}"
    );

    let all = list_activity(&pool, "shop", true)
        .await
        .expect("all databases activity");
    assert!(all.iter().any(|entry| entry.pid == row.pid));

    sleeper.await.expect("sleeper finishes");
}
