//! The end of `powview serve`: a stop signal while a query runs, a stop signal with an idle
//! connection, and a client that leaves in the middle of an upload.

use std::io::Write as _;
use std::net::TcpStream;
use std::time::Duration;

use serde_json::{Value, json};

use crate::common::{Cli, Server};
use crate::support;
use crate::support::cleanup::Cleanup;

/// A shutdown that has nothing to wait for takes less than this. One that waits for something it
/// should not wait for takes the 8 seconds of the time limit in `serve`.
const PROMPT: Duration = Duration::from_secs(5);

/// The longest a shutdown may take in a test: the limit of the server, and Docker kills a server
/// that takes 10 seconds.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(8);

/// Saves the test database as the connection `db`.
async fn save_connection(server: &Server, url: &str) {
    let added = server
        .cli()
        .run(&["conn", "add", url, "--name", "db"])
        .await;
    assert_eq!(added.code, Some(0), "{added:?}");
}

#[tokio::test]
async fn a_running_query_is_answered_before_the_process_ends() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let mut server = Server::start("stop-query").await;
    save_connection(&server, &url).await;
    let cli = server.cli();

    let marker = format!("stop_query_{}", std::process::id());
    let slow = format!("SELECT '{marker}' AS answer FROM pg_sleep(2)");
    let runner = server.cli();
    let query = tokio::spawn(async move { runner.run(&["query", "db", &slow]).await });
    let running = format!(
        "SELECT 1 FROM pg_stat_activity WHERE wait_event = 'PgSleep' AND query LIKE '%{marker}%'"
    );
    support::wait_until("the query runs in PostgreSQL", async || {
        cli.run(&["query", "db", &running])
            .await
            .stdout
            .contains("1 row ")
    })
    .await;

    let (status, took) = server.stop().await;
    let run = query.await.expect("the command ends");
    assert_eq!(run.code, Some(0), "{run:?}");
    assert!(run.stdout.contains(&marker), "{run:?}");
    assert!(status.success(), "{status}");
    assert!(took < PROMPT, "the shutdown took {took:?}");
}

#[tokio::test]
async fn a_server_that_stood_still_answers_the_statements_it_stops() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let mut server = Server::start("stop-frozen").await;
    save_connection(&server, &url).await;
    let cli = server.cli();
    let marker = format!("stop_frozen_{}", std::process::id());
    let slow = format!("SELECT '{marker}' AS answer FROM pg_sleep(60)");
    let runner = server.cli();
    let query = tokio::spawn(async move { runner.run(&["query", "db", &slow]).await });
    let running = format!(
        "SELECT 1 FROM pg_stat_activity WHERE wait_event = 'PgSleep' AND query LIKE '%{marker}%'"
    );
    support::wait_until("the query runs in PostgreSQL", async || {
        cli.run(&["query", "db", &running])
            .await
            .stdout
            .contains("1 row ")
    })
    .await;

    // The server stops the statements 5 seconds after the signal and then waits 1 second for the
    // answers. A machine that is short of time can stand still for longer than that: the server is
    // frozen from before the first moment until after the second one.
    server.send_signal("TERM");
    tokio::time::sleep(Duration::from_millis(4500)).await;
    server.send_signal("STOP");
    tokio::time::sleep(Duration::from_millis(1800)).await;
    server.send_signal("CONT");

    let run = query.await.expect("the command ends");
    assert!(
        run.stderr
            .contains("pow/view was stopped before the query finished."),
        "{run:?}"
    );
    let status = server.ended().await;
    assert!(status.success(), "{status}");
}

#[tokio::test]
async fn an_idle_connection_does_not_delay_the_end() {
    let mut server = Server::start("stop-idle").await;
    // The client keeps the connection of an answered request open for the next one.
    let client = reqwest::Client::new();
    let answer = client
        .get(format!("{}/healthz", server.url))
        .send()
        .await
        .expect("the server answers");
    assert_eq!(answer.status(), 200);
    answer.bytes().await.expect("the body arrives");

    let (status, took) = server.stop().await;
    assert!(status.success(), "{status}");
    assert!(took < PROMPT, "the shutdown took {took:?}");
}

/// The answer of a GET request with the local key.
async fn get(server: &Server, key: &str, path: &str) -> Value {
    reqwest::Client::new()
        .get(format!("{}{path}", server.url))
        .header("x-powview-local-key", key)
        .send()
        .await
        .expect("the server answers")
        .json()
        .await
        .expect("the answer is JSON")
}

/// The only job of the server, once it has `status`.
async fn job_with_status(server: &Server, key: &str, status: &str) -> Value {
    support::wait_until(&format!("the only job is {status}"), async || {
        get(server, key, "/api/jobs").await["jobs"][0]["status"] == status
    })
    .await;
    get(server, key, "/api/jobs").await["jobs"][0].clone()
}

