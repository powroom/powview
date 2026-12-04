//! `/api/tokens`: the AI access page's API tokens.
//!
//! Port of `src/api/tokens.functions.ts` (`listTokensFn`, `createTokenFn`,
//! `revokeTokenFn`) and the token half of `src/server/auth.server.ts`, with the
//! connection-id mapping from `tokenConnectionIds` in `src/server/http/core.server.ts`.
//! The auth store keeps `auth.json`; this module validates the input and maps
//! the service errors.
//!
//! Paths:
//!
//! | server function | method and path        |
//! |-----------------|------------------------|
//! | `listTokensFn`  | `GET    /api/tokens`   |
//! | `createTokenFn` | `POST   /api/tokens`   |
//! | `revokeTokenFn` | `DELETE /api/tokens/{id}` |
//!
//! The create response is the only place the full token is shown; `auth.json`
//! stores its SHA-256 only, exactly like the reference.

use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::any;
use powview_core::auth_file::{ApiTokenInfo, TokenConnections, TokenScope};
use powview_core::store::{self, StoreError};
use powview_core::token::{self, CreateTokenOptions, CreatedToken, TokenError, TokenExpiry};
use serde::Serialize;
use utoipa::ToSchema;

use crate::http::auth_store::TokenStoreError;
use crate::http::error::{ApiError, json_response};
use crate::http::principal::UNAUTHENTICATED_MESSAGE;
use crate::http::state::ApiState;
use crate::http::util::{empty_response, guard_mutation, read_json};
use crate::routes::zod;

/// The `createTokenFn` body, before defaults.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct CreateTokenBody {
    /// The label; trimmed, 1-80 characters.
    pub name: String,
    /// `read`, `write` or `admin`; defaults to `read`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// `all`, or at least one connection id or exact name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connections: Option<serde_json::Value>,
    /// Whole days, or `null` for a token that never expires; omitted = 90.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_in_days: Option<serde_json::Value>,
}

/// The `createTokenFn` answer: the one-time secret and its public metadata.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct CreatedTokenBody {
    /// The full token; shown once and never stored.
    pub token: String,
    /// Everything that is stored and listed.
    #[schema(value_type = Object)]
    pub info: ApiTokenInfo,
}

/// One `/api/tokens` request.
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

async fn route(
    state: ApiState,
    uri: &axum::http::Uri,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let tail = uri.path().strip_prefix("/api/tokens").unwrap_or(uri.path());
    let Some(decoded) = crate::http::util::decode_path(tail) else {
        return Ok(empty_response(StatusCode::BAD_REQUEST));
    };
    let path = decoded.trim_matches('/');
    let segments: Vec<&str> = if path.is_empty() {
        Vec::new()
    } else {
        path.split('/').collect()
    };
    match (method.as_str(), segments.as_slice()) {
        ("GET", []) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            list(state).await
        }
        ("POST", []) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            create(state, headers, body).await
        }
        ("DELETE", [id]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            revoke(state, id).await
        }
        _ => match segments.as_slice() {
            [] => Err(ApiError::method_not_allowed(&["GET", "POST"])),
            [_] => Err(ApiError::method_not_allowed(&["DELETE"])),
            _ => Err(ApiError::not_found("No such token endpoint.")),
        },
    }
}

/// Requires a resolved principal after the endpoint and mutation checks.
async fn require_auth(state: &ApiState, headers: &HeaderMap) -> Result<(), ApiError> {
    match crate::http::principal::authenticate_parts(headers, false, state).await? {
        // The reference's browser gate checks the session cookie only: an
        // API token is not a credential here, whatever its scope.
        Some(powview_core::token::Principal::User { .. }) => Ok(()),
        Some(_) | None => Err(ApiError::unauthenticated(UNAUTHENTICATED_MESSAGE)),
    }
}

