//! The live tests: a PostgreSQL database through the CLI, with its tables, queries, exports,
//! dumps and restores.

use super::*;
use support::cleanup::Cleanup;

#[tokio::test(flavor = "multi_thread")]
async fn live_database_tables_queries_exports_dumps_and_restores() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let target = url::Url::parse(&url).expect("the test database URL parses");
    let database = target.path().trim_start_matches('/');
    // The schema of this run. Its name holds the process id, so runs do not share it.
    let schema = format!("powview_cli_test_{}", std::process::id());
    let _schema = Cleanup::new(
        &url,
        vec![format!("DROP SCHEMA IF EXISTS {schema} CASCADE")],
    );
    let server = Server::start("live").await;
    let cli = server.cli();
    let files = TestDir::new("live-files");
    let dir = files.path().display().to_string();

    let added = cli.run(&["conn", "add", &url, "--name", "Live"]).await;
    let id = added
        .stdout
        .strip_prefix("Added Live (id ")
        .and_then(|rest| rest.strip_suffix(").\n"))
        .expect("the added id")
        .to_owned();
    added
        .replace(&id, "<id>")
        .expect(0, "Added Live (id <id>).\n", "");
    cli.run(&[
        "query",
        "Live",
        &format!(
            "drop schema if exists {schema} cascade; create schema {schema}; \
             create table {schema}.items (id int primary key, name text); \
             insert into {schema}.items values (1, 'a'), (2, 'b')"
        ),
        "--write",
    ])
    .await
    .expect(0, "INSERT · 2 rows affected · <ms> ms\n", "");
    cli.run(&[
        "query",
        "Live",
        &format!("select id, name from {schema}.items order by id"),
    ])
    .await
    .expect(0, "id  name\n1   a\n2   b\n2 rows · <ms> ms\n", "");
    cli.run(&["query", "Live", "select 1 as one", "--json"])
        .await
        .expect(
            0,
            "{\n  \"columns\": [\n    {\n      \"name\": \"one\",\n      \"type\": \"int4\"\n    }\n  ],\n  \"rows\": [\n    {\n      \"one\": \"1\"\n    }\n  ],\n  \"rowCount\": 1,\n  \"truncated\": false,\n  \"durationMs\": <ms>,\n  \"command\": \"SELECT\"\n}\n",
            "",
        );
    // Repeated column names get numbers in the table, as in the JSON answer.
    cli.run(&[
        "query",
        "Live",
        "select 1 as id, 2 as id, 3 as id_2, 4 as id",
    ])
    .await
    .expect(
        0,
        "id  id_3  id_2  id_4\n1   2     3     4\n1 row · <ms> ms\n",
        "",
    );
    // The schema column is as wide as the schema name, so the expected text follows its length.
    cli.run(&["tables", "Live", "--schema", &schema])
        .await
        .expect(
            0,
            &format!(
                "{:<width$}  NAME   KIND  ROWS  COMMENT\n{schema}  items  r           \n",
                "SCHEMA",
                width = schema.len()
            ),
            "",
        );
    cli.run(&["describe", "Live", &format!("{schema}.items")])
        .await
        .expect(
            0,
            &format!(
                "{schema}.items\n\nNAME  TYPE     NULL  DEFAULT  KEY  REFERENCES\nid    integer  no             PK   \nname  text     yes                 \n\nINDEXES\n  items_pkey\n    CREATE UNIQUE INDEX items_pkey ON {schema}.items USING btree (id)\n"
            ),
            "",
        );
    cli.run(&[
        "export",
        "Live",
        &format!("{schema}.items"),
        "--output",
        "-",
    ])
    .await
    .expect(0, "id,name\r\n1,a\r\n2,b\r\n", "");
    let json_file = format!("{dir}/items.json");
    cli.run(&[
        "export",
        "Live",
        &format!("{schema}.items"),
        "--format",
        "json",
        "--output",
        &json_file,
    ])
    .await
    .replace(&dir, "<dir>")
    .expect(0, "", "Saved <dir>/items.json (<size>)\n");

    let sql_file = format!("{dir}/schema.sql.gz");
    cli.run(&[
        "dump",
        "Live",
        "--schema",
        &schema,
        "--format",
        "sql-gz",
        "--output",
        &sql_file,
    ])
    .await
    .replace(&dir, "<dir>")
    .expect(
        0,
        "",
        &format!(
            "Backing up {database} · Running\nBacking up {database} · Done · <size>\nSaved <dir>/schema.sql.gz (<size>)\n"
        ),
    );
    cli.run(&[
        "query",
        "Live",
        &format!("drop schema {schema} cascade"),
        "--write",
    ])
    .await
    .expect(0, "DROP SCHEMA · <ms> ms\n", "");
    cli.run(&["restore", "Live", &sql_file])
        .await
        .replace(&dir, "<dir>")
        .expect(
            0,
            "",
            &format!(
                "Restoring {database} · Running · <size>\nRestoring {database} · Done · <size>\nRestored <dir>/schema.sql.gz into {database}.\n"
            ),
        );
    cli.run(&[
        "query",
        "Live",
        &format!("select count(*) from {schema}.items"),
    ])
    .await
    .expect(0, "count\n2\n1 row · <ms> ms\n", "");
    cli.run(&["restore", "Live", &sql_file, "--clean"])
        .await
        .replace(&dir, "<dir>")
        .expect(1, "", "--clean only works with pg_dump custom files.\n");

    cli.run(&[
        "query",
        "Live",
        &format!("drop schema {schema} cascade"),
        "--write",
    ])
    .await
    .expect(0, "DROP SCHEMA · <ms> ms\n", "");
    let version = cli
        .run(&["query", "Live", "show server_version", "--json"])
        .await;
    let version: Value = serde_json::from_str(&version.stdout).expect("the answer is JSON");
    let version = version["rows"][0]["server_version"]
        .as_str()
        .expect("a version");
    cli.run(&["conn", "test", "Live"])
        .await
        .expect(0, &format!("OK: {version} (<ms> ms)\n"), "");
    cli.run(&["conn", "remove", "Live", "--yes"])
        .await
        .expect(0, "Removed Live.\n", "");
}