#[tokio::test]
async fn an_upload_that_the_client_breaks_off_ends_its_job() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let server = Server::start("broken-upload").await;
    save_connection(&server, &url).await;
    let key = server.local_key();
    let connections = get(&server, &key, "/api/connections").await;
    let connection = &connections[0];
    let (id, database) = (
        connection["id"].as_str().expect("the id"),
        connection["database"].as_str().expect("the database"),
    );

    // The request promises 100,000 bytes and sends ten.
    let mut upload = TcpStream::connect(("127.0.0.1", server.port)).expect("connects");
    write!(
        upload,
        "POST /api/import/restore?connection={id}&database={database}&format=sql&atomic=1&clean=0 HTTP/1.1\r\n\
         Host: 127.0.0.1:{}\r\nX-Powview-Local-Key: {key}\r\n\
         Content-Type: application/octet-stream\r\nContent-Length: 100000\r\n\r\nSELECT 1;\n",
        server.port
    )
    .expect("the start of the upload is sent");
    job_with_status(&server, &key, "uploading").await;
    drop(upload);

    let job = job_with_status(&server, &key, "failed").await;
    assert_eq!(job["message"], "The upload was cancelled.", "{job}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_ends_three_running_statements_and_audits_the_agent_query() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let pool = support::pool(&url);
    let mut server = Server::start("stop-statements").await;
    save_connection(&server, &url).await;
    let key = server.local_key();
    let connections = get(&server, &key, "/api/connections").await;
    let connection = &connections[0];
    let id = connection["id"].as_str().expect("the id").to_owned();
    let database = connection["database"]
        .as_str()
        .expect("the database")
        .to_owned();

    // The WHERE of the export runs once for each row, so the table needs one. The schema is
    // dropped at the end of the test, and when an assertion fails too.
    let pid = std::process::id();
    let schema = format!("powview_stop_{pid}");
    let _schema = Cleanup::new(
        &url,
        vec![format!("DROP SCHEMA IF EXISTS {schema} CASCADE")],
    );
    support::run(
        &pool,
        &format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}; \
             CREATE TABLE {schema}.items AS SELECT 1 AS n"
        ),
    )
    .await;

    let agent_marker = format!("stop_agent_{pid}");
    let editor_marker = format!("stop_editor_{pid}");
    let export_marker = format!("stop_export_{pid}");
    let token = server
        .cli()
        .run(&["token", "create", "agent", "--scope", "read", "--json"])
        .await;
    let token: Value = serde_json::from_str(&token.stdout).expect("JSON");
    let agent = Cli {
        url: server.url.clone(),
        data: server.data.path().to_owned(),
        token: Some(token["token"].as_str().expect("a token").to_owned()),
    };
    let agent_sql = format!("SELECT '{agent_marker}' AS answer FROM pg_sleep(60)");
    let agent_run = tokio::spawn(async move { agent.run(&["query", "db", &agent_sql]).await });

    let editor_sql = format!("SELECT '{editor_marker}' AS answer FROM pg_sleep(60)");
    let editor_body = json!({
        "connectionId": id,
        "database": database,
        "sql": editor_sql,
        "executionId": "stop-editor",
    });
    let editor_url = format!("{}/api/query", server.url);
    let editor_key = key.clone();
    let editor_run = tokio::spawn(async move {
        let response = reqwest::Client::new()
            .post(editor_url)
            .header("x-powview-local-key", editor_key)
            .json(&editor_body)
            .send()
            .await
            .expect("the editor's request is sent");
        let status = response.status();
        let body: Value = response.json().await.expect("the answer is JSON");
        (status, body)
    });

    let export_where = format!("'{export_marker}' <> '' AND pg_sleep(60) IS NULL");
    let export_query = [
        ("connection", id.clone()),
        ("database", database.clone()),
        ("schema", schema.clone()),
        ("table", "items".to_owned()),
        ("format", "csv".to_owned()),
        ("where", export_where),
    ];
    let export_url = format!("{}/api/export/table", server.url);
    let export_key = key.clone();
    let export_run = tokio::spawn(async move {
        // The shutdown cuts the export off, so its answer may be an error or a part of the file.
        // Neither is checked.
        let _ = reqwest::Client::new()
            .get(export_url)
            .header("x-powview-local-key", export_key)
            .query(&export_query)
            .send()
            .await;
    });

    let waiting = format!(
        "SELECT count(*)::text FROM pg_stat_activity WHERE wait_event = 'PgSleep' \
         AND (query LIKE '%{agent_marker}%' OR query LIKE '%{editor_marker}%' OR query LIKE '%{export_marker}%')"
    );
    support::wait_until("the three statements wait in PostgreSQL", async || {
        support::value(&pool, &waiting).await == "3"
    })
    .await;

    let (status, took) = server.stop().await;
    assert!(status.success(), "{status}");
    assert!(took < SHUTDOWN_LIMIT, "the shutdown took {took:?}");

    let run = agent_run.await.expect("the agent's command ends");
    assert!(
        run.stderr
            .contains("pow/view was stopped before the query finished."),
        "{run:?}"
    );
    let (editor_status, editor_body) = editor_run.await.expect("the editor's request ends");
    assert_eq!(editor_status, reqwest::StatusCode::OK, "{editor_body}");
    assert_eq!(editor_body["cancelled"], true, "{editor_body}");
    export_run.await.expect("the export's task does not panic");

    let audit = std::fs::read_to_string(server.data.path().join("audit.jsonl"))
        .expect("the audit log exists");
    let entry = audit
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("each line is JSON"))
        .find(|entry| {
            entry["sql"]
                .as_str()
                .is_some_and(|sql| sql.contains(&agent_marker))
        })
        .expect("the agent's query has an audit entry");
    assert_eq!(entry["ok"], false, "{entry}");
    assert_eq!(
        entry["error"], "pow/view was stopped before the query finished.",
        "{entry}"
    );

    let running = format!(
        "SELECT count(*)::text FROM pg_stat_activity WHERE pid <> pg_backend_pid() \
         AND state = 'active' AND (query LIKE '%{agent_marker}%' OR query LIKE '%{editor_marker}%' \
         OR query LIKE '%{export_marker}%')"
    );
    support::wait_until("no statement of the test runs any more", async || {
        support::value(&pool, &running).await == "0"
    })
    .await;
}
