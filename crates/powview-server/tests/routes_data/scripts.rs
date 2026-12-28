//! The script route: results, errors, runs that stop, and a request that is cut off.

use super::*;

#[tokio::test(flavor = "multi_thread")]
async fn a_script_answers_with_its_results_or_its_error() {
    let Some(data) = Data::new("query").await else {
        return;
    };
    let response = data
        .post(
            "/api/query",
            json!({"sql": "SELECT 1 AS n, true AS b, null AS z", "executionId": "shape"}),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let value = response.json();
    assert_eq!(value["error"], Value::Null);
    assert_eq!(value["rolledBack"], false);
    assert_eq!(value["cancelled"], false);
    assert_eq!(value["results"][0]["command"], "SELECT");
    assert_eq!(value["results"][0]["rowCount"], 1);
    assert_eq!(value["results"][0]["rows"], json!([["1", true, null]]));
    assert_eq!(value["results"][0]["fields"][0]["typeName"], "int4");
    assert_eq!(value["results"][0]["fields"][0]["kind"], "number");
    assert_eq!(value["results"][0]["fields"][1]["kind"], "boolean");

    // Two statements keep the script offsets and the statement text.
    let value = data
        .post(
            "/api/query",
            json!({"sql": "  SELECT 1;\n\nSELECT 2", "executionId": "two"}),
        )
        .await
        .json();
    assert_eq!(value["results"].as_array().map(Vec::len), Some(2));
    assert_eq!(value["results"][0]["from"], 2);
    assert_eq!(value["results"][0]["to"], 10);
    assert_eq!(value["results"][1]["from"], 13);

    // An error of a statement is in the result, with its place.
    let missing = format!("{}.missing", data.schema);
    let value = data
        .post(
            "/api/query",
            json!({"sql": format!("SELECT * FROM {missing}"), "executionId": "error"}),
        )
        .await
        .json();
    assert_eq!(value["error"]["code"], "42P01");
    assert_eq!(value["error"]["statementIndex"], 0);
    assert_eq!(value["error"]["position"], 14);
    assert_eq!(
        value["error"]["message"],
        format!("relation \"{missing}\" does not exist")
    );

    let value = data
        .post(
            "/api/query",
            json!({"sql": "SELECT generate_series(1, 5) AS n", "maxRows": 2, "executionId": "cut"}),
        )
        .await
        .json();
    assert_eq!(value["results"][0]["truncated"], true);
    assert_eq!(value["results"][0]["rowCount"], Value::Null);
    assert_eq!(value["results"][0]["command"], Value::Null);
    assert_eq!(value["results"][0]["rows"], json!([["1"], ["2"]]));

    let value = data
        .post(
            "/api/query",
            json!({"connectionId": data.read_only, "sql": "BEGIN", "executionId": "read-only"}),
        )
        .await
        .json();
    assert_eq!(
        value["error"]["message"],
        "This connection is read-only, so transaction statements (BEGIN, COMMIT, ROLLBACK, SET TRANSACTION, ...) are not allowed."
    );
    assert_eq!(value["error"]["statementIndex"], 0);

    let value = data
        .post(
            "/api/query",
            json!({"sql": "COPY t FROM STDIN", "executionId": "copy"}),
        )
        .await
        .json();
    assert!(
        value["error"]["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("COPY … FROM STDIN"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_can_be_stopped() {
    let Some(data) = Data::new("cancel").await else {
        return;
    };
    for path in ["/api/query", "/api/explain"] {
        let mark = object_name("cancel_mark");
        // Only the explain route takes `analyze`.
        let mut body =
            json!({"sql": format!("SELECT /* {mark} */ pg_sleep(30)"), "executionId": mark});
        if path == "/api/explain" {
            body["analyze"] = json!(true);
        }
        let (run, process) = data.start(path, &mark, body).await;
        let response = data.post("/api/cancel", json!({"executionId": mark})).await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.text());
        assert_eq!(response.json(), json!({"cancelled": true}));
        let value = run.await.expect("the request finishes").json();
        assert_eq!(value["cancelled"], true, "{path}");
        assert_eq!(value["error"]["message"], "Query cancelled");
        assert_eq!(value["error"]["code"], "57014");
        data.wait_for_end(process).await;
    }
    let response = data
        .post("/api/cancel", json!({"executionId": "never-started"}))
        .await;
    assert_eq!(response.json(), json!({"cancelled": false}));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_id_of_a_run_is_free_again_after_its_end() {
    let Some(data) = Data::new("busy").await else {
        return;
    };
    let id = object_name("busy_mark");
    let (run, _) = data
        .start(
            "/api/query",
            &id,
            json!({"sql": format!("SELECT /* {id} */ pg_sleep(30)"), "executionId": id}),
        )
        .await;
    let next = json!({"sql": "SELECT 1 AS one", "executionId": id});
    let refused = data.post("/api/query", next.clone()).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text());
    assert_eq!(refused.json()["error"]["code"], "already_running");

    data.post("/api/cancel", json!({"executionId": id})).await;
    let value = run.await.expect("the request finishes").json();
    assert_eq!(value["cancelled"], true);
    let value = data.post("/api/query", next).await.json();
    assert_eq!(value["results"][0]["rows"], json!([["1"]]));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_aborted_request_stops_its_statement() {
    let Some(data) = Data::new("abort").await else {
        return;
    };
    let mark = object_name("abort_mark");
    let (run, process) = data
        .start(
            "/api/query",
            &mark,
            json!({"sql": format!("SELECT /* {mark} */ pg_sleep(30)"), "executionId": mark}),
        )
        .await;
    run.abort();
    data.wait_for_end(process).await;
    // Its id is free, too.
    let response = data.post("/api/cancel", json!({"executionId": mark})).await;
    assert_eq!(response.json(), json!({"cancelled": false}));
}
