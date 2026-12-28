//! Typed request extractors for the axum route groups.
//!
//! Each extractor wraps the axum extractor that does the work and turns its
//! rejection into [`ApiError`], so a handler returns one error type
//! and every failure has the `{ "error": { "code", "message" } }` body.
//!
//! | Extractor       | Wraps            | Rejection                                  |
//! |-----------------|------------------|--------------------------------------------|
//! | [`ApiJson`]     | `axum::Json`     | 400 `invalid_json` or `invalid_request`    |
//! | [`ApiQuery`]    | `axum::Query`    | 400 `invalid_request`                      |
//! | [`ApiPath`]     | `axum::Path`     | 400 `invalid_request`                      |
//!
//! [`ApiJson`] also refuses a body that is too large (400 `body_too_large`), that stands still (408
//! `request_timeout`) or that the client stops sending (400 `aborted`).
//!
//! The value types of [`crate::http::values`] (names, references and text rules) are applied while
//! a request is read, so a wrong value is a 400 that names the field.
//!
//! The authentication extractors live in [`crate::http::principal`]. The
//! cross-site check is a layer of the whole route group, see
//! [`crate::http::util::cross_site_check`].

use axum::body::Bytes;
use axum::extract::rejection::{
    BytesRejection, FailedToBufferBody, JsonRejection, PathRejection, QueryRejection,
};
use axum::extract::{FromRequest, FromRequestParts, Json, Path, Query, Request};
use axum::http::StatusCode;
use axum::http::request::Parts;
use serde::Deserialize;
use serde::de::value::MapAccessDeserializer;
use serde::de::{DeserializeOwned, MapAccess, Visitor};
use std::fmt;
use std::marker::PhantomData;
use std::str::FromStr;

use super::error::{ApiError, ErrorCode};
use super::request_body::{idle_timeout_error, is_idle_timeout};

/// A JSON request body, deserialized into `T`.
///
/// The body is read as JSON whatever the `Content-Type` says, so a script that
/// sends `application/x-www-form-urlencoded` gets the same answer as one that
/// sends `application/json`. The browser's rule, that a request with the session
/// cookie must send `application/json`, is a layer of its own, see
/// [`session_json_rule`](crate::http::util::session_json_rule).
///
/// An empty body, or one of ASCII white space only, is read as `{}`, so a route
/// whose fields are all optional needs no body. A body that is malformed is a
/// 400 `invalid_json`. A body of the wrong shape is a 400 `invalid_request` with
/// a message that names the problem (serde's text, such as ``missing field
/// `name` ``). The body must be the last extractor of a handler. The 1 MB cap
/// comes from the router, see `build_router`.
#[derive(Debug)]
pub struct ApiJson<T>(pub T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(request, state).await?;
        let text: &[u8] = if bytes.trim_ascii().is_empty() {
            b"{}"
        } else {
            &bytes
        };
        let Json(ObjectOnly(value)) = Json::<ObjectOnly<T>>::from_bytes(text)?;
        Ok(Self(value))
    }
}

/// A value that must be a JSON object. Serde reads a JSON array into a struct
/// by position, so without this a body `["a", "b"]` would fill the fields of a
/// struct body. Any other JSON type is a type error before `T` is read.
#[derive(Debug)]
pub(crate) struct ObjectOnly<T>(pub(crate) T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for ObjectOnly<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ObjectVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = ObjectOnly<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                T::deserialize(MapAccessDeserializer::new(map)).map(ObjectOnly)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(PhantomData))
    }
}

/// The query string, deserialized into `T`.
#[derive(Debug)]
pub struct ApiQuery<T>(pub T);

impl<S, T> FromRequestParts<S> for ApiQuery<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Query(value) = Query::<T>::from_request_parts(parts, state).await?;
        Ok(Self(value))
    }
}

/// The path parameters, deserialized into `T` (a single `String` for one `{name}`).
#[derive(Debug)]
pub struct ApiPath<T>(pub T);

impl<S, T> FromRequestParts<S> for ApiPath<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Send,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Path(value) = Path::<T>::from_request_parts(parts, state).await?;
        Ok(Self(value))
    }
}

/// [`Json::from_bytes`] fails only with the two data rejections: the text is not JSON, or it
/// is JSON of the wrong shape.
impl From<JsonRejection> for ApiError {
    fn from(rejection: JsonRejection) -> Self {
        match rejection {
            JsonRejection::JsonDataError(error) => Self::bad_request(error.body_text()),
            JsonRejection::JsonSyntaxError(error) => Self::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidJson,
                error.body_text(),
            ),
            other => Self::internal(other),
        }
    }
}

impl From<BytesRejection> for ApiError {
    fn from(rejection: BytesRejection) -> Self {
        match rejection {
            BytesRejection::FailedToBufferBody(FailedToBufferBody::LengthLimitError(_)) => {
                Self::body_too_large()
            }
            // The body stood still for too long, see `request_body::BODY_IDLE_LIMIT`.
            BytesRejection::FailedToBufferBody(failed) if is_idle_timeout(&failed) => {
                idle_timeout_error()
            }
            // hyper could not read the body to its end: the client is gone, or it broke the protocol.
            BytesRejection::FailedToBufferBody(FailedToBufferBody::UnknownBodyError(_)) => {
                Self::new(
                    StatusCode::BAD_REQUEST,
                    ErrorCode::Aborted,
                    "The request body ended too early.",
                )
            }
            other => Self::internal(other),
        }
    }
}

