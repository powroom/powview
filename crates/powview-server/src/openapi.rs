//! The OpenAPI document for `/api/v1`.
//!
//! Every mounted handler is listed in `paths(...)`; the schemas in
//! `components(...)` are the response bodies. Add a handler here when its route
//! module is merged into [`crate::build_router`].

use utoipa::OpenApi;

use crate::http::auth_store::AuthState;
use crate::http::error::{ErrorBody, ErrorDetail};
use crate::routes::auth::{OkResponse, PasswordReset};
use crate::routes::health::Health;

/// OpenAPI metadata collected from the handlers annotated in this crate.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "pow/view API",
        description = "HTTP API for pow/view, a web manager for PostgreSQL.",
        license(
            name = "Apache-2.0",
            url = "https://www.apache.org/licenses/LICENSE-2.0"
        )
    ),
    paths(
        crate::routes::health::healthz,
        crate::routes::auth::auth_state,
        crate::routes::auth::reset_password,
        // --- Phase 5C-1 ---
        crate::routes::session::session_state,
        crate::routes::session::login,
        crate::routes::session::setup,
        crate::routes::session::logout,
        crate::routes::session::change_password,
        crate::routes::tokens::list,
        crate::routes::tokens::create,
        crate::routes::tokens::revoke,
        crate::routes::connections::list,
        crate::routes::connections::get,
        crate::routes::connections::create,
        crate::routes::connections::update,
        crate::routes::connections::delete,
        crate::routes::connections::connected,
        crate::routes::connections::disconnect,
        crate::routes::connections::touch,
        crate::routes::connections::test,
        crate::routes::activity::list,
        crate::routes::activity::signal,
        crate::routes::db_health::health,
        crate::routes::audit::list,
        crate::routes::update::info,
        // --- Phase 5C-3 ---
        crate::routes::query::query,
        crate::routes::query::cancel_request,
        crate::routes::grid::rows_request,
        crate::routes::grid::count_request,
        crate::routes::apply::handle,
        crate::routes::explain::handle,
        crate::routes::import::handle,
        // --- Phase 5E ---
        crate::routes::databases::list,
        crate::routes::databases::create_options,
        crate::routes::databases::server_info,
        crate::routes::databases::overview,
        crate::routes::databases::create,
        crate::routes::databases::alter,
        crate::routes::databases::drop,
        crate::routes::roles::details,
        crate::routes::roles::names,
        crate::routes::roles::create,
        crate::routes::roles::alter,
        crate::routes::roles::drop,
        crate::routes::roles::privileges,
        crate::routes::roles::apply_privileges,
        crate::routes::explorer::server_info,
        crate::routes::explorer::schemas,
        crate::routes::explorer::schema_objects,
        crate::routes::explorer::relations,
        crate::routes::explorer::relation_details,
        crate::routes::explorer::relation_ddl,
        crate::routes::explorer::object_definition,
        crate::routes::explorer::completion_schema,
        crate::routes::explorer::database_overview,
        crate::routes::explorer::lookup_references,
        crate::routes::explorer::reference_labels,
        crate::routes::explorer::diagram,
        crate::routes::saved::list_queries,
        crate::routes::saved::create_query,
        crate::routes::saved::update_query,
        crate::routes::saved::delete_query,
        crate::routes::saved::list_views,
        crate::routes::saved::list_views_for_database,
        crate::routes::saved::create_view,
        crate::routes::saved::update_view,
        crate::routes::saved::delete_view
    ),
    components(schemas(
        Health,
        AuthState,
        ErrorBody,
        ErrorDetail,
        PasswordReset,
        OkResponse,
        // --- Phase 5C-1 ---
        crate::routes::session::Credentials,
        crate::routes::session::PasswordChange,
        crate::routes::tokens::CreateTokenBody,
        crate::routes::tokens::CreatedTokenBody,
        crate::routes::connections::ConnectionIdBody,
        crate::routes::connections::TestConnectionBody,
        crate::routes::connections::ConnectionInputBody,
        crate::routes::activity::SignalBackendBody,
        crate::routes::update::ReleaseInfoBody,
        crate::routes::update::UpdateInfoBody
    ))
)]
pub struct ApiDoc;