/// `GET /api/tokens` → `ApiTokenInfo[]`, newest first.
#[utoipa::path(
    get,
    path = "/api/tokens",
    tag = "tokens",
    responses(
        (status = 200, description = "The tokens, newest first"),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn list(state: ApiState) -> Result<Response, ApiError> {
    let tokens = state.auth().list_api_tokens().await;
    json_response(&tokens, StatusCode::OK)
}

/// `POST /api/tokens` `{ name, scope?, connections?, expiresInDays? }`.
#[utoipa::path(
    post,
    path = "/api/tokens",
    tag = "tokens",
    request_body = CreateTokenBody,
    responses(
        (status = 200, description = "The token and its metadata; the token is shown once", body = CreatedTokenBody),
        (status = 400, description = "Invalid input", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
        (status = 404, description = "A named connection does not exist", body = crate::http::error::ErrorBody),
        (status = 409, description = "A connection name is ambiguous", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn create(
    state: ApiState,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let value = read_json(headers, body).await?;
    let input = create_token_from_json(&value)?;
    let connections = resolve_connection_refs(input.connections).await?;
    let mut options = CreateTokenOptions::new(input.name);
    options.scope = input.scope;
    options.connections = connections;
    options.expires_in_days = input.expires_in_days;
    let created = state
        .auth()
        .create_api_token(options)
        .await
        .map_err(create_error)?;
    json_response(&created_body(created), StatusCode::OK)
}

/// `DELETE /api/tokens/{id}` → `{ ok: true }`.
#[utoipa::path(
    delete,
    path = "/api/tokens/{id}",
    tag = "tokens",
    params(("id" = String, Path, description = "The token id")),
    responses(
        (status = 200, description = "The token was revoked", body = crate::routes::auth::OkResponse),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
        (status = 404, description = "No such token", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn revoke(state: ApiState, id: &str) -> Result<Response, ApiError> {
    state
        .auth()
        .revoke_api_token(id)
        .await
        .map_err(revoke_error)?;
    json_response(
        &crate::routes::auth::OkResponse { ok: true },
        StatusCode::OK,
    )
}

/// The validated create body.
#[derive(Debug)]
struct CreateTokenInput {
    name: String,
    scope: TokenScope,
    connections: Option<Vec<String>>,
    expires_in_days: TokenExpiry,
}

/// The `createToken` schema, including the union rules for `connections` and
/// `expiresInDays`.
fn create_token_from_json(value: &serde_json::Value) -> Result<CreateTokenInput, ApiError> {
    let object = zod::object(value, "")?;
    let name = zod::trimmed(zod::string(object, "name", "")?);
    zod::min_chars(name, 1, "name", None)?;
    zod::max_chars(name, 80, "name")?;

    let scope = match zod::optional_enum_field(object, "scope", &["read", "write", "admin"], "")? {
        Some(scope) => token::parse_scope(scope)
            .map_err(|error| ApiError::bad_request(format!("scope: {error}")))?,
        None => TokenScope::Read,
    };

    let connections = match zod::get(object, "connections") {
        None => None,
        Some(value) => Some(connections_from_json(value)?),
    };

    let expires_in_days = match zod::get(object, "expiresInDays") {
        None => TokenExpiry::Default,
        Some(value) => expires_in_days_from_json(value)?,
    };

    Ok(CreateTokenInput {
        name: name.to_owned(),
        scope,
        connections,
        expires_in_days,
    })
}

/// The `connections` union: `'all'` or a non-empty array of trimmed strings.
///
/// The union reports the array's issue only when every issue lets the checks
/// continue (a length failure); a type failure inside the array makes both
/// options fail and reports the generic `Invalid input`, like `schema.ts`.
fn connections_from_json(value: &serde_json::Value) -> Result<Vec<String>, ApiError> {
    let literal_fails = value.as_str() != Some("all");
    if !literal_fails {
        return Ok(Vec::new());
    }
    match value {
        serde_json::Value::Array(items) => {
            if items.is_empty() {
                return Err(ApiError::bad_request(
                    "connections: Too small: expected array to have >=1 items",
                ));
            }
            let mut refs = Vec::with_capacity(items.len());
            let mut first_cont: Option<String> = None;
            for (index, item) in items.iter().enumerate() {
                let path = format!("connections.{index}");
                match item {
                    serde_json::Value::String(text) => {
                        let text = zod::trimmed(text);
                        if text.is_empty() {
                            first_cont.get_or_insert(format!(
                                "{path}: Too small: expected string to have >=1 characters"
                            ));
                        }
                        refs.push(text.to_owned());
                    }
                    other => {
                        // A non-continuing failure: the array option is not the
                        // single option that got past its type check.
                        let _ = other;
                        return Err(ApiError::bad_request("connections: Invalid input"));
                    }
                }
            }
            match first_cont {
                Some(message) => Err(ApiError::bad_request(message)),
                None => Ok(refs),
            }
        }
        _ => Err(ApiError::bad_request("connections: Invalid input")),
    }
}

/// The `expiresInDays` union: `null` or a whole number from 1 to 3650.
fn expires_in_days_from_json(value: &serde_json::Value) -> Result<TokenExpiry, ApiError> {
    if value.is_null() {
        return Ok(TokenExpiry::Never);
    }
    let number = match value {
        serde_json::Value::Number(number) => number,
        _ => return Err(ApiError::bad_request("expiresInDays: Invalid input")),
    };
    let Some(number) = number.as_f64() else {
        return Err(ApiError::bad_request("expiresInDays: Invalid input"));
    };
    if !number.is_finite() || number.fract() != 0.0 {
        return Err(ApiError::bad_request("expiresInDays: Invalid input"));
    }
    if number > zod::MAX_SAFE_INTEGER as f64 {
        return Err(ApiError::bad_request(format!(
            "expiresInDays: Too big: expected int to be <={}",
            zod::MAX_SAFE_INTEGER
        )));
    }
    if number < 1.0 {
        return Err(ApiError::bad_request(
            "expiresInDays: Too small: expected number to be >=1",
        ));
    }
    if number > 3650.0 {
        return Err(ApiError::bad_request(
            "expiresInDays: Too big: expected number to be <=3650",
        ));
    }
    Ok(TokenExpiry::Days(number as u32))
}

/// Maps ids or exact names to ids, like `tokenConnectionIds`. `None` and an
/// empty list both mean "all", which the caller's defaults already express.
async fn resolve_connection_refs(refs: Option<Vec<String>>) -> Result<TokenConnections, ApiError> {
    let Some(refs) = refs else {
        return Ok(TokenConnections::All);
    };
    if refs.is_empty() {
        return Ok(TokenConnections::All);
    }
    let connections = tokio::task::spawn_blocking(store::list_connections)
        .await
        .map_err(|error| ApiError::Internal(format!("could not load the connections: {error}")))?
        .map_err(store_error)?;
    let mut ids = Vec::with_capacity(refs.len());
    for reference in refs {
        let id = match_connection(&connections, &reference)?;
        ids.push(id);
    }
    Ok(TokenConnections::Ids(ids))
}

/// The reference's `matchConnection`: id first, then one exact name.
fn match_connection(
    connections: &[powview_core::types::ConnectionConfig],
    reference: &str,
) -> Result<String, ApiError> {
    if let Some(connection) = connections.iter().find(|c| c.id == reference) {
        return Ok(connection.id.clone());
    }
    let named: Vec<&powview_core::types::ConnectionConfig> = connections
        .iter()
        .filter(|connection| connection.name == reference)
        .collect();
    match named.as_slice() {
        [connection] => Ok(connection.id.clone()),
        [] => Err(ApiError::not_found(format!(
            "No connection matches \"{reference}\"."
        ))),
        _ => Err(ApiError::new(
            StatusCode::CONFLICT,
            "ambiguous_connection",
            format!("More than one connection is named \"{reference}\". Use its id instead."),
        )),
    }
}

/// The public create answer.
fn created_body(created: CreatedToken) -> CreatedTokenBody {
    CreatedTokenBody {
        token: created.token,
        info: created.info,
    }
}

/// The reference's store errors for token connection lookups.
fn store_error(error: StoreError) -> ApiError {
    match error {
        error @ (StoreError::ConnectionNotFound | StoreError::ConnectionMissing) => {
            ApiError::not_found(error.to_string())
        }
        StoreError::Managed => ApiError::Managed,
        other => ApiError::Internal(other.to_string()),
    }
}

/// Creating a token: service errors keep their message, as `withClientErrors`.
fn create_error(error: TokenStoreError) -> ApiError {
    match error {
        TokenStoreError::Token(error) => ApiError::Internal(error.to_string()),
        TokenStoreError::Store(error) => ApiError::Internal(error.to_string()),
    }
}

/// Revoking a missing token is a 404 in REST; the reference RPC throws.
fn revoke_error(error: TokenStoreError) -> ApiError {
    match error {
        TokenStoreError::Token(TokenError::NotFound) => ApiError::not_found("Token not found."),
        TokenStoreError::Token(error) => ApiError::Internal(error.to_string()),
        TokenStoreError::Store(error) => ApiError::Internal(error.to_string()),
    }
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/tokens", any(handle))
        .route("/api/tokens/", any(handle))
        .route("/api/tokens/{id}", any(handle))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn create_body_defaults_and_validates_like_the_reference() {
        let defaults = create_token_from_json(&json!({ "name": "  Agent  " })).expect("valid");
        assert_eq!(defaults.name, "Agent");
        assert_eq!(defaults.scope, TokenScope::Read);
        assert_eq!(defaults.connections, None);
        assert_eq!(defaults.expires_in_days, TokenExpiry::Default);

        assert_eq!(
            create_token_from_json(&json!({}))
                .expect_err("missing")
                .to_string(),
            "name: Invalid input: expected string, received undefined"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "   " }))
                .expect_err("empty")
                .to_string(),
            "name: Too small: expected string to have >=1 characters"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "scope": "root" }))
                .expect_err("scope")
                .to_string(),
            "scope: Invalid option: expected one of \"read\"|\"write\"|\"admin\""
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "connections": [] }))
                .expect_err("empty ids")
                .to_string(),
            "connections: Too small: expected array to have >=1 items"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "connections": ["   "] }))
                .expect_err("blank id")
                .to_string(),
            "connections.0: Too small: expected string to have >=1 characters"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "connections": ["a", 5] }))
                .expect_err("bad id")
                .to_string(),
            "connections: Invalid input"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "connections": 5 }))
                .expect_err("bad union")
                .to_string(),
            "connections: Invalid input"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "expiresInDays": 1.5 }))
                .expect_err("float")
                .to_string(),
            "expiresInDays: Invalid input"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "expiresInDays": 0 }))
                .expect_err("zero")
                .to_string(),
            "expiresInDays: Too small: expected number to be >=1"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "expiresInDays": 4000 }))
                .expect_err("high")
                .to_string(),
            "expiresInDays: Too big: expected number to be <=3650"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "expiresInDays": 30 }))
                .expect("days")
                .expires_in_days,
            TokenExpiry::Days(30)
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "expiresInDays": null }))
                .expect("never")
                .expires_in_days,
            TokenExpiry::Never
        );
    }
}
