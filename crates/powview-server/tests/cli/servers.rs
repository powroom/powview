//! The answers of a server that the CLI does not expect, the local key, the MCP bridge and the
//! start of a server.

use super::*;

#[tokio::test]
async fn missing_and_damaged_local_key() {
    let server = Server::start("key").await;
    let cli = server.cli();
    // The local key is the file in the data folder. Without it, the commands
    // that need it say where they looked.
    let key_file = server.data.path().join("auth.json");
    let key_text = std::fs::read(&key_file).expect("auth.json exists");
    std::fs::remove_file(&key_file).expect("auth.json is removed");
    let data = server.data.path().display().to_string();
    cli.run(&["export", "nobody", "t", "--output", "-"])
        .await
        .replace(&data, "<data>")
        .expect(
            1,
            "",
            "No local key found in <data>/auth.json. Run this where POWVIEW_DATA_DIR points at pow/view's data folder.\n",
        );
    cli.run(&["conn", "list"]).await.expect(
        1,
        "",
        "Not signed in. Set POWVIEW_TOKEN to an API token, or run powview where POWVIEW_DATA_DIR points at pow/view's data folder.\nIn Docker: docker exec powview powview <command>.\n",
    );

    // A damaged key file is an error that names the file.
    std::fs::write(&key_file, "{").expect("the damaged file is written");
    cli.run(&["conn", "list"])
        .await
        .replace(&data, "<data>")
        .expect(
            1,
            "",
            "<data>/auth.json is not valid: the file is not valid JSON. Fix the file, or restore it from a backup.\n",
        );
    std::fs::write(&key_file, key_text).expect("the key file is restored");
}

/// A connect that gets no answer gives up after the connect timeout of ten seconds, and the message
/// says so. Only Linux drops the requests to a listener whose queue is full; other systems refuse
/// them.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_connect_without_an_answer_gives_up_after_the_connect_timeout() {
    // A listener that never accepts. Once its queue of finished connections is
    // full, the kernel drops new connection requests without a reply, so a
    // connect to it waits.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("the listener binds");
    let address = listener.local_addr().expect("the address is known");
    let mut queued = Vec::new();
    while let Ok(stream) = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        tokio::net::TcpStream::connect(address),
    )
    .await
    {
        queued.push(stream.expect("the queue takes the connection"));
    }
    let url = format!("http://{address}");
    let cli = common::Cli {
        url: url.clone(),
        data: std::env::temp_dir(),
        token: None,
    };
    let started = std::time::Instant::now();
    let run = cli.run(&["status"]).await;
    let waited = started.elapsed();
    run.expect(
        1,
        "",
        &format!(
            "Cannot reach pow/view at {url}. Is the server running? Set POWVIEW_URL if it runs somewhere else. Reason: no answer within 10 seconds.\n"
        ),
    );
    assert!(
        waited >= std::time::Duration::from_secs(10),
        "the connect gave up after {waited:?}"
    );
}

#[tokio::test]
async fn answers_of_the_wrong_shape_and_a_path_prefix() {
    let fake = fake::start(vec![
        Route {
            method: "GET",
            path: "/api/auth/state",
            status: 200,
            body: "{}".into(),
            truncate: false,
            stall: false,
        },
        Route {
            method: "GET",
            path: "/api/v1/connections",
            status: 200,
            body: "{\"not\":\"a list\"}".into(),
            truncate: false,
            stall: false,
        },
        Route {
            method: "POST",
            path: "/api/v1/query",
            status: 200,
            body: r#"{"columns":[{"name":"n","type":"int4"}],"rows":[{"n":3}],"rowCount":1,"truncated":false,"durationMs":1,"command":"SELECT"}"#.into(),
            truncate: false,
            stall: false,
        },
        Route {
            method: "POST",
            path: "/powview/api/v1/query",
            status: 200,
            body: r#"{"columns":[{"name":"n","type":"int4"}],"rows":[{"m":"3"}],"rowCount":1,"truncated":false,"durationMs":1,"command":"SELECT"}"#.into(),
            truncate: false,
            stall: false,
        },
        Route {
            method: "GET",
            path: "/powview/api/v1/connections",
            status: 200,
            body: "[]".into(),
            truncate: false,
            stall: false,
        },
    ]);
    let data = TestDir::new("shape");
    let cli = common::Cli {
        url: fake.url.clone(),
        data: data.path().to_owned(),
        token: Some("token".to_owned()),
    };
    cli.run(&["status"]).await.expect(
        1,
        "",
        "pow/view sent an unexpected answer: missing field `authEnabled`. Is the server the same version as this command?\n",
    );
    cli.run(&["conn", "list"]).await.expect(
        1,
        "",
        "pow/view sent an unexpected answer: invalid value, expected a sequence. Is the server the same version as this command?\n",
    );
    cli.run(&["query", "c", "select 3 as n"]).await.expect(
        1,
        "",
        "pow/view sent an unexpected answer: rows.0.n: invalid value, expected a string. Is the server the same version as this command?\n",
    );

    let prefixed = common::Cli {
        url: format!("{}/powview/", fake.url),
        data: data.path().to_owned(),
        token: Some("token".to_owned()),
    };
    prefixed.run(&["conn", "list"]).await.expect(
        0,
        "No connections yet. Add one with: powview conn add <url>\n",
        "",
    );
    prefixed.run(&["query", "c", "select 3 as n"]).await.expect(
        1,
        "",
        "pow/view sent an unexpected answer: a row has no value for column n. Is the server the same version as this command?\n",
    );
    let without_slash = common::Cli {
        url: format!("{}/powview", fake.url),
        data: data.path().to_owned(),
        token: Some("token".to_owned()),
    };
    without_slash.run(&["conn", "list"]).await.expect(
        0,
        "No connections yet. Add one with: powview conn add <url>\n",
        "",
    );
}