impl From<QueryRejection> for ApiError {
    fn from(rejection: QueryRejection) -> Self {
        match rejection {
            QueryRejection::FailedToDeserializeQueryString(error) => {
                Self::bad_request(error.body_text())
            }
            other => Self::internal(other),
        }
    }
}

impl From<PathRejection> for ApiError {
    fn from(rejection: PathRejection) -> Self {
        match rejection {
            PathRejection::FailedToDeserializePathParams(error) => {
                Self::bad_request(error.body_text())
            }
            // A matched route without the parameter its handler asks for is a
            // bug in the route table, not a bad request.
            other => Self::internal(other),
        }
    }
}

/// Checks that a text value is at most `max` characters, counted as code points.
///
/// # Errors
/// [`ApiError`] 400 `invalid_request` naming the field when it is too long.
pub(crate) fn at_most_chars(field: &str, value: &str, max: usize) -> Result<(), ApiError> {
    if value.chars().count() > max {
        return Err(ApiError::bad_request(format!(
            "`{field}` must be {max} characters or fewer."
        )));
    }
    Ok(())
}

/// A text field the body must carry, with a length cap: `null` is `None`, a
/// text value is checked against `max`.
///
/// # Errors
/// [`ApiError`] 400 `invalid_request` when the text is too long.
pub(crate) fn nullable_text(
    field: &str,
    value: Option<String>,
    max: usize,
) -> Result<Option<String>, ApiError> {
    if let Some(text) = &value {
        at_most_chars(field, text, max)?;
    }
    Ok(value)
}

/// A `0` or `1` query value, such as `header=1`. Any other text is a 400.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub(crate) enum Flag {
    /// `0`.
    #[serde(rename = "0")]
    Off,
    /// `1`.
    #[serde(rename = "1")]
    On,
}

impl Flag {
    /// Whether the flag is `1`.
    pub(crate) fn is_on(self) -> bool {
        matches!(self, Self::On)
    }
}

/// A query value that carries JSON text, such as `mapping=[...]`: the value is
/// read as a string, then deserialized as JSON.
pub(crate) fn json_param<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
    T: DeserializeOwned,
    D: serde::Deserializer<'de>,
{
    let text = String::deserialize(deserializer)?;
    serde_json::from_str(&text).map_err(serde::de::Error::custom)
}

/// An optional query value: an empty value is absent. Any other value is read with its
/// `FromStr`, so a value that does not parse is an error with the parser's message. A text is
/// kept as it was sent, so a value of spaces is a value of spaces.
pub(crate) fn empty_as_none<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: FromStr,
    T::Err: fmt::Display,
    D: serde::Deserializer<'de>,
{
    let text = Option::<String>::deserialize(deserializer)?;
    match text.filter(|value| !value.is_empty()) {
        Some(value) => value.parse().map(Some).map_err(serde::de::Error::custom),
        None => Ok(None),
    }
}

/// An optional JSON query value, such as `filters=[...]`: an empty value is
/// absent. Any other text, spaces included, is deserialized as JSON.
pub(crate) fn optional_json<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: DeserializeOwned,
    D: serde::Deserializer<'de>,
{
    let Some(text) = empty_as_none::<String, _>(deserializer)? else {
        return Ok(None);
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

#[cfg(test)]
mod query_tests {
    use serde::Deserialize;

    use super::*;
    use crate::http::values::Identifier;

    #[test]
    fn an_empty_text_query_value_is_absent_and_a_space_is_kept() {
        #[derive(Deserialize)]
        struct Query {
            #[serde(default, deserialize_with = "empty_as_none")]
            q: Option<String>,
        }
        let empty: Query = serde_json::from_value(serde_json::json!({ "q": "" })).expect("parses");
        assert_eq!(empty.q, None);
        let spaces: Query =
            serde_json::from_value(serde_json::json!({ "q": " " })).expect("parses");
        assert_eq!(spaces.q.as_deref(), Some(" "));
    }

    #[test]
    fn an_empty_typed_query_value_is_absent_and_a_wrong_one_is_an_error() {
        #[derive(Debug, Deserialize)]
        struct Query {
            #[serde(default, deserialize_with = "empty_as_none")]
            limit: Option<u16>,
            #[serde(default, deserialize_with = "empty_as_none")]
            database: Option<Identifier>,
        }
        let empty: Query =
            serde_json::from_value(serde_json::json!({ "limit": "", "database": "" }))
                .expect("parses");
        assert_eq!(empty.limit, None);
        assert!(empty.database.is_none());

        let number: Query =
            serde_json::from_value(serde_json::json!({ "limit": "25" })).expect("parses");
        assert_eq!(number.limit, Some(25));

        let word = serde_json::from_value::<Query>(serde_json::json!({ "limit": "abc" }))
            .expect_err("not a number");
        assert!(word.to_string().contains("invalid digit"), "{word}");

        let long =
            serde_json::from_value::<Query>(serde_json::json!({ "database": "x".repeat(64) }))
                .expect_err("64 bytes");
        assert!(
            long.to_string().contains("must be at most 63 bytes"),
            "{long}"
        );
    }
}
