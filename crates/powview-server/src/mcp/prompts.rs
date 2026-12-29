//! The ready-made prompts. A client offers them to the person who uses the agent, for example as a
//! slash command. Each one is a task that combines several tools.

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{PromptMessage, Role};
use rmcp::{prompt, prompt_router};
use schemars::JsonSchema;
use serde::Deserialize;

use super::McpServer;

/// The arguments of `audit_data`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AuditDataArgs {
    /// Connection name.
    connection: String,
    /// Only this schema. Default: every schema.
    schema: Option<String>,
}

/// The arguments of `find_slow_queries`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FindSlowQueriesArgs {
    /// Connection name.
    connection: String,
}

/// The arguments of `review_migration`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReviewMigrationArgs {
    /// Connection name.
    connection: String,
    /// The SQL of the migration.
    sql: String,
}

#[prompt_router(vis = "pub(super)")]
impl McpServer {
    /// Look for wrong data: duplicates, orphaned rows, odd values and unusual days.
    #[prompt(title = "Audit the data")]
    async fn audit_data(&self, Parameters(args): Parameters<AuditDataArgs>) -> Vec<PromptMessage> {
        let scope = match args.schema {
            Some(schema) => format!(", schema \"{schema}\""),
            None => String::new(),
        };
        task(format!(
            "Look for wrong data on the pow/view connection \"{}\"{scope}.
1. Run check_data and run_saved_checks.
2. For each finding, look at the table with profile_table and at some of the rows with run_query, and decide whether the data is really wrong or has a good reason.
3. Report the real problems, the worst first: the table and column, how many rows, an example, the likely cause, and a query that shows the rows. Name what you ruled out and what could not be checked.
Do not change any data.",
            args.connection
        ))
    }

    /// Find the queries that cost the most time, and what makes them faster.
    #[prompt(title = "Find slow queries")]
    async fn find_slow_queries(
        &self,
        Parameters(args): Parameters<FindSlowQueriesArgs>,
    ) -> Vec<PromptMessage> {
        task(format!(
            "Find the slow queries on the pow/view connection \"{}\" and how to make them faster.
1. Run top_queries by total time, and again sorted by the other orders it offers.
2. For the heaviest ones, run explain with the query_id. Look for scans of large tables, wrong row estimates and sorts on disk.
3. When an index could help, prove it: run explain with try_index and compare the costs. Check with describe_object that no existing index already does it.
4. Report for each query: what it costs now, why, the exact change, and the cost with it. Name queries that run very often with few rows each, because the application should send them once.
Do not create any index.",
            args.connection
        ))
    }

    /// Try a migration without keeping it, and judge its risks.
    #[prompt(title = "Review a migration")]
    async fn review_migration(
        &self,
        Parameters(args): Parameters<ReviewMigrationArgs>,
    ) -> Vec<PromptMessage> {
        task(format!(
            "Review this migration for the pow/view connection \"{}\". Do not apply it.
1. Look at the tables it touches with describe_object, including what references them.
2. Run it with test_change, which always rolls back. Note which statements lock or rewrite a table and for how long.
3. Compare the change with the indexes that describe_object shows: every new foreign key needs an index on its columns, and no index should exist twice. database_health does not see the change, because it was rolled back.
4. Report whether it is safe: errors, locks that block the application, data that is lost, and what cannot be undone. Propose a safer version when there is one.

{}",
            args.connection, args.sql
        ))
    }
}

/// A prompt of one message from the user.
fn task(text: String) -> Vec<PromptMessage> {
    vec![PromptMessage::new_text(Role::User, text)]
}