#[tokio::test]
async fn mcp_bridge_passes_lines_through() {
    // The SDK reads request ids up to i64::MAX. A larger id is refused by the server, so the id here
    // is the largest that it reads, and still too large for an f64.
    let server = Server::start("mcp").await;
    let cli = server.cli();
    let lines = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":9223372036854775807,\"method\":\"ping\"}\n",
        "not json\n",
        "\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
    );
    let run = cli.run_stdin(&["mcp"], lines.as_bytes()).await;
    assert_eq!(run.code, Some(0), "stderr: {:?}", run.stderr);
    assert_eq!(run.stderr, "");
    // The bridge reads the next line while the ping runs, so the two lines may come in either order.
    let mut printed: Vec<&str> = run.stdout.lines().collect();
    printed.sort_unstable();
    let mut expected = [
        "{\"jsonrpc\":\"2.0\",\"id\":9223372036854775807,\"result\":{}}",
        "{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32700,\"message\":\"Parse error\"}}",
    ];
    expected.sort_unstable();
    assert_eq!(printed, expected);
}

#[tokio::test]
async fn startup_leaves_the_local_key_in_place() {
    // A request is answered only once the state is ready, and the key file is
    // written before that. Every test above depends on this order.
    let server = Server::start("startup").await;
    assert!(server.data.path().join("auth.json").is_file());
    server
        .cli()
        .run(&["status"])
        .await
        .replace(&server.url, "<url>")
        .expect(
            0,
            "Server: <url>\nAuth enabled: yes\nAdmin set up: yes\nCLI access: ok\n",
            "",
        );
}

#[tokio::test]
async fn a_second_server_on_the_same_address_ends_and_changes_nothing() {
    let server = Server::start("second").await;
    let parent = TestDir::new("second-folder");
    let data = parent.path().join("data");
    let run = common::Cli {
        url: String::new(),
        data: data.clone(),
        token: None,
    }
    .run_with(
        &["serve", "--port", &server.port.to_string()],
        &[("HOST", "127.0.0.1")],
        None,
    )
    .await;
    assert_eq!(run.code, Some(1), "{run:?}");
    let expected = format!("could not listen on 127.0.0.1, port {}: ", server.port);
    assert!(run.stdout.contains(&expected), "{run:?}");
    // The log is no terminal, so it has no color codes.
    assert!(!run.stdout.contains('\u{1b}'), "{run:?}");
    assert!(!data.exists(), "the data folder is not created");
    // The first server still works.
    assert_eq!(server.cli().run(&["status"]).await.code, Some(0));
}

/// A slim Linux image has no certificates. Only what checks a certificate may fail there: the server
/// starts, its update check has no answer, and the commands reach an `http` address.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_system_without_certificates_runs_the_server_and_the_commands() {
    let folder = TestDir::new("no-certificates");
    let empty = folder.path().join("empty.pem");
    std::fs::write(&empty, "").expect("the empty file is written");
    let empty = empty.to_str().expect("a UTF-8 path");
    let server = Server::start_with(
        "no-certificates",
        &[
            ("SSL_CERT_FILE", empty),
            ("POWVIEW_UPDATE_CHECK", "on"),
            ("POWVIEW_UPDATE_URL", "https://127.0.0.1:1/release"),
        ],
    )
    .await;

    let answer = reqwest::Client::new()
        .get(format!("{}/api/update-info", server.url))
        .header("x-powview-local-key", server.local_key())
        .send()
        .await
        .expect("the server answers");
    assert_eq!(answer.status(), reqwest::StatusCode::OK);
    let info: Value = answer.json().await.expect("a JSON answer");
    assert_eq!(info["latest"], Value::Null);

    let status = server
        .cli()
        .run_with(&["status"], &[("SSL_CERT_FILE", empty)], None)
        .await;
    assert_eq!(status.code, Some(0), "{status:?}");

    // An https address needs the certificates, and the message says that there are none.
    common::Cli {
        url: "https://127.0.0.1:1".to_owned(),
        data: folder.path().to_owned(),
        token: None,
    }
    .run_with(&["status"], &[("SSL_CERT_FILE", empty)], None)
    .await
    .expect(
        1,
        "",
        "Cannot create the HTTP client: unexpected error: No CA certificates were loaded from the system.\n",
    );
}

/// The local key opens everything, so it goes only to the address that `POWVIEW_URL` names.
#[tokio::test]
async fn a_redirect_is_not_followed_and_the_message_names_its_target() {
    let target = Server::start("redirect").await;
    let location = format!("{}/api/auth/state", target.url);
    let answer = axum::response::Redirect::temporary(&location);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a local port is free");
    let url = format!(
        "http://{}",
        listener.local_addr().expect("the address is known")
    );
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new().fallback(move || std::future::ready(answer.clone())),
        )
        .await
    });
    let cli = common::Cli {
        url: url.clone(),
        data: target.data.path().to_owned(),
        token: None,
    };
    for command in [&["status"][..], &["conn", "list"]] {
        cli.run(command).await.expect(
            1,
            "",
            &format!(
                "{url} redirects to {location}. Set POWVIEW_URL to the address where pow/view runs.\n"
            ),
        );
    }
    task.abort();
}
