//! PostgreSQL integration for the pool registry.
//!
//! ```text
//! docker run -d --name p2a-pg -p 127.0.0.1:55433:5432 \
//!   -e POSTGRES_USER=demo -e POSTGRES_PASSWORD=demo -e POSTGRES_DB=shop postgres:17-alpine
//! cargo test -p powview-core --test pools -- --ignored --nocapture
//! ```

use std::sync::Arc;

use powview_core::pg_error::{PgErrorInfo, is_pg_error, pg_error_info, to_error_message};
use powview_core::pool::{PoolRegistry, client_config, test_connection};
use powview_core::types::{AiAccess, ConnectionColor, ConnectionConfig, SslMode};
use sqlx::postgres::PgPool;

fn address() -> (String, u16) {
    let raw =
        std::env::var("POWVIEW_TEST_PG_ADDR").unwrap_or_else(|_| "127.0.0.1:55433".to_owned());
    let (host, port) = raw.rsplit_once(':').expect("host:port");
    (host.to_owned(), port.parse().expect("port"))
}

fn connection(id: &str, read_only: bool) -> ConnectionConfig {
    let (host, port) = address();
    ConnectionConfig {
        id: id.to_owned(),
        name: "Pool test".to_owned(),
        color: ConnectionColor::Blue,
        host,
        port,
        database: "shop".to_owned(),
        user: "demo".to_owned(),
        password: None,
        password_env: Some("P2A_PG_PASSWORD".to_owned()),
        ssl: SslMode::Disable,
        read_only,
        production: false,
        ai_access: AiAccess::Read,
        ssh: None,
        managed: None,
        created_at: String::new(),
        last_used_at: None,
    }
}

fn same_pool(left: &PgPool, right: &PgPool) -> bool {
    Arc::ptr_eq(&left.connect_options(), &right.connect_options())
}

#[tokio::test]
#[ignore = "needs the p2a-pg fixture (see the module comment)"]
async fn pools_test_connect_and_close_like_the_reference() {
    // SAFETY: this test binary has one test, so no other test reads the
    // environment concurrently.
    unsafe { std::env::set_var("P2A_PG_PASSWORD", "demo") };
    let registry = PoolRegistry::new();

    let conn = connection("p2a", false);
    let first = registry
        .pool_for_connection(&conn, None)
        .await
        .expect("first pool");
    let one: i32 = sqlx::query_scalar("SELECT 1::int4")
        .fetch_one(first.pool())
        .await
        .expect("query");
    assert_eq!(one, 1);

    let second = registry
        .pool_for_connection(&conn, None)
        .await
        .expect("same pool");
    assert!(same_pool(&first.pool, &second.pool));
    assert_eq!(registry.connected_ids(), vec!["p2a".to_owned()]);

    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(second.pool())
        .await
        .expect("database");
    assert_eq!(database, "shop");

    // A different database is a different pool.
    let other_database = registry
        .pool_for_connection(&conn, Some("postgres"))
        .await
        .expect("other database");
    assert!(!same_pool(&first.pool, &other_database.pool));
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(other_database.pool())
        .await
        .expect("database");
    assert_eq!(database, "postgres");

    // RENAME/DROP close one database without touching the other.
    registry.close_database_pool("p2a", "shop").await;
    let after_close = registry
        .pool_for_connection(&conn, None)
        .await
        .expect("new pool");
    assert!(!same_pool(&first.pool, &after_close.pool));

    let app_name: String = sqlx::query_scalar("SELECT current_setting('application_name')::text")
        .fetch_one(after_close.pool())
        .await
        .expect("application_name");
    assert_eq!(app_name, "powview");

    // The reference's testConnection returns a value, not an error.
    let result = registry.test_saved_connection(&conn).await;
    assert!(result.ok, "{result:?}");
    assert!(result.latency_ms.is_some());
    assert!(
        result
            .server_version
            .as_deref()
            .is_some_and(|version| version.starts_with("17."))
    );
    assert_eq!(result.host_key, None);
    assert_eq!(result.error, None);

    // Read-only is a startup option, as in clientConfig.
    let read_only = connection("p2a-ro", true);
    let ro = registry
        .pool_for_connection(&read_only, None)
        .await
        .expect("read-only pool");
    let mode: String =
        sqlx::query_scalar("SELECT current_setting('default_transaction_read_only')::text")
            .fetch_one(ro.pool())
            .await
            .expect("read only");
    assert_eq!(mode, "on");
    let error = sqlx::query("CREATE TEMP TABLE p2a_write (id int)")
        .execute(ro.pool())
        .await
        .expect_err("read-only write");
    assert_eq!(pg_error_info(&error).code.as_deref(), Some("25006"));

    // A PostgreSQL error is shaped with SQLSTATE, severity and position.
    let error = sqlx::query("SELECT * FROM p2a_missing_table")
        .execute(after_close.pool())
        .await
        .expect_err("missing table");
    let info = pg_error_info(&error);
    assert_eq!(info.code.as_deref(), Some("42P01"));
    assert_eq!(info.severity.as_deref(), Some("ERROR"));
    assert_eq!(
        info.message,
        "relation \"p2a_missing_table\" does not exist"
    );
    assert!(to_error_message(&error).contains("does not exist"));
    assert!(is_pg_error(&error));

    // Changing the fingerprint replaces the pool.
    let mut changed = conn.clone();
    changed.read_only = true;
    let changed_pool = client_config(&changed, None, None).expect("config");
    assert!(changed_pool.options.get_options().is_some());
    let replaced = registry
        .pool_for_connection(&changed, None)
        .await
        .expect("replaced pool");
    assert!(!same_pool(&after_close.pool, &replaced.pool));

    // A network error shapes the same friendly message and code.
    let mut unreachable = conn.clone();
    unreachable.port = 1;
    let config = client_config(&unreachable, None, None).expect("config");
    let error = test_connection(&config).await.expect_err("unreachable");
    assert_eq!(error.code.as_deref(), Some("ECONNREFUSED"));
    assert_eq!(
        error.message,
        "Connection refused. Is PostgreSQL running, and can this machine reach it? (connect ECONNREFUSED 127.0.0.1:1)"
    );
    assert_eq!(
        PgErrorInfo::from_sqlx(&sqlx::Error::PoolTimedOut).message,
        "pool timed out while waiting for an open connection"
    );

    registry.close_pools("p2a").await;
    registry.close_pools("p2a-ro").await;
    assert!(registry.connected_ids().is_empty());
}
