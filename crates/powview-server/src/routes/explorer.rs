//! `/api/explorer`: schema and relation reads, and foreign-key labels.
//!
//! The reads cover schemas, schema objects, relations, relation details and DDL,
//! function and type definitions, the completion schema, the schema diagram and
//! foreign-key lookups. Each read takes its parameters from a typed query string
//! and reports the catalog as JSON. Foreign-key labels take a JSON body. The server
//! and database overview reads are in `routes::databases`.
//!
//! Paths:
//!
//! | Operation         | Method and path                        |
//! |-------------------|----------------------------------------|
//! | Schemas           | `GET  /api/explorer/schemas`           |
//! | Schema objects    | `GET  /api/explorer/schema-objects`    |
//! | Relations         | `GET  /api/explorer/relations`         |
//! | Relation details  | `GET  /api/explorer/relation-details`  |
//! | Relation DDL      | `GET  /api/explorer/relation-ddl`      |
//! | Object definition | `GET  /api/explorer/object-definition` |
//! | Completion schema | `GET  /api/explorer/completion-schema` |
//! | Lookup references | `GET  /api/explorer/lookup-references` |
//! | Foreign-key labels | `POST /api/explorer/reference-labels`  |
//! | Schema diagram    | `GET  /api/explorer/diagram`           |

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use powview_core::admin::diagram::{self, SchemaDiagram};
use powview_core::admin::introspect::{
    self, CompletionSchema, RelationDetails, RelationInfo, SchemaInfo, SchemaObjects,
};
use powview_core::query::lookup::{self, ReferenceLookup};

use self::body::ReferenceLabelsBody;
use self::query::{
    LookupReferencesQuery, ObjectDefinitionQuery, ObjectKind, RelationQuery, SchemaQuery,
    TargetQuery,
};
use crate::http::error::{ApiError, ErrorBody};
use crate::http::extract::{ApiJson, ApiQuery};
use crate::http::principal::BrowserUser;
use crate::http::state::ApiState;
use crate::routes::data_common::session_for;

mod body;
mod query;

/// The row limit of a foreign-key lookup when the query omits `limit`.
const LOOKUP_LIMIT_DEFAULT: u32 = 20;

/// `GET /api/explorer/schemas` → `SchemaInfo[]`.
#[utoipa::path(
    get,
    path = "/api/explorer/schemas",
    tag = "explorer",
    responses(
        (status = 200, description = "The schemas"),
        (status = 400, description = "A parameter is blank", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn schemas(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<TargetQuery>,
) -> Result<Json<Vec<SchemaInfo>>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, Some(&query.database)).await?;
    let schemas = introspect::list_schemas(&mut session).await?;
    Ok(Json(schemas))
}

/// `GET /api/explorer/schema-objects` → `SchemaObjects`.
#[utoipa::path(
    get,
    path = "/api/explorer/schema-objects",
    tag = "explorer",
    responses(
        (status = 200, description = "The schema objects"),
        (status = 400, description = "A parameter is blank", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn schema_objects(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<SchemaQuery>,
) -> Result<Json<SchemaObjects>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, Some(&query.database)).await?;
    let objects = introspect::list_schema_objects(&mut session, &query.schema).await?;
    Ok(Json(objects))
}

/// `GET /api/explorer/relations` → `RelationInfo[]`.
#[utoipa::path(
    get,
    path = "/api/explorer/relations",
    tag = "explorer",
    responses(
        (status = 200, description = "The relations"),
        (status = 400, description = "A parameter is blank", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn relations(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<TargetQuery>,
) -> Result<Json<Vec<RelationInfo>>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, Some(&query.database)).await?;
    let relations = introspect::list_relations(&mut session, None).await?;
    Ok(Json(relations))
}

/// `GET /api/explorer/relation-details` → `RelationDetails`.
#[utoipa::path(
    get,
    path = "/api/explorer/relation-details",
    tag = "explorer",
    responses(
        (status = 200, description = "The relation details"),
        (status = 400, description = "A parameter is blank", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such connection or relation", body = ErrorBody),
    )
)]
pub(crate) async fn relation_details(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<RelationQuery>,
) -> Result<Json<RelationDetails>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, Some(&query.database)).await?;
    let details = introspect::relation_details(&mut session, &query.schema, &query.table).await?;
    Ok(Json(details))
}

