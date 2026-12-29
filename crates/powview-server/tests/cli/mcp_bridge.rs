//! The stdio side of `powview mcp`. Most tests answer each request of a fake
//! server by hand, so each step waits for a real event and no sleep stands in
//! for one. The last test sends 2026-07-28 messages to the real server.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};

use crate::common::{Cli, Server};
use crate::fake::{self, Arrival, Manual};
use crate::support::TestDir;

/// The protocol version of messages that carry the SEP-2243 headers.
const PROTOCOL_2026: &str = "2026-07-28";

/// The longest that a step waits for the bridge or the fake server.
const WAIT: Duration = Duration::from_secs(30);

/// The message of a refused token, as the CLI prints it.
const REFUSED: &str = "The server did not accept the token in POWVIEW_TOKEN. It may be revoked or expired, or belong to another server.";

/// A `powview mcp` child with its standard streams piped.
struct Bridge {
    /// The child process.
    child: Child,
    /// Its input. `None` once the input is closed.
    stdin: Option<ChildStdin>,
    /// Its output, one line at a time.
    stdout: tokio::io::Lines<BufReader<ChildStdout>>,
}

impl Bridge {
    /// Starts the bridge against `cli`'s server.
    async fn start(cli: &Cli) -> Self {
        let mut command = cli.command(&["mcp"], &[]);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("the bridge starts");
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("stdout is piped")).lines();
        Self {
            child,
            stdin,
            stdout,
        }
    }

    /// Writes one message as one line.
    async fn send(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("the input is open");
        stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .expect("the line is written");
    }

    /// Closes the input, as the end of the agent's stream does.
    fn close_input(&mut self) {
        self.stdin = None;
    }

    /// The next line that the bridge prints.
    async fn next_line(&mut self) -> String {
        tokio::time::timeout(WAIT, self.stdout.next_line())
            .await
            .expect("the bridge prints a line within 30 seconds")
            .expect("stdout reads")
            .expect("the bridge prints a line before it ends")
    }

    /// Closes the input and waits for the end. Returns the exit code, the lines
    /// printed after the last one the test read, and stderr.
    async fn finish(mut self) -> (Option<i32>, Vec<String>, String) {
        self.close_input();
        let mut rest = Vec::new();
        while let Some(line) = tokio::time::timeout(WAIT, self.stdout.next_line())
            .await
            .expect("the bridge ends within 30 seconds")
            .expect("stdout reads")
        {
            rest.push(line);
        }
        let mut stderr = String::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            pipe.read_to_string(&mut stderr)
                .await
                .expect("stderr reads");
        }
        let status = tokio::time::timeout(WAIT, self.child.wait())
            .await
            .expect("the bridge ends within 30 seconds")
            .expect("the bridge is waited for");
        (status.code(), rest, stderr)
    }
}

/// The requests of a [`Manual`] server, taken by a part of their body. A request
/// that is not wanted yet waits in the list until it is taken.
struct Arrivals {
    /// The fake server.
    manual: Manual,
    /// Requests received but not taken yet.
    pending: Vec<Arrival>,
}

impl Arrivals {
    /// Starts a fake server that the test answers.
    fn new() -> Self {
        Self {
            manual: fake::start_manual(),
            pending: Vec::new(),
        }
    }

    /// The next request whose body contains `needle`.
    fn take(&mut self, needle: &str) -> Arrival {
        if let Some(index) = self
            .pending
            .iter()
            .position(|arrival| arrival.body.contains(needle))
        {
            return self.pending.remove(index);
        }
        loop {
            let arrival = self
                .manual
                .arrivals
                .recv_timeout(WAIT)
                .expect("the bridge sends the request within 30 seconds");
            if arrival.body.contains(needle) {
                return arrival;
            }
            self.pending.push(arrival);
        }
    }
}

