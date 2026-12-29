//! A database of its own for a test of the tools, and the calls on it.

use super::*;
use powview_core::connections::types::AiAccess;
use powview_core::postgres::Pool;
use support::cleanup::Cleanup;

/// The name of the connection that the tools use.
pub(crate) const LIVE: &str = "Live";
/// The size limit of an answer when the call names none.
const DEFAULT_CHARS: u64 = 6_000;

/// A new database on the test server, a connection for it named [`LIVE`], and two tokens. The
/// database is dropped at the end.
pub(crate) struct Live {
    /// The server under test.
    pub state: ApiState,
    /// The data folder of the server.
    pub dir: TestDir,
    /// The name of the database.
    pub database: String,
    /// A pool for the setup of the test.
    pub pool: Pool,
    /// A token that may write.
    pub writer: String,
    /// A token that may only read.
    pub reader: String,
    _cleanup: Cleanup,
}

impl Live {
    /// The database with the objects that `setup` creates, a script of statements. `None` without
    /// `POWVIEW_TEST_DATABASE_URL`. The test needs `#[tokio::test(flavor = "multi_thread")]`.
    pub(crate) async fn new(tag: &str, setup: &str) -> Option<Self> {
        let url = support::test_database_url()?;
        let database = format!("powview_mcp_{tag}_{}", std::process::id());
        let server = support::pool(&url);
        support::run(
            &server,
            &format!("CREATE DATABASE {database} TEMPLATE template0"),
        )
        .await;
        let cleanup = Cleanup::new(
            &url,
            vec![format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)")],
        );
        let own_url = in_database(&url, &database);
        let pool = support::pool(&own_url);
        if !setup.trim().is_empty() {
            support::run(&pool, setup).await;
        }

        let dir = TestDir::new(tag);
        let mut file = auth_file_with_admin().await;
        let mut make =
            |name: &str, scope| create_token(&mut file, name, scope, TokenConnections::All).token;
        let writer = make("writer", TokenScope::Write);
        let reader = make("reader", TokenScope::Read);
        save_auth(&dir, &file);
        support::seed_live_connection(&dir, &own_url, LIVE, AiAccess::Write).await;
        Some(Self {
            state: support::state(&dir).await,
            dir,
            database,
            pool,
            writer,
            reader,
            _cleanup: cleanup,
        })
    }

    /// Adds a connection for another database of the test server, or with another access.
    pub(crate) async fn add_connection(&mut self, name: &str, database: &str, access: AiAccess) {
        let url = support::test_database_url().expect("the test runs with a database");
        support::seed_live_connection(&self.dir, &in_database(&url, database), name, access).await;
        self.state = support::state(&self.dir).await;
    }

    /// The version of the test server, such as `170002`.
    pub(crate) async fn server_version(&self) -> u32 {
        support::value(&self.pool, "SHOW server_version_num")
            .await
            .parse()
            .expect("a number")
    }

    /// Runs a script of setup statements in the database.
    pub(crate) async fn run(&self, sql: &str) {
        support::run(&self.pool, sql).await;
    }

    /// The text of a call that must work, with the token that may write. The arguments get the
    /// connection [`LIVE`] unless they name another one, or the two sides of a comparison.
    pub(crate) async fn text(&self, tool: &str, arguments: Value) -> String {
        let (failed, text) = self.call(tool, arguments, &self.writer).await;
        assert!(!failed, "{tool} failed: {text}");
        text
    }

    /// The message of a call that must fail, with the token that may write.
    pub(crate) async fn failure(&self, tool: &str, arguments: Value) -> String {
        let (failed, text) = self.call(tool, arguments, &self.writer).await;
        assert!(failed, "{tool} did not fail: {text}");
        text
    }

    /// Calls a tool with a token. Returns whether it failed, and its text, which never is longer
    /// than the size limit of the call.
    pub(crate) async fn call(
        &self,
        tool: &str,
        mut arguments: Value,
        token: &str,
    ) -> (bool, String) {
        let map = arguments.as_object_mut().expect("arguments are an object");
        if !map.contains_key("left") && tool != "list_connections" {
            map.entry("connection").or_insert_with(|| LIVE.into());
        }
        let most = map.get("max_chars").map_or(DEFAULT_CHARS, |value| {
            value.as_u64().expect("max_chars is a number")
        });
        let (status, body) = call(&self.state, tool, &arguments, token).await;
        assert_eq!(status, StatusCode::OK, "{tool}: {body}");
        let result = &body["result"];
        assert!(result.is_object(), "{tool} {arguments}: {body}");
        let content = result["content"].as_array().expect("content");
        assert_eq!(content.len(), 1, "{tool}: {body}");
        assert!(result.get("structuredContent").is_none(), "{tool}: {body}");
        let text = text_of(result).to_owned();
        let length = text.chars().count() as u64;
        assert!(length <= most, "{tool}: {length} characters, limit {most}");
        (result["isError"].as_bool() == Some(true), text)
    }
}

/// The URL for another database on the same server.
fn in_database(url: &str, database: &str) -> String {
    let mut url = url::Url::parse(url).expect("the test database URL parses");
    url.set_path(database);
    url.into()
}