/// `GET /api/explorer/relation-ddl` → the DDL string.
#[utoipa::path(
    get,
    path = "/api/explorer/relation-ddl",
    tag = "explorer",
    responses(
        (status = 200, description = "The relation DDL"),
        (status = 400, description = "A parameter is blank", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such connection or relation", body = ErrorBody),
    )
)]
pub(crate) async fn relation_ddl(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<RelationQuery>,
) -> Result<Json<String>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, Some(&query.database)).await?;
    let ddl = introspect::relation_ddl(&mut session, &query.schema, &query.table).await?;
    Ok(Json(ddl))
}

/// `GET /api/explorer/object-definition` → the function or type definition.
#[utoipa::path(
    get,
    path = "/api/explorer/object-definition",
    tag = "explorer",
    responses(
        (status = 200, description = "The object definition"),
        (status = 400, description = "A parameter is invalid", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such connection or object", body = ErrorBody),
    )
)]
pub(crate) async fn object_definition(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<ObjectDefinitionQuery>,
) -> Result<Json<String>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, Some(&query.database)).await?;
    let definition = if query.kind == ObjectKind::Function {
        introspect::function_definition(&mut session, query.oid).await?
    } else {
        introspect::type_definition(&mut session, query.oid).await?
    };
    Ok(Json(definition))
}

/// `GET /api/explorer/completion-schema` → the completion schema.
#[utoipa::path(
    get,
    path = "/api/explorer/completion-schema",
    tag = "explorer",
    responses(
        (status = 200, description = "The completion schema"),
        (status = 400, description = "A parameter is blank", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn completion_schema(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<TargetQuery>,
) -> Result<Json<CompletionSchema>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, Some(&query.database)).await?;
    let schema = introspect::completion_schema(&mut session).await?;
    Ok(Json(schema))
}

/// `GET /api/explorer/lookup-references` → the matching foreign-key values.
#[utoipa::path(
    get,
    path = "/api/explorer/lookup-references",
    tag = "explorer",
    responses(
        (status = 200, description = "The lookup references"),
        (status = 400, description = "A parameter is invalid", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such connection, relation or column", body = ErrorBody),
    )
)]
pub(crate) async fn lookup_references(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<LookupReferencesQuery>,
) -> Result<Json<ReferenceLookup>, ApiError> {
    query.validate()?;
    let limit = query.limit.unwrap_or(LOOKUP_LIMIT_DEFAULT);
    let mut session = session_for(&state, &query.connection_id, Some(&query.database)).await?;
    let found = lookup::lookup_references(
        &mut session,
        &query.schema,
        &query.table,
        &query.column,
        &query.search,
        i64::from(limit),
    )
    .await?;
    Ok(Json(found))
}

/// `POST /api/explorer/reference-labels` → labels for key values.
#[utoipa::path(
    post,
    path = "/api/explorer/reference-labels",
    tag = "explorer",
    request_body = ReferenceLabelsBody,
    responses(
        (status = 200, description = "The foreign-key labels"),
        (status = 400, description = "Invalid input", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such connection, relation or column", body = ErrorBody),
    )
)]
pub(crate) async fn reference_labels(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiJson(body): ApiJson<ReferenceLabelsBody>,
) -> Result<Json<ReferenceLookup>, ApiError> {
    let body = body.validate()?;
    let mut session = session_for(&state, &body.connection_id, Some(&body.database)).await?;
    let labels = lookup::reference_labels(
        &mut session,
        &body.schema,
        &body.table,
        &body.column,
        &body.values,
    )
    .await?;
    Ok(Json(labels))
}

/// `GET /api/explorer/diagram` → `SchemaDiagram`.
#[utoipa::path(
    get,
    path = "/api/explorer/diagram",
    tag = "explorer",
    responses(
        (status = 200, description = "The schema diagram"),
        (status = 400, description = "A parameter is blank", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn diagram(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<SchemaQuery>,
) -> Result<Json<SchemaDiagram>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, Some(&query.database)).await?;
    let diagram = diagram::schema_diagram(&mut session, &query.schema).await?;
    Ok(Json(diagram))
}

/// The group's routes. The method router of each path lists its methods; a
/// wrong method is answered by the router's fallback (see `lib.rs`).
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/explorer/schemas", get(schemas))
        .route("/api/explorer/schema-objects", get(schema_objects))
        .route("/api/explorer/relations", get(relations))
        .route("/api/explorer/relation-details", get(relation_details))
        .route("/api/explorer/relation-ddl", get(relation_ddl))
        .route("/api/explorer/object-definition", get(object_definition))
        .route("/api/explorer/completion-schema", get(completion_schema))
        .route("/api/explorer/lookup-references", get(lookup_references))
        .route("/api/explorer/reference-labels", post(reference_labels))
        .route("/api/explorer/diagram", get(diagram))
}