/// The runner for a bridge against the fake server at `url`.
fn cli_for(url: &str, data: &TestDir, token: Option<&str>) -> Cli {
    Cli {
        url: url.to_owned(),
        data: data.path().to_owned(),
        token: token.map(str::to_owned),
    }
}

/// A `tools/call` of `name` in the 2026-07-28 form, with request `id`.
fn call_2026(id: u32, name: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{name}","arguments":{{}},"_meta":{{"io.modelcontextprotocol/protocolVersion":"{PROTOCOL_2026}"}}}}}}"#
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_2026_call_sends_the_sep_2243_headers_and_the_message_as_it_came() {
    let mut arrivals = Arrivals::new();
    let data = TestDir::new("mcp-2026-headers");
    let mut bridge = Bridge::start(&cli_for(&arrivals.manual.url, &data, None)).await;
    let line = call_2026(1, "list_tables");
    bridge.send(&line).await;

    let call = arrivals.take(r#""id":1"#);
    assert_eq!((call.method.as_str(), call.path.as_str()), ("POST", "/mcp"));
    assert_eq!(call.body, line);
    assert_eq!(call.header("mcp-protocol-version"), Some(PROTOCOL_2026));
    assert_eq!(call.header("mcp-method"), Some("tools/call"));
    assert_eq!(call.header("mcp-name"), Some("list_tables"));
    assert_eq!(call.header("x-powview-agent-scope"), Some("read"));
    call.answer(200, r#"{"jsonrpc":"2.0","id":1,"result":{}}"#);

    assert_eq!(
        bridge.next_line().await,
        r#"{"jsonrpc":"2.0","id":1,"result":{}}"#
    );
    assert_eq!(bridge.finish().await, (Some(0), Vec::new(), String::new()));
}

#[tokio::test(flavor = "multi_thread")]
async fn server_discover_sends_its_method_and_no_name() {
    let mut arrivals = Arrivals::new();
    let data = TestDir::new("mcp-discover-headers");
    let mut bridge = Bridge::start(&cli_for(&arrivals.manual.url, &data, None)).await;
    bridge
        .send(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"server/discover","params":{{"_meta":{{"io.modelcontextprotocol/protocolVersion":"{PROTOCOL_2026}","io.modelcontextprotocol/clientCapabilities":{{}}}}}}}}"#
        ))
        .await;

    let discover = arrivals.take(r#""id":2"#);
    assert_eq!(discover.header("mcp-protocol-version"), Some(PROTOCOL_2026));
    assert_eq!(discover.header("mcp-method"), Some("server/discover"));
    assert_eq!(discover.header("mcp-name"), None);
    discover.answer(200, r#"{"jsonrpc":"2.0","id":2,"result":{}}"#);
    assert_eq!(
        bridge.next_line().await,
        r#"{"jsonrpc":"2.0","id":2,"result":{}}"#
    );
    assert_eq!(bridge.finish().await.0, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn initialize_fixes_the_version_of_the_next_requests_and_gates_them() {
    let mut arrivals = Arrivals::new();
    let data = TestDir::new("mcp-initialize");
    let mut bridge = Bridge::start(&cli_for(&arrivals.manual.url, &data, None)).await;
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
    bridge.send(init).await;
    // The bridge holds this request until the answer of `initialize` has come.
    bridge
        .send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
        .await;

    let first = arrivals.take(r#""id":1"#);
    assert_eq!(first.body, init);
    assert_eq!(first.header("mcp-protocol-version"), None);
    first.answer(
        200,
        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"s","version":"1"}}}"#,
    );
    assert_eq!(
        bridge.next_line().await,
        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"s","version":"1"}}}"#
    );

    let list = arrivals.take(r#""id":2"#);
    assert_eq!(list.header("mcp-protocol-version"), Some("2025-06-18"));
    assert_eq!(list.header("mcp-method"), None);
    list.answer(200, r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#);
    assert_eq!(
        bridge.next_line().await,
        r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#
    );
    assert_eq!(bridge.finish().await.0, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_jsonrpc_error_of_the_server_is_printed_as_its_answer() {
    let mut arrivals = Arrivals::new();
    let data = TestDir::new("mcp-400");
    let mut bridge = Bridge::start(&cli_for(&arrivals.manual.url, &data, None)).await;
    bridge.send(&call_2026(3, "missing")).await;

    arrivals.take(r#""id":3"#).answer(
        400,
        r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"Invalid params"}}"#,
    );
    assert_eq!(
        bridge.next_line().await,
        r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"Invalid params"}}"#
    );
    assert_eq!(bridge.finish().await, (Some(0), Vec::new(), String::new()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_token_stays_an_error_of_the_bridge() {
    let mut arrivals = Arrivals::new();
    let data = TestDir::new("mcp-401");
    let cli = cli_for(
        &arrivals.manual.url,
        &data,
        Some("powview_not-accepted-value"),
    );
    let mut bridge = Bridge::start(&cli).await;
    bridge
        .send(r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#)
        .await;

    arrivals.take(r#""id":7"#).answer(
        401,
        r#"{"error":{"code":"unauthenticated","message":"Send a pow/view API token or the local key."}}"#,
    );
    assert_eq!(
        bridge.next_line().await,
        format!(r#"{{"jsonrpc":"2.0","id":7,"error":{{"code":-32000,"message":"{REFUSED}"}}}}"#)
    );
    assert_eq!(
        bridge.finish().await,
        (Some(0), Vec::new(), format!("{REFUSED}\n"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_request_does_not_hold_up_the_next_one() {
    let mut arrivals = Arrivals::new();
    let data = TestDir::new("mcp-concurrent");
    let mut bridge = Bridge::start(&cli_for(&arrivals.manual.url, &data, None)).await;
    bridge
        .send(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
        .await;
    bridge
        .send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
        .await;

    // Request 2 is answered before request 1, so the bridge must print it first.
    // Request 1 is answered only after the line of request 2 has been read.
    let second = arrivals.take(r#""id":2"#);
    second.answer(200, r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#);
    assert_eq!(
        bridge.next_line().await,
        r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#
    );
    arrivals
        .take(r#""id":1"#)
        .answer(200, r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#);
    assert_eq!(
        bridge.next_line().await,
        r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#
    );
    assert_eq!(bridge.finish().await, (Some(0), Vec::new(), String::new()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_request_closes_its_connection_and_prints_nothing() {
    let mut arrivals = Arrivals::new();
    let data = TestDir::new("mcp-cancel");
    let mut bridge = Bridge::start(&cli_for(&arrivals.manual.url, &data, None)).await;
    bridge
        .send(r#"{"jsonrpc":"2.0","id":5,"method":"tools/list"}"#)
        .await;
    let list = arrivals.take(r#""id":5"#);
    // An id that is not running is ignored.
    bridge
        .send(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":99}}"#)
        .await;
    bridge
        .send(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":5,"reason":"stop"}}"#)
        .await;

    list.closed
        .recv_timeout(WAIT)
        .expect("the connection of the cancelled request closes");
    assert_eq!(bridge.finish().await, (Some(0), Vec::new(), String::new()));
}

#[tokio::test(flavor = "multi_thread")]
async fn ids_are_compared_as_json_values() {
    let mut arrivals = Arrivals::new();
    let data = TestDir::new("mcp-id-types");
    let mut bridge = Bridge::start(&cli_for(&arrivals.manual.url, &data, None)).await;
    bridge
        .send(r#"{"jsonrpc":"2.0","id":"7","method":"tools/list"}"#)
        .await;
    let text_id = arrivals.take(r#""id":"7""#);
    // The number 7 is not the string "7": this cancel finds nothing.
    bridge
        .send(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}}"#)
        .await;
    // The bridge reads the lines in order, so this request is handled after the cancel.
    bridge
        .send(r#"{"jsonrpc":"2.0","id":8,"method":"ping"}"#)
        .await;
    arrivals
        .take(r#""id":8"#)
        .answer(200, r#"{"jsonrpc":"2.0","id":8,"result":{}}"#);
    assert_eq!(
        bridge.next_line().await,
        r#"{"jsonrpc":"2.0","id":8,"result":{}}"#
    );

    text_id.answer(200, r#"{"jsonrpc":"2.0","id":"7","result":{"tools":[]}}"#);
    assert_eq!(
        bridge.next_line().await,
        r#"{"jsonrpc":"2.0","id":"7","result":{"tools":[]}}"#
    );
    assert_eq!(bridge.finish().await, (Some(0), Vec::new(), String::new()));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_end_of_stdin_waits_for_the_running_request() {
    let mut arrivals = Arrivals::new();
    let data = TestDir::new("mcp-eof");
    let mut bridge = Bridge::start(&cli_for(&arrivals.manual.url, &data, None)).await;
    bridge
        .send(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
        .await;
    bridge.close_input();

    arrivals
        .take(r#""id":1"#)
        .answer(200, r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#);
    assert_eq!(
        bridge.next_line().await,
        r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#
    );
    assert_eq!(bridge.finish().await, (Some(0), Vec::new(), String::new()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_a_header_cannot_carry_is_sent_as_base64() {
    let mut arrivals = Arrivals::new();
    let data = TestDir::new("mcp-name-encoded");
    let mut bridge = Bridge::start(&cli_for(&arrivals.manual.url, &data, None)).await;
    let line = call_2026(9, "tbl é");
    bridge.send(&line).await;

    let call = arrivals.take(r#""id":9"#);
    assert_eq!(call.body, line);
    assert_eq!(call.header("mcp-name"), Some("=?base64?dGJsIMOp?="));
    call.answer(200, r#"{"jsonrpc":"2.0","id":9,"result":{}}"#);
    assert_eq!(
        bridge.next_line().await,
        r#"{"jsonrpc":"2.0","id":9,"result":{}}"#
    );
    assert_eq!(bridge.finish().await, (Some(0), Vec::new(), String::new()));
}

#[tokio::test]
async fn the_real_server_answers_2026_messages_with_the_headers_it_checks() {
    let server = Server::start("mcp-2026").await;
    let message = |id: u32, method: &str, name: Option<&str>| {
        let mut params = json!({ "_meta": {
            "io.modelcontextprotocol/protocolVersion": PROTOCOL_2026,
            "io.modelcontextprotocol/clientCapabilities": {},
        }});
        if let Some(name) = name {
            params["name"] = name.into();
        }
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string()
    };
    let lines = [
        message(1, "server/discover", None),
        message(2, "tools/list", None),
        message(3, "tools/call", Some("list_connections")),
        message(4, "tools/call", Some("tbl é")),
    ]
    .join("\n");
    let run = server
        .cli()
        .run_with(&["mcp"], &[], Some(lines.as_bytes()))
        .await;
    assert_eq!(run.code, Some(0), "stderr: {:?}", run.stderr);
    assert_eq!(run.stderr, "");
    // The requests run at the same time, so their answers come in any order.
    let mut answers: Vec<Value> = run
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line is JSON"))
        .collect();
    answers.sort_by_key(|answer| answer["id"].as_i64());
    let [discovered, listed, called, unknown] = answers.as_slice() else {
        panic!("four answers: {:?}", run.stdout);
    };
    assert_eq!(
        discovered["result"]["capabilities"],
        json!({ "prompts": {}, "tools": {} })
    );
    assert_eq!(listed["result"]["tools"].as_array().map(Vec::len), Some(19));
    assert_eq!(called["result"]["isError"], false, "{called}");
    // The server reads the encoded name, finds that it matches the body, and has no such tool.
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
    // The requests of an agent do not fill the log.
    let log = server.log();
    assert!(log.contains("pow/view running at"), "{log}");
    assert!(!log.contains("rmcp"), "{log}");
}
