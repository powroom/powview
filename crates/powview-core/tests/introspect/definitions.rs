//! The definitions of tables, views, partitions, types, domains and constraints that the catalog
//! reads: the text they produce, and whether running that text again makes the same objects.

use postgres_types::Type;

use powview_core::admin::error::AdminError;
use powview_core::admin::introspect::{RowIdentity, relation_ddl, relation_details};
use powview_core::postgres::Connection;
use powview_core::query::literal::quote_ident;

use super::{run_statements, type_definition_named};
use crate::common;

/// Drops the relations of one group with `drops`, runs their definitions again in the order given,
/// and checks that each relation reads back the text it had before.
async fn recreate_relations(
    connection: &mut Connection,
    schema: &str,
    drops: &[String],
    names: &[&str],
) {
    let mut before = Vec::new();
    for name in names {
        before.push(
            relation_ddl(connection, schema, name)
                .await
                .unwrap_or_else(|error| panic!("{name}: {error}")),
        );
    }
    for statement in drops {
        connection
            .execute(statement.as_str())
            .await
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
    }
    for definition in &before {
        run_statements(connection, definition).await;
    }
    for (name, expected) in names.iter().zip(&before) {
        let after = relation_ddl(connection, schema, name)
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(&after, expected, "{name}");
    }
}

/// The catalog facts of a schema that a definition must keep, one line each and sorted. The columns are
/// as `information_schema.columns` shows them, without their position. The relations have their kind,
/// persistence, population, options and parents. The columns have their local flag, their collation
/// and the sequence they own. The sequences and the constraints have their settings and their names.
/// The domains have their collation.
const FINGERPRINT_SQL: &str = r#"SELECT concat_ws(' ', 'column', c.table_name, c.column_name, c.data_type,
         'default', coalesce(c.column_default, '-'), 'nullable', c.is_nullable,
         'collation', coalesce(c.collation_name, '-'),
         'identity', coalesce(c.identity_generation, '-'), coalesce(c.identity_start, '-'),
         coalesce(c.identity_increment, '-'), coalesce(c.identity_minimum, '-'),
         coalesce(c.identity_maximum, '-'), coalesce(c.identity_cycle, '-')) AS line
  FROM information_schema.columns c WHERE c.table_schema = $1
UNION ALL
SELECT concat_ws(' ', 'relation', c.relname, 'kind', c.relkind, 'persistence', c.relpersistence,
         'populated', c.relispopulated,
         'options', coalesce((SELECT string_agg(o.option_name || '=' || o.option_value, ',' ORDER BY o.option_name)
                                FROM pg_options_to_table(c.reloptions) o), '-'),
         'parents', coalesce((SELECT string_agg(i.inhparent::regclass::text, ',' ORDER BY i.inhseqno)
                                FROM pg_inherits i WHERE i.inhrelid = c.oid), '-'))
  FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
 WHERE n.nspname = $1 AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
UNION ALL
SELECT concat_ws(' ', 'attribute', c.relname, a.attname, 'local', a.attislocal, 'inherited', a.attinhcount,
         'collation', coalesce(cn.nspname || '.' || co.collname, '-'),
         'owned sequence', coalesce(pg_get_serial_sequence(quote_ident(n.nspname) || '.' || quote_ident(c.relname), a.attname), '-'))
  FROM pg_attribute a
  JOIN pg_class c ON c.oid = a.attrelid
  JOIN pg_namespace n ON n.oid = c.relnamespace
  LEFT JOIN pg_collation co ON co.oid = a.attcollation
  LEFT JOIN pg_namespace cn ON cn.oid = co.collnamespace
 WHERE n.nspname = $1 AND a.attnum > 0 AND NOT a.attisdropped AND c.relkind IN ('r', 'p', 'f')
UNION ALL
SELECT concat_ws(' ', 'sequence', s.sequencename, s.data_type, 'start', s.start_value,
         'increment', s.increment_by, 'minimum', s.min_value, 'maximum', s.max_value,
         'cache', s.cache_size, 'cycle', s.cycle)
  FROM pg_sequences s WHERE s.schemaname = $1
