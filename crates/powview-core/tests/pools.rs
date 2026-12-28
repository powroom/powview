//! The pools of saved connections and the connection test, against a real server (see `common`).

mod common;

use powview_core::connections::draft::test_draft_connection;
use powview_core::connections::secret::encrypt_secret;
use powview_core::connections::types::ConnectionConfig;
use powview_core::postgres::{PgError, Pool};

use common::folder::Folder;

/// The database and the server process of the pool's next connection.
async fn session(pool: &Pool) -> (String, i32) {
    let mut connection = pool.get().await.expect("connects");
    let row = connection
        .query_one(
            "SELECT current_database()::text AS database, pg_backend_pid() AS pid",
            &[],
        )
        .await
        .expect("a row");
    (
        row.get("database").expect("a name"),
        row.get("pid").expect("a number"),
    )
}

#[tokio::test]
async fn each_database_has_its_own_pool_until_it_is_closed() {
    let folder = Folder::new("pools-databases");
    let settings = folder.settings();
    let Some(connection) = common::connection(&settings) else {
        return;
    };
    let id = connection.id.as_str();
    let registry = folder.registry();
    let pool = async |database: Option<&str>| {
        let pooled = registry.pool_for_connection(&connection, database).await;
        pooled.expect("a pool").pool().clone()
    };

    let own = pool(None).await;
    assert!(
        registry.connected_ids().is_empty(),
        "nothing is connected yet"
    );
    let (database, process) = session(&own).await;
    assert_eq!(database, connection.database);
    assert_eq!(registry.connected_ids(), [id]);
    assert_eq!(session(&pool(None).await).await.1, process, "the same pool");

    let other = pool(Some("postgres")).await;
    assert_eq!(session(&other).await.0, "postgres");
    registry.close_database_pool(id, "postgres").await;
    assert!(matches!(other.get().await, Err(PgError::PoolClosed)));
    assert_eq!(session(&own).await.1, process, "the other pool stays");

    registry.close_pools(id).await;
    assert!(registry.connected_ids().is_empty());
    assert!(matches!(own.get().await, Err(PgError::PoolClosed)));
}

#[tokio::test]
async fn a_read_only_connection_refuses_to_write() {
    let folder = Folder::new("pools-read-only");
    let settings = folder.settings();
    let Some(connection) = common::connection(&settings) else {
        return;
    };
    let connection = ConnectionConfig {
        read_only: true,
        ..connection
    };
    let registry = folder.registry();
    let pooled = registry.pool_for_connection(&connection, None).await;
    let mut session = pooled
        .expect("a pool")
        .pool()
        .get()
        .await
        .expect("connects");
    let error = session
        .execute("CREATE TEMP TABLE powview_test_write (id int)")
        .await
        .expect_err("a write");
    assert_eq!(error.code(), Some("25006"), "{error}");
}

#[tokio::test]
async fn a_connection_test_answers_with_the_version_or_the_reason() {
    let folder = Folder::new("pools-test");
    let settings = folder.settings();
    let Some(connection) = common::connection(&settings) else {
        return;
    };
    let registry = folder.registry();
    for result in [
        registry.test_saved_connection(&connection).await,
        test_draft_connection(&settings, &connection).await,
    ] {
        assert!(result.ok, "{result:?}");
        assert!(result.latency_ms.is_some());
        assert!(
            result
                .server_version
                .is_some_and(|version| !version.is_empty())
        );
        assert_eq!((result.host_key, result.error), (None, None));
    }

    let wrong_password = ConnectionConfig {
        password: Some(encrypt_secret(&settings, "a guess").expect("encrypts")),
        ..connection.clone()
    };
    let no_password = ConnectionConfig {
        password: None,
        ..connection.clone()
    };
    let no_server = ConnectionConfig {
        port: 1,
        ..connection.clone()
    };
    let address =
        |connection: &ConnectionConfig| format!("{}:{}", connection.host, connection.port);
    for (connection, reason) in [
        (&wrong_password, "password authentication failed".to_owned()),
        (
            &no_password,
            format!(
                "The server at {} asks for a password.",
                address(&no_password)
            ),
        ),
        (
            &no_server,
            format!(
                "Connection refused. Is PostgreSQL running, and can this machine reach it? ({})",
                address(&no_server)
            ),
        ),
    ] {
        let result = registry.test_saved_connection(connection).await;
        assert!(!result.ok);
        let error = result.error.expect("a reason");
        assert!(error.contains(&reason), "{error}");
        assert_eq!((result.latency_ms, result.server_version), (None, None));
    }
    assert!(
        registry.connected_ids().is_empty(),
        "a test keeps nothing open"
    );
}
