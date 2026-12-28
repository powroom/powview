//! The HTTP client behind every command.
//!
//! Behavior that matters here:
//! - the server is a [`Url`] made once in [`Context`]; each request adds its
//!   path segments and query pairs with the `url` crate, so a name is never
//!   pasted into a URL as text;
//! - an answer is read into the server's own type, and its text is kept for
//!   `--json`; an answer of another shape is an error;
//! - any transport failure says why (the chain of error sources), after the
//!   sentence that names the server;
//! - a 401 from an API call becomes the message of [`Context::unauthorized_message`];
//!   other non-2xx bodies use `{ error: { message } }` when present, and
//!   `HTTP <status>: <first 300 columns>` otherwise;
//! - a body that is not UTF-8 is an error, never text with replaced characters.

use std::path::Path;

use powview_core::json_file::{JsonTextError, from_json_text};
use powview_core::postgres::CONNECT_TIMEOUT;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderValue, LOCATION};
use reqwest::{Body, Method, StatusCode};
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use tokio_util::io::ReaderStream;
use url::Url;

use crate::cli::context::{AuthMode, Context};
use crate::cli::error::Error;
use crate::cli::output::truncate_to_width;

/// A decoded answer, with the text the server sent.
pub(crate) struct Answer<T> {
    /// The answer as the server's type.
    pub(crate) value: T,
    /// The answer exactly as the server sent it. `--json` prints this.
    pub(crate) raw: Box<RawValue>,
}

/// A path below the server's address, with query pairs. Every segment is
/// percent-encoded by the `url` crate, so a connection name with `/`, `%`, `?`
/// or spaces reaches the server as that name.
#[derive(Debug, Clone, Default)]
pub(crate) struct Endpoint {
    segments: Vec<String>,
    query: Vec<(&'static str, String)>,
}

impl Endpoint {
    /// The path `segments`, one per path part.
    pub(crate) fn path(segments: &[&str]) -> Self {
        Self {
            segments: segments
                .iter()
                .map(|segment| (*segment).to_owned())
                .collect(),
            query: Vec::new(),
        }
    }

    /// Adds one path segment.
    pub(crate) fn segment(mut self, segment: impl Into<String>) -> Self {
        self.segments.push(segment.into());
        self
    }

    /// Adds one query pair. The pairs keep the order they were added in.
    pub(crate) fn query(mut self, key: &'static str, value: impl Into<String>) -> Self {
        self.query.push((key, value.into()));
        self
    }

    /// The full URL: the server's address, then the segments and the query.
    ///
    /// # Errors
    /// [`Error`] for a segment that a URL would drop or change (`.` and `..`):
    /// the server would then answer for another path.
    fn url(&self, base: &Url) -> Result<Url, Error> {
        if let Some(segment) = self
            .segments
            .iter()
            .find(|segment| segment.as_str() == "." || segment.as_str() == "..")
        {
            return Err(Error::message(format!(
                "\"{segment}\" cannot be part of a URL path. Use another name or the id."
            )));
        }
        let mut url = base.clone();
        url.path_segments_mut()
            .map_err(|()| Error::message("POWVIEW_URL cannot take a path."))?
            .extend(&self.segments);
        if !self.query.is_empty() {
            url.query_pairs_mut()
                .extend_pairs(self.query.iter().map(|(key, value)| (*key, value.as_str())));
        }
        Ok(url)
    }
}

/// A complete answer of the server, read before it is used.
pub(crate) struct Reply {
    /// The HTTP status.
    pub(crate) status: StatusCode,
    /// The body, as the server sent it.
    pub(crate) body: Vec<u8>,
}

/// A JSON request of `method` whose answer is read as `T`. The request has no
/// body.
pub(crate) async fn api<T: DeserializeOwned>(
    context: &Context,
    method: Method,
    endpoint: &Endpoint,
    auth: AuthMode,
) -> Result<Answer<T>, Error> {
    let headers = context.auth_headers(auth)?;
    let reply = exchange(context, method, endpoint, headers, None).await?;
    read_answer(context, auth, reply)
}

/// A JSON request with `body` as its JSON body, whose answer is read as `T`.
pub(crate) async fn api_send<T: DeserializeOwned, B: Serialize>(
    context: &Context,
    method: Method,
    endpoint: &Endpoint,
    auth: AuthMode,
    body: &B,
) -> Result<Answer<T>, Error> {
    let mut headers = context.auth_headers(auth)?;
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let bytes = serde_json::to_vec(body)?;
    let reply = exchange(context, method, endpoint, headers, Some(Body::from(bytes))).await?;
    read_answer(context, auth, reply)
}

/// Sends one request and reads the whole answer, whatever its status.
pub(crate) async fn exchange(
    context: &Context,
    method: Method,
    endpoint: &Endpoint,
    headers: HeaderMap,
    body: Option<Body>,
) -> Result<Reply, Error> {
    let url = endpoint.url(&context.base)?;
    let mut request = context.client.request(method, url).headers(headers);
    if let Some(body) = body {
        request = request.body(body);
    }
    let response = send(context, request).await?;
    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|error| Error::message(format!("Cannot read the answer: {}.", chain(&error))))?;
    Ok(Reply {
        status,
        body: body.to_vec(),
    })
}

