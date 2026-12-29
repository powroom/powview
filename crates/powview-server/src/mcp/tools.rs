//! The tools, one module for each.
//!
//! A tool is a method of [`McpServer`] with the `#[tool]` attribute. Its arguments are a struct
//! whose field descriptions become the input schema, and unknown arguments are refused, so a
//! misspelled one is not ignored. The answer is built by [`super::text`].

mod by_schema;
mod check_data;
mod compare_baseline;
mod compare_data;
mod compare_schemas;
mod database_health;
mod describe_object;
mod explain;
mod list_activity;
mod list_connections;
mod list_databases;
mod list_saved_queries;
mod list_tables;
mod profile_table;
mod run_query;
mod run_saved_checks;
mod saved;
mod schema_relations;
mod search_objects;
mod test_change;
mod top_queries;

use rmcp::handler::server::router::tool::ToolRouter;

use super::McpServer;

/// Every tool of the server.
pub(super) fn router() -> ToolRouter<McpServer> {
    McpServer::check_data_router()
        + McpServer::compare_baseline_router()
        + McpServer::compare_data_router()
        + McpServer::compare_schemas_router()
        + McpServer::database_health_router()
        + McpServer::describe_object_router()
        + McpServer::explain_router()
        + McpServer::list_activity_router()
        + McpServer::list_connections_router()
        + McpServer::list_databases_router()
        + McpServer::list_saved_queries_router()
        + McpServer::list_tables_router()
        + McpServer::profile_table_router()
        + McpServer::run_query_router()
        + McpServer::run_saved_checks_router()
        + McpServer::schema_relations_router()
        + McpServer::search_objects_router()
        + McpServer::test_change_router()
        + McpServer::top_queries_router()
}