UNION ALL
SELECT concat_ws(' ', 'constraint', coalesce(c.relname, t.typname, '-'), co.conname, 'type', co.contype,
         pg_get_constraintdef(co.oid, true), 'valid', co.convalidated, 'local', co.conislocal,
         'no inherit', co.connoinherit)
  FROM pg_constraint co
  JOIN pg_namespace n ON n.oid = co.connamespace
  LEFT JOIN pg_class c ON c.oid = co.conrelid
  LEFT JOIN pg_type t ON t.oid = co.contypid
 WHERE n.nspname = $1
UNION ALL
SELECT concat_ws(' ', 'domain', t.typname, 'collation', coalesce(cn.nspname || '.' || co.collname, '-'))
  FROM pg_type t
  JOIN pg_namespace n ON n.oid = t.typnamespace
  LEFT JOIN pg_collation co ON co.oid = t.typcollation
  LEFT JOIN pg_namespace cn ON cn.oid = co.collnamespace
 WHERE n.nspname = $1 AND t.typtype = 'd'
ORDER BY 1"#;

/// The catalog facts of a schema, as the lines of [`FINGERPRINT_SQL`].
async fn catalog_fingerprint(connection: &mut Connection, schema: &str) -> String {
    let rows = connection
        .query(FINGERPRINT_SQL, &[(&schema, Type::TEXT)])
        .await
        .expect("catalog fingerprint");
    rows.iter()
        .map(|row| row.get::<String>("line").expect("fingerprint line"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn tables_script(schema: &str) -> String {
    format!(
        r#"
CREATE SCHEMA {schema};
CREATE TABLE {schema}.items (
  id serial PRIMARY KEY,
  name text NOT NULL UNIQUE,
  price numeric(12,2),
  parent_id integer REFERENCES {schema}.items(id)
);
COMMENT ON TABLE {schema}.items IS 'items comment';
COMMENT ON COLUMN {schema}.items.name IS 'item name';
CREATE INDEX items_price_idx ON {schema}.items (price);
CREATE TABLE {schema}.measurements (id integer, at date) PARTITION BY RANGE (at);
CREATE TABLE {schema}.measurements_2026 PARTITION OF {schema}.measurements
  FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
CREATE VIEW {schema}.items_view AS SELECT id, name FROM {schema}.items;
COMMENT ON VIEW {schema}.items_view IS 'view comment';
CREATE MATERIALIZED VIEW {schema}.items_mat AS
  SELECT count(*) AS n FROM {schema}.items;
"#
    )
}

#[tokio::test]
async fn definitions_of_tables_views_and_partitions_are_read() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let schema = common::unique_name("definitions");
    let quoted = quote_ident(&schema);
    run_statements(&mut connection, &tables_script(&schema)).await;

    let ddl = relation_ddl(&mut connection, &schema, "items")
        .await
        .expect("items ddl");
    assert!(
        ddl.starts_with(&format!(
            "CREATE SEQUENCE {quoted}.\"items_id_seq\" AS integer;\n\nCREATE TABLE {quoted}.\"items\" (\n"
        )),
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

    let view_ddl = relation_ddl(&mut connection, &schema, "items_view")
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

    let matview_ddl = relation_ddl(&mut connection, &schema, "items_mat")
        .await
        .expect("matview ddl");
    assert!(
        matview_ddl.starts_with(&format!(
            "CREATE MATERIALIZED VIEW {quoted}.\"items_mat\" AS\n"
        )),
        "{matview_ddl}"
    );
    assert!(matview_ddl.contains("WITH DATA;"), "{matview_ddl}");

    let partition_ddl = relation_ddl(&mut connection, &schema, "measurements_2026")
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

    let view = relation_details(&mut connection, &schema, "items_view")
        .await
        .expect("view details");
    assert_eq!(view.row_identity, RowIdentity::NoIdentity);
    assert!(!view.editable);
}

fn round_trip_script(schema: &str, fdw: &str, server: &str) -> String {
    format!(
        r#"
CREATE SCHEMA {schema};
CREATE FOREIGN DATA WRAPPER {fdw};
CREATE SERVER {server} FOREIGN DATA WRAPPER {fdw};
CREATE TABLE {schema}.customers (id integer PRIMARY KEY);
CREATE FUNCTION {schema}.touch_order() RETURNS trigger LANGUAGE plpgsql AS
  $$ BEGIN NEW.note := NEW.note; RETURN NEW; END $$;
CREATE TABLE {schema}.orders (
  id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  customer_id integer NOT NULL REFERENCES {schema}.customers(id) ON DELETE CASCADE,
  amount numeric(12,2) NOT NULL DEFAULT 0,
  doubled numeric GENERATED ALWAYS AS (amount * 2) STORED,
  note text,
  CONSTRAINT amount_positive CHECK (amount >= 0)
);
COMMENT ON TABLE {schema}.orders IS 'it''s an order';
CREATE INDEX orders_customer_idx ON {schema}.orders (customer_id);
CREATE TRIGGER orders_touch BEFORE UPDATE ON {schema}.orders
  FOR EACH ROW EXECUTE FUNCTION {schema}.touch_order();
CREATE VIEW {schema}.order_view AS
  SELECT id, amount FROM {schema}.orders;
COMMENT ON VIEW {schema}.order_view IS 'a view';
CREATE MATERIALIZED VIEW {schema}.order_mat AS
  SELECT customer_id, sum(amount) AS total FROM {schema}.orders GROUP BY customer_id;
CREATE INDEX order_mat_customer_idx ON {schema}.order_mat (customer_id);
CREATE TABLE {schema}.events (id integer, at date) PARTITION BY RANGE (at);
CREATE INDEX events_at_idx ON {schema}.events (at);
CREATE FUNCTION {schema}.touch_event() RETURNS trigger LANGUAGE plpgsql AS
  $$ BEGIN RETURN NEW; END $$;
CREATE TRIGGER events_touch BEFORE UPDATE ON {schema}.events
  FOR EACH ROW EXECUTE FUNCTION {schema}.touch_event();
CREATE TABLE {schema}.events_2026 PARTITION OF {schema}.events
  FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
ALTER TABLE {schema}.events_2026
  ADD CONSTRAINT own_check CHECK (id > 0), ADD CONSTRAINT own_unique UNIQUE (id);
CREATE INDEX own_idx ON {schema}.events_2026 (id, at);
CREATE TRIGGER own_touch BEFORE INSERT ON {schema}.events_2026
  FOR EACH ROW EXECUTE FUNCTION {schema}.touch_event();
CREATE TABLE {schema}.events_2027 PARTITION OF {schema}.events
  FOR VALUES FROM ('2027-01-01') TO ('2028-01-01') PARTITION BY LIST (id);
CREATE TABLE {schema}.events_2027_a PARTITION OF {schema}.events_2027
  FOR VALUES IN (1);
CREATE FOREIGN TABLE {schema}.events_2028 PARTITION OF {schema}.events
  FOR VALUES FROM ('2028-01-01') TO ('2029-01-01') SERVER {server};
CREATE FOREIGN TABLE {schema}.remote_items (
  id integer OPTIONS (column_name 'remote id'),
  label text OPTIONS (column_name 'it''s \ label')
) SERVER {server}
  OPTIONS (schema_name 'pub''lic', table_name 'back\slash "quoted"');
COMMENT ON FOREIGN TABLE {schema}.remote_items IS 'remote';
"#
    )
}

#[tokio::test]
async fn definitions_of_tables_views_and_partitions_create_the_same_objects_again() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let schema = common::unique_name("roundtrip");
    let fdw = common::unique_name("fdw");
    let server = common::unique_name("server");
    let quoted = quote_ident(&schema);
    run_statements(&mut connection, &round_trip_script(&schema, &fdw, &server)).await;

    // Each group is dropped, then its definitions are run in the order given, and read again.
    let groups: [(Vec<String>, Vec<&str>); 3] = [
        (
            vec![
                format!("DROP MATERIALIZED VIEW {quoted}.order_mat"),
                format!("DROP VIEW {quoted}.order_view"),
                format!("DROP TABLE {quoted}.orders"),
            ],
            vec!["orders", "order_view", "order_mat"],
        ),
        (
            vec![format!("DROP TABLE {quoted}.events")],
            vec![
                "events",
                "events_2026",
                "events_2027",
                "events_2027_a",
                "events_2028",
            ],
        ),
        (
            vec![format!("DROP FOREIGN TABLE {quoted}.remote_items")],
            vec!["remote_items"],
        ),
    ];
    for (drops, names) in groups {
        recreate_relations(&mut connection, &schema, &drops, &names).await;
    }

    // A partition has its own constraints, indexes and triggers in the text, and nothing that it
    // gets from its parent.
    let partition = relation_ddl(&mut connection, &schema, "events_2026")
        .await
        .expect("partition definition");
    for own in ["own_check", "own_unique", "own_idx", "own_touch"] {
        assert!(partition.contains(own), "{own}: {partition}");
    }
    for inherited in ["events_2026_at_idx", "events_touch"] {
        assert!(!partition.contains(inherited), "{inherited}: {partition}");
    }

    let remote = relation_ddl(&mut connection, &schema, "remote_items")
        .await
        .expect("remote definition");
    assert!(
        remote.contains(r#"OPTIONS (column_name E'it''s \\ label')"#),
        "{remote}"
    );
    assert!(
        remote.contains(r#"table_name E'back\\slash "quoted"'"#),
        "{remote}"
    );
}

fn types_script(schema: &str) -> String {
    format!(
        r#"
CREATE SCHEMA {schema};
CREATE TYPE {schema}.label AS ENUM ('it''s', 'plain');
CREATE DOMAIN {schema}.short AS integer NOT NULL DEFAULT 1
  CONSTRAINT short_positive CHECK (VALUE > 0)
  CONSTRAINT short_small CHECK (VALUE < 100);
CREATE TYPE {schema}.pair AS (a integer, b text, c text COLLATE "C");
CREATE TYPE {schema}.span AS RANGE (SUBTYPE = int4);
"#
    )
}

#[tokio::test]
async fn definitions_of_types_create_the_same_types_again() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let schema = common::unique_name("types");
    let quoted = quote_ident(&schema);
    run_statements(&mut connection, &types_script(&schema)).await;

    let groups: [(&str, &str); 4] = [
        ("label", "DROP TYPE"),
        ("short", "DROP DOMAIN"),
        ("pair", "DROP TYPE"),
        ("span", "DROP TYPE"),
    ];
    for (name, drop) in groups {
        let before = type_definition_named(&mut connection, &schema, name).await;
        connection
            .execute(format!("{drop} {quoted}.{}", quote_ident(name)).as_str())
            .await
            .expect("the type is dropped");
        run_statements(&mut connection, &before).await;
        let after = type_definition_named(&mut connection, &schema, name).await;
        assert_eq!(after, before, "{name}");
    }

    let label = type_definition_named(&mut connection, &schema, "label").await;
    assert_eq!(
        label,
        format!("CREATE TYPE {quoted}.\"label\" AS ENUM (\n  'it''s',\n  'plain'\n);\n")
    );
    let pair = type_definition_named(&mut connection, &schema, "pair").await;
    assert_eq!(
        pair,
        format!(
            "CREATE TYPE {quoted}.\"pair\" AS (\n  a integer,\n  b text,\n  c text COLLATE pg_catalog.\"C\"\n);\n"
        )
    );
    let short = type_definition_named(&mut connection, &schema, "short").await;
    assert!(short.contains("NOT NULL"), "{short}");
    assert!(short.contains("DEFAULT 1"), "{short}");
    assert_eq!(short.matches("CHECK").count(), 2, "{short}");
}

/// The script of the catalog test for a server version. The view option `security_invoker` exists from
/// PostgreSQL 15 on, and a child table can drop a NOT NULL that it inherits up to PostgreSQL 17.
fn catalog_script(schema: &str, fdw: &str, server: &str, version: u32) -> String {
    let invoker = if version >= 150_000 {
        "security_invoker = true, "
    } else {
        ""
    };
    let drop_not_null = if version < 180_000 {
        "  ALTER COLUMN id DROP NOT NULL,\n"
    } else {
        ""
    };
    format!(
        r#"
CREATE SCHEMA {schema};
CREATE TABLE {schema}.accounts (id integer, owner text, secret text);
CREATE VIEW {schema}.account_view
  WITH ({invoker}security_barrier = true, check_option = local) AS
  SELECT id, owner FROM {schema}.accounts WHERE id > 0;
CREATE MATERIALIZED VIEW {schema}.account_mat AS
  SELECT id FROM {schema}.accounts WITH NO DATA;
CREATE UNLOGGED TABLE {schema}.cache (key text PRIMARY KEY, value text);
CREATE TABLE {schema}.labels (
  name text COLLATE "C" NOT NULL,
  plain text
);
CREATE SEQUENCE {schema}.ticket_ref AS smallint
  START WITH 1000 INCREMENT BY 10 MAXVALUE 30000 CYCLE;
CREATE TABLE {schema}.tickets (
  id serial PRIMARY KEY,
  ref smallint NOT NULL DEFAULT nextval('{schema}.ticket_ref'),
  ident bigint GENERATED ALWAYS AS IDENTITY (START WITH 1000 INCREMENT BY 10 CACHE 5),
  rev integer GENERATED BY DEFAULT AS IDENTITY (INCREMENT BY -2 MINVALUE -100 CACHE 3)
);
ALTER SEQUENCE {schema}.ticket_ref OWNED BY {schema}.tickets.ref;
CREATE TABLE {schema}.other_base (flag boolean DEFAULT false, note text DEFAULT 'base');
CREATE TABLE {schema}.log_base (
  id integer NOT NULL,
  note text DEFAULT 'base',
  stamp timestamptz,
  CONSTRAINT log_base_id_positive CHECK (id > 0)
);
CREATE TABLE {schema}.log_child (level integer CHECK (level > 0))
  INHERITS ({schema}.log_base);
ALTER TABLE {schema}.log_child
  ALTER COLUMN note SET DEFAULT 'child',
{drop_not_null}  ALTER COLUMN stamp SET DEFAULT now();
CREATE TABLE {schema}.merged (own text)
  INHERITS ({schema}.other_base, {schema}.log_base);
ALTER TABLE {schema}.merged
  ALTER COLUMN flag DROP DEFAULT,
  ALTER COLUMN stamp SET NOT NULL;
CREATE TABLE {schema}.readings (
  id integer, at date NOT NULL, status text DEFAULT 'new', note text
) PARTITION BY RANGE (at);
CREATE TABLE {schema}.readings_2026 PARTITION OF {schema}.readings
  FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
CREATE SEQUENCE {schema}.readings_2026_ids AS integer
  OWNED BY {schema}.readings_2026.id;
ALTER TABLE {schema}.readings_2026
  ALTER COLUMN id SET DEFAULT nextval('{schema}.readings_2026_ids'),
  ALTER COLUMN status DROP DEFAULT,
  ALTER COLUMN note SET NOT NULL;
CREATE FOREIGN DATA WRAPPER {fdw};
CREATE SERVER {server} FOREIGN DATA WRAPPER {fdw};
CREATE FOREIGN TABLE {schema}.readings_remote PARTITION OF {schema}.readings
  FOR VALUES FROM ('2027-01-01') TO ('2028-01-01') SERVER {server};
ALTER FOREIGN TABLE {schema}.readings_remote ALTER COLUMN status SET DEFAULT 'remote';
"#
    )
}

#[tokio::test]
async fn definitions_of_views_unlogged_tables_sequences_and_inheritance_create_the_same_objects_again()
 {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let schema = common::unique_name("catalog");
    let fdw = common::unique_name("catalog_fdw");
    let server = common::unique_name("catalog_server");
    let quoted = quote_ident(&schema);
    let version = connection.server_version();
    run_statements(
        &mut connection,
        &catalog_script(&schema, &fdw, &server, version),
    )
    .await;
    let expected = catalog_fingerprint(&mut connection, &schema).await;

    // Each group is dropped, then its definitions are run in the order given, and read again. The
    // catalog of the whole schema must be the same after each group.
    let groups: [(Vec<String>, Vec<&str>); 4] = [
        (
            vec![
                format!("DROP MATERIALIZED VIEW {quoted}.account_mat"),
                format!("DROP VIEW {quoted}.account_view"),
                format!("DROP TABLE {quoted}.accounts"),
            ],
            vec!["accounts", "account_view", "account_mat"],
        ),
        (
            vec![
                format!("DROP TABLE {quoted}.labels"),
                format!("DROP TABLE {quoted}.cache"),
                format!("DROP TABLE {quoted}.tickets"),
            ],
            vec!["cache", "labels", "tickets"],
        ),
        (
            vec![
                format!("DROP TABLE {quoted}.merged"),
                format!("DROP TABLE {quoted}.log_child"),
                format!("DROP TABLE {quoted}.log_base"),
                format!("DROP TABLE {quoted}.other_base"),
            ],
            vec!["other_base", "log_base", "log_child", "merged"],
        ),
        (
            vec![format!("DROP TABLE {quoted}.readings")],
            vec!["readings", "readings_2026", "readings_remote"],
        ),
    ];
    for (drops, names) in groups {
        recreate_relations(&mut connection, &schema, &drops, &names).await;
        assert_eq!(
            catalog_fingerprint(&mut connection, &schema).await,
            expected,
            "the catalog after {names:?}"
        );
    }

    let view = relation_ddl(&mut connection, &schema, "account_view")
        .await
        .expect("view ddl");
    let view_options = if version >= 150_000 {
        "check_option = 'local', security_barrier = 'true', security_invoker = 'true'"
    } else {
        "check_option = 'local', security_barrier = 'true'"
    };
    assert!(
        view.starts_with(&format!(
            "CREATE OR REPLACE VIEW {quoted}.\"account_view\" WITH ({view_options}) AS\n"
        )),
        "{view}"
    );
    let matview = relation_ddl(&mut connection, &schema, "account_mat")
        .await
        .expect("matview ddl");
    assert!(matview.ends_with("WITH NO DATA;\n"), "{matview}");
    let cache = relation_ddl(&mut connection, &schema, "cache")
        .await
        .expect("unlogged ddl");
    assert!(
        cache.starts_with(&format!("CREATE UNLOGGED TABLE {quoted}.\"cache\" (\n")),
        "{cache}"
    );
    let labels = relation_ddl(&mut connection, &schema, "labels")
        .await
        .expect("labels ddl");
    assert!(
        labels.contains("  \"name\" text COLLATE \"pg_catalog\".\"C\" NOT NULL,\n"),
        "{labels}"
    );
    assert!(!labels.contains("\"plain\" text COLLATE"), "{labels}");
    let tickets = relation_ddl(&mut connection, &schema, "tickets")
        .await
        .expect("tickets ddl");
    assert!(
        tickets.starts_with(&format!(
            "CREATE SEQUENCE {quoted}.\"tickets_id_seq\" AS integer;\n\
             CREATE SEQUENCE {quoted}.\"ticket_ref\" AS smallint START WITH 1000 INCREMENT BY 10 MAXVALUE 30000 CYCLE;\n\n\
             CREATE TABLE {quoted}.\"tickets\" (\n"
        )),
        "{tickets}"
    );
    assert!(
        tickets.contains(&format!(
            "ALTER SEQUENCE {quoted}.\"ticket_ref\" OWNED BY {quoted}.\"tickets\".\"ref\";"
        )),
        "{tickets}"
    );
    assert!(
        tickets.contains(
            "\"ident\" bigint GENERATED ALWAYS AS IDENTITY (START WITH 1000 INCREMENT BY 10 CACHE 5)"
        ),
        "{tickets}"
    );
    assert!(
        tickets.contains(
            "\"rev\" integer GENERATED BY DEFAULT AS IDENTITY (INCREMENT BY -2 MINVALUE -100 CACHE 3)"
        ),
        "{tickets}"
    );
    let log_child = relation_ddl(&mut connection, &schema, "log_child")
        .await
        .expect("child ddl");
    assert!(
        log_child.contains(&format!("\nINHERITS ({quoted}.\"log_base\");")),
        "{log_child}"
    );
    // The check that the parent has is inherited, so the child text leaves it out.
    assert!(!log_child.contains("log_base_id_positive"), "{log_child}");
    assert!(
        log_child.contains(&format!(
            "ALTER TABLE ONLY {quoted}.\"log_child\" ALTER COLUMN \"note\" SET DEFAULT 'child'::text;"
        )),
        "{log_child}"
    );
    if version < 180_000 {
        assert!(
            log_child.contains(&format!(
                "ALTER TABLE ONLY {quoted}.\"log_child\" ALTER COLUMN \"id\" DROP NOT NULL;"
            )),
            "{log_child}"
        );
    }
    let merged = relation_ddl(&mut connection, &schema, "merged")
        .await
        .expect("merged ddl");
    assert!(
        merged.contains(&format!(
            "\nINHERITS ({quoted}.\"other_base\", {quoted}.\"log_base\");"
        )),
        "{merged}"
    );
    assert!(
        merged.contains(&format!(
            "ALTER TABLE ONLY {quoted}.\"merged\" ALTER COLUMN \"flag\" DROP DEFAULT;"
        )),
        "{merged}"
    );
    assert!(
        merged.contains(&format!(
            "ALTER TABLE ONLY {quoted}.\"merged\" ALTER COLUMN \"stamp\" SET NOT NULL;"
        )),
        "{merged}"
    );
    let partition = relation_ddl(&mut connection, &schema, "readings_2026")
        .await
        .expect("partition ddl");
    for line in [
        format!("CREATE SEQUENCE {quoted}.\"readings_2026_ids\" AS integer;"),
        format!(
            "ALTER SEQUENCE {quoted}.\"readings_2026_ids\" OWNED BY {quoted}.\"readings_2026\".\"id\";"
        ),
        format!(
            "ALTER TABLE ONLY {quoted}.\"readings_2026\" ALTER COLUMN \"id\" SET DEFAULT nextval('{schema}.readings_2026_ids'::regclass);"
        ),
        format!(
            "ALTER TABLE ONLY {quoted}.\"readings_2026\" ALTER COLUMN \"status\" DROP DEFAULT;"
        ),
        format!("ALTER TABLE ONLY {quoted}.\"readings_2026\" ALTER COLUMN \"note\" SET NOT NULL;"),
    ] {
        assert!(partition.contains(&line), "{line}: {partition}");
    }
    let remote = relation_ddl(&mut connection, &schema, "readings_remote")
        .await
        .expect("foreign partition ddl");
    assert!(
        remote.contains(&format!(
            "ALTER FOREIGN TABLE ONLY {quoted}.\"readings_remote\" ALTER COLUMN \"status\" SET DEFAULT 'remote'::text;"
        )),
        "{remote}"
    );
}

fn domain_script(schema: &str) -> String {
    format!(
        r#"
CREATE SCHEMA {schema};
CREATE DOMAIN {schema}.code AS text COLLATE "C"
  CONSTRAINT code_nonempty CHECK (VALUE <> '');
CREATE DOMAIN {schema}.short_code AS {schema}.code
  CONSTRAINT short_code_length CHECK (length(VALUE) < 10);
ALTER DOMAIN {schema}.short_code
  ADD CONSTRAINT short_code_lower CHECK (VALUE = lower(VALUE)) NOT VALID;
"#
    )
}

#[tokio::test]
async fn definitions_of_domains_keep_their_collation_and_constraint_names() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let schema = common::unique_name("domains");
    let quoted = quote_ident(&schema);
    run_statements(&mut connection, &domain_script(&schema)).await;
    let expected = catalog_fingerprint(&mut connection, &schema).await;

    let code = type_definition_named(&mut connection, &schema, "code").await;
    assert!(
        code.starts_with(&format!(
            "CREATE DOMAIN {quoted}.\"code\" AS text COLLATE \"pg_catalog\".\"C\"\n"
        )),
        "{code}"
    );
    assert!(
        code.contains("\n  CONSTRAINT \"code_nonempty\" CHECK"),
        "{code}"
    );
    let short = type_definition_named(&mut connection, &schema, "short_code").await;
    // The new domain has the collation of its base domain already, so it is not written again.
    assert!(!short.contains("COLLATE"), "{short}");
    assert!(
        short.contains("\n  CONSTRAINT \"short_code_length\" CHECK"),
        "{short}"
    );
    // CREATE DOMAIN does not take NOT VALID, so that check is added by its own statement.
    assert!(
        short.contains(&format!(
            ";\nALTER DOMAIN {quoted}.\"short_code\" ADD CONSTRAINT \"short_code_lower\" CHECK"
        )) && short.ends_with(" NOT VALID;\n"),
        "{short}"
    );

    // short_code is built on code, so it is dropped first and created last.
    connection
        .execute(format!("DROP DOMAIN {quoted}.\"short_code\"").as_str())
        .await
        .expect("short_code is dropped");
    connection
        .execute(format!("DROP DOMAIN {quoted}.\"code\"").as_str())
        .await
        .expect("code is dropped");
    run_statements(&mut connection, &code).await;
    run_statements(&mut connection, &short).await;
    assert_eq!(
        type_definition_named(&mut connection, &schema, "code").await,
        code
    );
    assert_eq!(
        type_definition_named(&mut connection, &schema, "short_code").await,
        short
    );
    assert_eq!(
        catalog_fingerprint(&mut connection, &schema).await,
        expected
    );
}

fn not_null_script(schema: &str) -> String {
    format!(
        r#"
CREATE SCHEMA {schema};
CREATE TABLE {schema}.contacts (
  id integer CONSTRAINT contacts_id_present NOT NULL,
  email text NOT NULL,
  phone text CONSTRAINT phone_required NOT NULL NO INHERIT
);
"#
    )
}

#[tokio::test]
async fn named_not_null_constraints_are_written_again() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    // Only PostgreSQL 18 stores NOT NULL constraints in pg_constraint, so only it has names to keep.
    if connection.server_version() < 180_000 {
        return;
    }
    let schema = common::unique_name("not_null");
    let quoted = quote_ident(&schema);
    run_statements(&mut connection, &not_null_script(&schema)).await;
    let expected = catalog_fingerprint(&mut connection, &schema).await;

    let before = relation_ddl(&mut connection, &schema, "contacts")
        .await
        .expect("contacts ddl");
    assert!(
        before.contains("  \"id\" integer CONSTRAINT \"contacts_id_present\" NOT NULL"),
        "{before}"
    );
    // The default name of the constraint of email is left out.
    assert!(before.contains("  \"email\" text NOT NULL"), "{before}");
    assert!(
        before.contains("  \"phone\" text CONSTRAINT \"phone_required\" NOT NULL NO INHERIT"),
        "{before}"
    );
    connection
        .execute(format!("DROP TABLE {quoted}.\"contacts\"").as_str())
        .await
        .expect("contacts is dropped");
    run_statements(&mut connection, &before).await;
    assert_eq!(
        relation_ddl(&mut connection, &schema, "contacts")
            .await
            .expect("contacts ddl again"),
        before
    );
    assert_eq!(
        catalog_fingerprint(&mut connection, &schema).await,
        expected
    );
}

#[tokio::test]
async fn an_identity_sequence_of_another_type_than_its_column_is_refused() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let schema = common::unique_name("identity_type");
    // The identity clause cannot write the type of its sequence, so the definition is refused rather
    // than written with the type of the column.
    run_statements(
        &mut connection,
        &format!(
            r#"
CREATE SCHEMA {schema};
CREATE TABLE {schema}.orders (
  id bigint GENERATED ALWAYS AS IDENTITY
);
ALTER SEQUENCE {schema}.orders_id_seq AS integer;
"#
        ),
    )
    .await;

    let error = relation_ddl(&mut connection, &schema, "orders")
        .await
        .expect_err("an identity sequence of another type is refused");
    assert!(matches!(error, AdminError::Refused(_)), "{error:?}");
}