/// Sends a request. A server that cannot be reached gives the unreachable
/// message, with the reason. A redirect is an error that names its target.
async fn send(
    context: &Context,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, Error> {
    let response = request
        .send()
        .await
        .map_err(|error| Error::Unreachable(unreachable_message(context, &error)))?;
    if response.status().is_redirection() {
        let target = response
            .headers()
            .get(LOCATION)
            .and_then(|location| location.to_str().ok())
            .unwrap_or("another address");
        return Err(Error::message(format!(
            "{} redirects to {target}. Set POWVIEW_URL to the address where pow/view runs.",
            context.server_url
        )));
    }
    Ok(response)
}

/// Fails for any status that is not a success.
fn check_status(context: &Context, auth: AuthMode, reply: &Reply) -> Result<(), Error> {
    if reply.status.is_success() {
        return Ok(());
    }
    Err(status_error(context, auth, reply.status, &reply.body))
}

/// The error for a status that is not a success: the message of
/// [`Context::unauthorized_message`] for 401, and the API message otherwise.
fn status_error(context: &Context, auth: AuthMode, status: StatusCode, body: &[u8]) -> Error {
    if status == StatusCode::UNAUTHORIZED {
        return Error::message(context.unauthorized_message(auth));
    }
    Error::message(error_message(status.as_u16(), body))
}

/// A request whose successful answer has no body, such as `204 No Content`.
///
/// # Errors
/// [`Error`] when the server cannot be reached or does not succeed.
pub(crate) async fn api_empty(
    context: &Context,
    method: Method,
    endpoint: &Endpoint,
    auth: AuthMode,
) -> Result<(), Error> {
    let headers = context.auth_headers(auth)?;
    let reply = exchange(context, method, endpoint, headers, None).await?;
    check_status(context, auth, &reply)
}

/// Reads an answer of the server as `T`.
///
/// # Errors
/// [`Error`]: the message of [`Context::unauthorized_message`] for 401, the API message for other
/// non-2xx, [`Error::NotJson`] or a text that is not UTF-8 for a 2xx body that
/// does not read, and [`Error::Answer`] for JSON of another shape.
pub(crate) fn read_answer<T: DeserializeOwned>(
    context: &Context,
    auth: AuthMode,
    reply: Reply,
) -> Result<Answer<T>, Error> {
    check_status(context, auth, &reply)?;
    let text = std::str::from_utf8(&reply.body)
        .map_err(|_| Error::message("pow/view sent a response that is not UTF-8."))?;
    let raw = serde_json::from_str::<Box<RawValue>>(text).map_err(|_| Error::NotJson)?;
    let value = from_json_text::<T>(raw.get()).map_err(|error| match error {
        JsonTextError::NotJson => Error::NotJson,
        JsonTextError::Invalid(reason) => Error::Answer(reason),
    })?;
    Ok(Answer { value, raw })
}

/// The message for a server that cannot be reached: the known sentence, then
/// the reason from the error chain (refused, DNS, certificate). The connect
/// timeout gets words of its own, because the HTTP client reports it in more
/// than one way.
pub(crate) fn unreachable_message(context: &Context, error: &reqwest::Error) -> String {
    let reason = if error.is_connect() && error.is_timeout() {
        format!("no answer within {} seconds", CONNECT_TIMEOUT.as_secs())
    } else {
        chain(error)
    };
    format!(
        "Cannot reach pow/view at {}. Is the server running? Set POWVIEW_URL if it runs somewhere else. Reason: {reason}.",
        context.server_url,
    )
}

/// The messages of the error and its sources, joined with `: `. The top-level
/// message of a request error names the full URL, so it is left out when the
/// causes say more.
pub(crate) fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = Vec::new();
    let mut source = error.source();
    while let Some(cause) = source {
        parts.push(cause.to_string());
        source = cause.source();
    }
    if parts.is_empty() {
        parts.push(error.to_string());
    }
    parts.join(": ")
}

