//! The saved connections, the tokens and the audit log, and the refusals of the CLI.

use super::*;

#[tokio::test]
async fn status_connections_tokens_and_audit() {
    let server = Server::start("basic").await;
    let cli = server.cli();

    cli.run(&["status"])
        .await
        .replace(&server.url, "<url>")
        .expect(
            0,
            "Server: <url>\nAuth enabled: yes\nAdmin set up: yes\nCLI access: ok\n",
            "",
        );
    cli.run(&["status", "--json"])
        .await
        .replace(&server.url, "<url>")
        .expect(
            0,
            "{\n  \"url\": \"<url>\",\n  \"state\": {\n    \"authEnabled\": true,\n    \"setupRequired\": false,\n    \"authenticated\": false,\n    \"username\": null\n  },\n  \"cliAccess\": true\n}\n",
            "",
        );
    cli.run(&["conn", "list"]).await.expect(
        0,
        "No connections yet. Add one with: powview conn add <url>\n",
        "",
    );

    let added = cli
        .run(&["conn", "add", UNREACHABLE_URL, "--name", "Shop", "--json"])
        .await;
    let shop = json_id(&added.stdout);
    added.replace(&shop, "<shop>").expect(
        0,
        "{\n  \"id\": \"<shop>\",\n  \"name\": \"Shop\",\n  \"color\": \"blue\",\n  \"host\": \"127.0.0.1\",\n  \"port\": 1,\n  \"database\": \"shop\",\n  \"user\": \"app\",\n  \"ssl\": \"disable\",\n  \"readOnly\": false,\n  \"production\": false,\n  \"aiAccess\": \"read\",\n  \"managed\": false,\n  \"createdAt\": \"<time>------------------\",\n  \"hasPassword\": true\n}\n",
        "",
    );

    let other = json_id(
        &cli.run(&["conn", "add", UNREACHABLE_URL, "--name", "Other", "--json"])
            .await
            .stdout,
    );
    let listed = cli.run(&["conn", "list"]).await;
    let expected_list = format!(
        "ID        NAME   HOST         DATABASE  USER  AI    READ ONLY  PROD  ACCESS  MANAGED\n\
         {other}  Other  127.0.0.1:1  shop      app   read  no         no    write   no\n\
         {shop}  Shop   127.0.0.1:1  shop      app   read  no         no    write   no\n"
    );
    listed.expect(0, &expected_list, "");

    cli.run(&["conn", "edit", "Other", "--name", "Renamed"])
        .await
        .expect(0, "Updated Renamed.\n", "");
    cli.run(&["conn", "test", "Shop"]).await.expect(
        1,
        "",
        "Failed: Connection refused. Is PostgreSQL running, and can this machine reach it? (127.0.0.1:1)\n",
    );
    cli.run(&["conn", "remove", "Renamed"]).await.expect(
        1,
        "",
        "Pass --yes to remove without a prompt when there is no terminal.\n",
    );
    cli.run(&["conn", "remove", "Renamed", "--yes"])
        .await
        .expect(0, "Removed Renamed.\n", "");

    let created = cli
        .run(&[
            "token",
            "create",
            "demo",
            "--scope",
            "read",
            "--expires",
            "30d",
        ])
        .await;
    let token = created
        .stdout
        .lines()
        .next()
        .expect("the token line")
        .to_owned();
    let token_id = created
        .stdout
        .lines()
        .find(|line| line.starts_with("ID "))
        .and_then(|line| line.split_whitespace().nth(1))
        .expect("the id line")
        .to_owned();
    created
        .replace(&token, "<token>")
        .replace(&token_id, "<token-id>")
        .expect(
            0,
            "<token>\n\nSave this token now. It is shown only once.\nID           <token-id>\nName         demo\nScope        read\nConnections  all\nExpires      <time>------------- (in 29 days)\n",
            "",
        );
    cli.run(&["token", "list"]).await.expect(
        0,
        &format!(
            "ID        NAME  PREFIX        SCOPE  CONNECTIONS  CREATED              LAST USED  EXPIRES\n{token_id}  demo  {}  read   all          <time>-------------  never      in 29 days\n",
            &token[..12]
        ),
        "",
    );
    cli.run(&["token", "revoke", &token_id]).await.expect(
        0,
        &format!("Revoked token {token_id}.\n"),
        "",
    );
    cli.run(&["token", "list"]).await.expect(
        0,
        "No API tokens yet. Create one with: powview token create <name>\n",
        "",
    );
    cli.run(&["audit"])
        .await
        .expect(0, "No audit entries yet.\n", "");

    cli.run_stdin(&["admin", "reset-password", "--password-stdin"], b"x\n")
        .await
        .expect(1, "", "Password must be at least 8 characters.\n");
    cli.run_stdin(
        &["admin", "reset-password", "--password-stdin"],
        b"another correct password\n",
    )
    .await
    .expect(
        0,
        "Admin password changed. Existing sign-ins are signed out.\n",
        "",
    );
}
#[tokio::test]
async fn refusals_and_missing_credentials() {
    let server = Server::start("refusals").await;
    let cli = server.cli();

    cli.run(&["conn", "add", "mysql://h/d"]).await.expect(
        1,
        "",
        "That is not a valid PostgreSQL connection URL. A valid one looks like postgres://user:password@host:5432/database?sslmode=require.\n",
    );

    let reader = cli
        .run(&["token", "create", "reader", "--scope", "read", "--json"])
        .await;
    let reader: Value = serde_json::from_str(&reader.stdout).expect("JSON");
    let reader_token = reader["token"].as_str().expect("a token").to_owned();
    let as_reader = [("POWVIEW_TOKEN", reader_token.as_str())];
    cli.run_with(&["conn", "add", UNREACHABLE_URL], &as_reader, None)
        .await
        .expect(
            1,
            "",
            "This token cannot change connections. It needs the admin scope.\n",
        );
    cli.run_with(&["conn", "list"], &as_reader, None)
        .await
        .expect(
            0,
            "No connections yet. Add one with: powview conn add <url>\n",
            "",
        );

    cli.run(&["tables", "nobody"])
        .await
        .expect(1, "", "No connection matches \"nobody\".\n");
}

