//! Schema and relation reads over HTTP.
//!
//! Ports the introspection server functions in `src/api/explorer.functions.ts`
//! (`serverInfoFn` lives with the databases routes; the rest lives here) plus
//! `schemaDiagramFn`: schemas, schema objects, relations, relation details and
//! DDL, function/type definitions, the completion schema, the database
//! overview, reference lookups and labels. Reads validate like the reference
//! validators and report the catalog as JSON.

use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::any;

use crate::http::error::{ApiError, json_response};
use crate::http::principal::require_browser_user;
use crate::http::state::ApiState;
use crate::http::util::{decode_path, empty_response, guard_mutation};
use crate::routes::{input, zod};

mod body;

use self::body::ReferenceLabelsRequest;

/// One request.
pub(crate) async fn handle(
    State(state): State<ApiState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match route(state, &uri, &method, &headers, body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

#[allow(clippy::too_many_lines)]
async fn route(
    state: ApiState,
    uri: &Uri,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let tail = uri
        .path()
        .strip_prefix("/api/explorer")
        .unwrap_or(uri.path());
    let Some(decoded) = decode_path(tail) else {
        return Ok(empty_response(StatusCode::BAD_REQUEST));
    };
    let path = decoded.trim_matches('/');
    let segments: Vec<&str> = if path.is_empty() {
        Vec::new()
    } else {
        path.split('/').collect()
    };
    match (method.as_str(), segments.as_slice()) {
        ("GET", ["server-info"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            server_info(&state, uri).await
        }
        ("GET", ["schemas"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            schemas(&state, uri).await
        }
        ("GET", ["schema-objects"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            schema_objects(&state, uri).await
        }
        ("GET", ["relations"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            relations(&state, uri).await
        }
        ("GET", ["relation-details"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            relation_details(&state, uri).await
        }
        ("GET", ["relation-ddl"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            relation_ddl(&state, uri).await
        }
        ("GET", ["object-definition"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            object_definition(&state, uri).await
        }
        ("GET", ["completion-schema"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            completion_schema(&state, uri).await
        }
        ("GET", ["database-overview"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            database_overview(&state, uri).await
        }
        ("GET", ["lookup-references"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            lookup_references(&state, uri).await
        }
        ("POST", ["reference-labels"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            reference_labels(&state, headers, body).await
        }
        ("GET", ["diagram"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            diagram(&state, uri).await
        }
        _ => {
            let allowed: Option<&[&str]> = match segments.as_slice() {
                ["server-info"]
                | ["schemas"]
                | ["schema-objects"]
                | ["relations"]
                | ["relation-details"]
                | ["relation-ddl"]
                | ["object-definition"]
                | ["completion-schema"]
                | ["database-overview"]
                | ["lookup-references"]
                | ["diagram"] => Some(&["GET"]),
                ["reference-labels"] => Some(&["POST"]),
                _ => None,
            };
            match allowed {
                Some(methods) => Err(ApiError::method_not_allowed(methods)),
                None => Err(ApiError::not_found("No such explorer endpoint.")),
            }
        }
    }
}

/// Maps a core failure to the reference's 500 shape (the reference throws).
fn db_error(error: impl std::fmt::Display) -> ApiError {
    ApiError::Internal(error.to_string())
}

/// The `{ connectionId, database }` target of most reads.
fn target(uri: &Uri) -> Result<(String, String), ApiError> {
    Ok((
        input::string(uri, "connectionId")?,
        input::string(uri, "database")?,
    ))
}

/// `GET /api/explorer/server-info` → `ServerInfo`.
#[utoipa::path(
    get,
    path = "/api/explorer/server-info",
    tag = "explorer",
    responses(
        (status = 200, description = "The server info"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn server_info(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let (connection_id, database) = target(uri)?;
    let pooled = crate::routes::data_common::pool_for(state, &connection_id, &database).await?;
    let info = powview_core::introspect::get_server_info(pooled.pool())
        .await
        .map_err(db_error)?;
    json_response(&info, StatusCode::OK)
}

/// `GET /api/explorer/schemas` → `SchemaInfo[]`.
#[utoipa::path(
    get,
    path = "/api/explorer/schemas",
    tag = "explorer",
    responses(
        (status = 200, description = "The schemas"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn schemas(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let (connection_id, database) = target(uri)?;
    let pooled = crate::routes::data_common::pool_for(state, &connection_id, &database).await?;
    let schemas = powview_core::introspect::list_schemas(pooled.pool())
        .await
        .map_err(db_error)?;
    json_response(&schemas, StatusCode::OK)
}

/// `GET /api/explorer/schema-objects` → `SchemaObjects`.
#[utoipa::path(
    get,
    path = "/api/explorer/schema-objects",
    tag = "explorer",
    responses(
        (status = 200, description = "The schema objects"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn schema_objects(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let (connection_id, database) = target(uri)?;
    let schema = input::string(uri, "schema")?;
    let pooled = crate::routes::data_common::pool_for(state, &connection_id, &database).await?;
    let objects = powview_core::introspect::list_schema_objects(pooled.pool(), &schema)
        .await
        .map_err(db_error)?;
    json_response(&objects, StatusCode::OK)
}

/// `GET /api/explorer/relations` → `RelationInfo[]`.
#[utoipa::path(
    get,
    path = "/api/explorer/relations",
    tag = "explorer",
    responses(
        (status = 200, description = "The relations"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn relations(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let (connection_id, database) = target(uri)?;
    let pooled = crate::routes::data_common::pool_for(state, &connection_id, &database).await?;
    let relations = powview_core::introspect::list_all_relations(pooled.pool())
        .await
        .map_err(db_error)?;
    json_response(&relations, StatusCode::OK)
}

/// `GET /api/explorer/relation-details` → `RelationDetails`.
#[utoipa::path(
    get,
    path = "/api/explorer/relation-details",
    tag = "explorer",
    responses(
        (status = 200, description = "The relation details"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn relation_details(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let (connection_id, database, schema, table) = relation_target(uri)?;
    let pooled = crate::routes::data_common::pool_for(state, &connection_id, &database).await?;
    let details = powview_core::introspect::get_relation_details(pooled.pool(), &schema, &table)
        .await
        .map_err(db_error)?;
    json_response(&details, StatusCode::OK)
}

/// The `{ connectionId, database, schema, table }` target.
fn relation_target(uri: &Uri) -> Result<(String, String, String, String), ApiError> {
    let (connection_id, database) = target(uri)?;
    Ok((
        connection_id,
        database,
        input::string(uri, "schema")?,
        input::string(uri, "table")?,
    ))
}

/// `GET /api/explorer/relation-ddl` → the DDL string.
#[utoipa::path(
    get,
    path = "/api/explorer/relation-ddl",
    tag = "explorer",
    responses(
        (status = 200, description = "The relation DDL"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn relation_ddl(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let (connection_id, database, schema, table) = relation_target(uri)?;
    let pooled = crate::routes::data_common::pool_for(state, &connection_id, &database).await?;
    let ddl = powview_core::introspect::get_relation_ddl(pooled.pool(), &schema, &table)
        .await
        .map_err(db_error)?;
    json_response(&ddl, StatusCode::OK)
}

/// `GET /api/explorer/object-definition` → the function or type definition.
#[utoipa::path(
    get,
    path = "/api/explorer/object-definition",
    tag = "explorer",
    responses(
        (status = 200, description = "The object definition"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn object_definition(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let (connection_id, database) = target(uri)?;
    let kind = input::enum_field(uri, "kind", &["function", "type"])?;
    let oid_number = input::integer(uri, "oid")?;
    // The validator accepts any safe integer; PostgreSQL object ids are 32-bit.
    // A larger number fails the way the reference's query does.
    let oid = i32::try_from(oid_number).map_err(|_| {
        ApiError::Internal(format!(
            "value \"{oid_number}\" is out of range for type oid"
        ))
    })?;
    let pooled = crate::routes::data_common::pool_for(state, &connection_id, &database).await?;
    let definition = if kind == "function" {
        powview_core::introspect::get_function_definition(pooled.pool(), oid)
            .await
            .map_err(db_error)?
    } else {
        powview_core::introspect::get_type_definition(pooled.pool(), oid)
            .await
            .map_err(db_error)?
    };
    json_response(&definition, StatusCode::OK)
}

/// `GET /api/explorer/completion-schema` → the completion schema.
#[utoipa::path(
    get,
    path = "/api/explorer/completion-schema",
    tag = "explorer",
    responses(
        (status = 200, description = "The completion schema"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn completion_schema(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let (connection_id, database) = target(uri)?;
    let pooled = crate::routes::data_common::pool_for(state, &connection_id, &database).await?;
    let schema = powview_core::introspect::get_completion_schema(pooled.pool())
        .await
        .map_err(db_error)?;
    json_response(&schema, StatusCode::OK)
}

/// `GET /api/explorer/database-overview` → `DatabaseOverview`.
#[utoipa::path(
    get,
    path = "/api/explorer/database-overview",
    tag = "explorer",
    responses(
        (status = 200, description = "The database overview"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn database_overview(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let (connection_id, database) = target(uri)?;
    let pooled = crate::routes::data_common::pool_for(state, &connection_id, &database).await?;
    let overview = powview_core::introspect::get_database_overview(pooled.pool())
        .await
        .map_err(db_error)?;
    json_response(&overview, StatusCode::OK)
}

/// `GET /api/explorer/lookup-references` → the matching foreign-key values.
#[utoipa::path(
    get,
    path = "/api/explorer/lookup-references",
    tag = "explorer",
    responses(
        (status = 200, description = "The lookup references"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn lookup_references(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let (connection_id, database) = target(uri)?;
    let schema = input::string(uri, "schema")?;
    let table = input::string(uri, "table")?;
    let column = input::string(uri, "column")?;
    let search = input::string(uri, "search")?;
    zod::max_chars(&search, 200, "search")?;
    let limit = input::int_or(uri, "limit", 1, 100, 20)?;
    let pooled = crate::routes::data_common::pool_for(state, &connection_id, &database).await?;
    let found = powview_core::lookup::lookup_references(
        pooled.pool(),
        &schema,
        &table,
        &column,
        &search,
        limit,
    )
    .await
    .map_err(db_error)?;
    json_response(&found, StatusCode::OK)
}

/// `POST /api/explorer/reference-labels` → labels for key values.
#[utoipa::path(
    post,
    path = "/api/explorer/reference-labels",
    tag = "explorer",
    responses(
        (status = 200, description = "The reference labels"),
        (status = 400, description = "Invalid input"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn reference_labels(
    state: &ApiState,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let ReferenceLabelsRequest {
        connection_id,
        database,
        schema,
        table,
        column,
        values,
    } = input::read_json_body(headers, body).await?;
    let pooled = crate::routes::data_common::pool_for(state, &connection_id, &database).await?;
    let labels =
        powview_core::lookup::reference_labels(pooled.pool(), &schema, &table, &column, &values)
            .await
            .map_err(db_error)?;
    json_response(&labels, StatusCode::OK)
}

/// `GET /api/explorer/diagram` → `SchemaDiagram`.
#[utoipa::path(
    get,
    path = "/api/explorer/diagram",
    tag = "explorer",
    responses(
        (status = 200, description = "The schema diagram"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn diagram(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let (connection_id, database) = target(uri)?;
    let schema = input::string(uri, "schema")?;
    let pooled = crate::routes::data_common::pool_for(state, &connection_id, &database).await?;
    let diagram = powview_core::diagram::schema_diagram(pooled.pool(), &schema)
        .await
        .map_err(db_error)?;
    json_response(&diagram, StatusCode::OK)
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/explorer", any(handle))
        .route("/api/explorer/", any(handle))
        .route("/api/explorer/{*splat}", any(handle))
}