/// The `error.message` of `{ "error": { "message": "..." } }`, when present.
fn api_error_message(text: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Envelope {
        error: Option<Detail>,
    }
    #[derive(Deserialize)]
    struct Detail {
        message: Option<String>,
    }
    serde_json::from_str::<Envelope>(text).ok()?.error?.message
}

/// The API error message when the body has one. Otherwise `HTTP <status>: <body>`,
/// with the body cut to 300 columns, or `HTTP <status>` when the body is blank
/// or is not UTF-8.
pub(crate) fn error_message(status: u16, body: &[u8]) -> String {
    let Ok(text) = std::str::from_utf8(body) else {
        return format!("HTTP {status}");
    };
    if let Some(message) = api_error_message(text) {
        return message;
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {}", truncate_to_width(trimmed, 300))
    }
}

/// Starts a download. The export and job routes take the local key only.
/// Any answer that is not a success is read and its message returned.
pub(crate) async fn open_download(
    context: &Context,
    endpoint: &Endpoint,
) -> Result<reqwest::Response, Error> {
    let headers = context.auth_headers(AuthMode::Local)?;
    let url = endpoint.url(&context.base)?;
    let response = send(context, context.client.get(url).headers(headers)).await?;
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|error| Error::message(format!("Cannot read the answer: {}.", chain(&error))))?;
    Err(status_error(context, AuthMode::Local, status, &body))
}

/// Uploads `file` as the request body, streamed so that a large backup stays
/// out of memory. The request has `Content-Type: application/octet-stream` and
/// the file's length as `Content-Length`, so the server can refuse a file that
/// is too large before any of it is sent.
pub(crate) async fn upload_file(
    context: &Context,
    endpoint: &Endpoint,
    file: &Path,
) -> Result<Reply, Error> {
    let mut headers = context.auth_headers(AuthMode::Local)?;
    let unreadable = |error: std::io::Error| {
        Error::message(format!("Could not read {}: {error}", file.display()))
    };
    let handle = tokio::fs::File::open(file).await.map_err(unreadable)?;
    let length = handle.metadata().await.map_err(unreadable)?.len();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
    let body = Body::wrap_stream(ReaderStream::new(handle));
    exchange(context, Method::POST, endpoint, headers, Some(body)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(text: &str) -> Url {
        Url::parse(text).expect("a test URL parses")
    }

    #[test]
    fn segments_and_queries_are_encoded_by_the_url_crate() {
        let url = Endpoint::path(&["api", "v1", "connections"])
            .segment("a/b c%?é")
            .segment("tables")
            .query("schema", "x y&z")
            .url(&base("http://127.0.0.1:3333"))
            .expect("the URL builds");
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:3333/api/v1/connections/a%2Fb%20c%25%3F%C3%A9/tables?schema=x+y%26z"
        );
    }

    #[test]
    fn a_base_with_a_path_prefix_works_with_and_without_the_slash() {
        for prefix in ["https://host.test/powview", "https://host.test/powview/"] {
            let url = Endpoint::path(&["api", "auth", "state"])
                .url(&base(prefix.trim_end_matches('/')))
                .expect("the URL builds");
            assert_eq!(url.as_str(), "https://host.test/powview/api/auth/state");
        }
    }

    #[test]
    fn dot_segments_are_refused() {
        for name in [".", ".."] {
            let error = Endpoint::path(&["api", "v1", "connections"])
                .segment(name)
                .url(&base("http://127.0.0.1:3333"))
                .expect_err("refused");
            assert_eq!(
                error.to_string(),
                format!("\"{name}\" cannot be part of a URL path. Use another name or the id.")
            );
        }
    }

    #[test]
    fn error_message_uses_the_api_message_first() {
        assert_eq!(
            error_message(400, br#"{"error":{"code":"x","message":"bad thing"}}"#),
            "bad thing"
        );
        assert_eq!(error_message(500, b"  nope  "), "HTTP 500: nope");
        assert_eq!(error_message(404, b"  "), "HTTP 404");
        assert_eq!(error_message(502, b"\xff"), "HTTP 502");
    }

    #[test]
    fn error_message_cuts_long_bodies_at_300_columns() {
        // Each ideograph is two columns, so 200 of them are cut to 150.
        let body = "漢".repeat(200);
        assert_eq!(
            error_message(502, body.as_bytes()),
            format!("HTTP 502: {}", "漢".repeat(150))
        );
    }

    #[test]
    fn the_chain_of_sources_is_joined() {
        #[derive(Debug)]
        struct Outer(std::io::Error);
        impl std::fmt::Display for Outer {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("outer")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let error = Outer(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "refused",
        ));
        assert_eq!(chain(&error), "refused");
    }
}