#[tokio::test]
async fn a_refused_token_is_named_as_refused() {
    let server = Server::start("refused-token").await;
    let cli = server.cli();
    let created = cli
        .run(&["token", "create", "gone", "--scope", "read"])
        .await;
    let token = created
        .stdout
        .lines()
        .next()
        .expect("the token line")
        .to_owned();
    let token_id = created
        .stdout
        .lines()
        .find(|line| line.starts_with("ID "))
        .and_then(|line| line.split_whitespace().nth(1))
        .expect("the id line")
        .to_owned();
    cli.run(&["token", "revoke", &token_id]).await.expect(
        0,
        &format!("Revoked token {token_id}.\n"),
        "",
    );

    let refused = "The server did not accept the token in POWVIEW_TOKEN. It may be revoked or expired, or belong to another server.\n";
    let as_refused = [("POWVIEW_TOKEN", token.as_str())];
    cli.run_with(&["conn", "list"], &as_refused, None)
        .await
        .expect(1, "", refused);
    cli.run_with(&["status"], &as_refused, None)
        .await
        .replace(&server.url, "<url>")
        .expect(
            0,
            &format!(
                "Server: <url>\nAuth enabled: yes\nAdmin set up: yes\nCLI access: no (see the sign-in hint)\n{refused}"
            ),
            "",
        );
}

#[tokio::test]
async fn an_mcp_call_with_a_refused_token_names_the_token() {
    let fake = fake::start(vec![Route {
        method: "POST",
        path: "/mcp",
        status: 401,
        body: "{}".into(),
        truncate: false,
        stall: false,
    }]);
    let data = TestDir::new("mcp-refused");
    let cli = common::Cli {
        url: fake.url.clone(),
        data: data.path().to_owned(),
        token: Some("powview_not-accepted-value".to_owned()),
    };
    let refused = "The server did not accept the token in POWVIEW_TOKEN. It may be revoked or expired, or belong to another server.";
    cli.run_stdin(
        &["mcp"],
        b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n",
    )
    .await
    .expect(
        0,
        &format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":7,\"error\":{{\"code\":-32000,\"message\":\"{refused}\"}}}}\n"
        ),
        &format!("{refused}\n"),
    );
}
#[tokio::test]
async fn a_server_that_cannot_be_reached_is_reported() {
    let port = support::free_port();
    let url = format!("http://127.0.0.1:{port}");
    let cli = common::Cli {
        url: url.clone(),
        data: std::env::temp_dir(),
        token: None,
    };
    cli.run(&["conn", "list"]).await.replace(&url, "<url>").expect(
        1,
        "",
        "Cannot reach pow/view at <url>. Is the server running? Set POWVIEW_URL if it runs somewhere else. Reason: client error (Connect): tcp connect error: Connection refused (os error 111).\n",
    );
    cli.run(&["status"]).await.replace(&url, "<url>").expect(
        1,
        "",
        "Cannot reach pow/view at <url>. Is the server running? Set POWVIEW_URL if it runs somewhere else. Reason: client error (Connect): tcp connect error: Connection refused (os error 111).\n",
    );
}
#[tokio::test]
async fn a_url_setting_with_another_scheme_is_refused() {
    let data = TestDir::new("setting");
    let cli = common::Cli {
        url: "ftp://example.test".to_owned(),
        data: data.path().to_owned(),
        token: None,
    };
    cli.run(&["conn", "list"]).await.expect(
        1,
        "",
        "POWVIEW_URL must start with http:// or https://. Fix it or unset it.\n",
    );
}
#[tokio::test]
async fn names_with_reserved_characters_and_non_utf8_stdin() {
    let server = Server::start("names").await;
    let cli = server.cli();
    let name = "a/b %?  é";
    let added = cli
        .run(&["conn", "add", UNREACHABLE_URL, "--name", name])
        .await;
    let id = added
        .stdout
        .strip_prefix(&format!("Added {name} (id "))
        .and_then(|rest| rest.strip_suffix(").\n"))
        .expect("the added id")
        .to_owned();
    added
        .replace(&id, "<id>")
        .expect(0, &format!("Added {name} (id <id>).\n"), "");
    cli.run(&["conn", "edit", name, "--name", "Next/ü?x"])
        .await
        .expect(0, "Updated Next/ü?x.\n", "");
    cli.run(&["conn", "test", "Next/ü?x"]).await.expect(
        1,
        "",
        "Failed: Connection refused. Is PostgreSQL running, and can this machine reach it? (127.0.0.1:1)\n",
    );
    cli.run(&["tables", "Next/ü?x"]).await.expect(
        1,
        "",
        "Connection refused. Is PostgreSQL running, and can this machine reach it? (127.0.0.1:1)\n",
    );
    cli.run(&["conn", "remove", "Next/ü?x", "--yes"])
        .await
        .expect(0, "Removed Next/ü?x.\n", "");

    // Standard input that is not UTF-8 is refused before anything is sent.
    cli.run_stdin(
        &[
            "conn",
            "add",
            UNREACHABLE_URL,
            "--password-stdin",
            "--name",
            "Bytes",
        ],
        b"p\xff\n",
    )
    .await
    .expect(1, "", "The standard input is not UTF-8 text.\n");
    let list = cli.run(&["conn", "list"]).await;
    assert!(!list.stdout.contains("Bytes"), "{list:?}");
}
