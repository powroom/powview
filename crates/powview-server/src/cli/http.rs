//! The small HTTP client behind every command.
//!
//! Reference behavior that matters here:
//! - any transport failure becomes the same "Cannot reach pow/view" message;
//! - a 401 from an API call becomes the sign-in hint (or the local-key hint);
//! - other non-2xx bodies use `{ error: { message } }` when present, and
//!   `HTTP <status>: <first 300 characters>` otherwise;
//! - a 2xx body that is not JSON is refused.

use std::path::Path;

use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use tokio_util::io::ReaderStream;

use crate::cli::context::{AuthMode, Context, SIGN_IN_HINT};
use crate::cli::error::Error;
use crate::cli::output::js_slice;

/// One response whose body was read as text.
pub(crate) struct RawResponse {
    /// HTTP status.
    pub(crate) status: u16,
    /// Body decoded as UTF-8 (invalid bytes are replaced, like fetch text).
    pub(crate) text: String,
}

/// `encodeURIComponent` from JavaScript.
pub(crate) fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(*byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// One `URLSearchParams.append` value (application/x-www-form-urlencoded).
pub(crate) fn form_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(*byte as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `connectionPath`: `/api/v1/connections/<encoded ref>`.
pub(crate) fn conn_path(reference: &str) -> String {
    format!("/api/v1/connections/{}", encode_uri_component(reference))
}

/// `jobPath`: `/api/jobs/<id>`.
pub(crate) fn job_path(id: &str) -> String {
    format!("/api/jobs/{id}")
}

/// `jobDownloadPath`: `/api/jobs/<id>/download`.
pub(crate) fn job_download_path(id: &str) -> String {
    format!("/api/jobs/{id}/download")
}

fn headers_from(pairs: &[(String, String)]) -> Result<HeaderMap, Error> {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        let name = HeaderName::try_from(name.as_str())
            .map_err(|error| Error::message(format!("Invalid header name: {error}")))?;
        let value = HeaderValue::try_from(value.as_str())
            .map_err(|error| Error::message(format!("Invalid header value: {error}")))?;
        headers.insert(name, value);
    }
    Ok(headers)
}

async fn send(
    context: &Context,
    method: rewest_method::Method,
    path: &str,
    headers: HeaderMap,
    body: Option<reqwest::Body>,
) -> Result<reqwest::Response, Error> {
    let url = format!("{}{path}", context.server_url);
    let mut request = context.client.request(method, url).headers(headers);
    if let Some(body) = body {
        request = request.body(body);
    }
    request
        .send()
        .await
        .map_err(|_| Error::Unreachable(unreachable_message(context)))
}

/// The reference's `unreachable()` text.
pub(crate) fn unreachable_message(context: &Context) -> String {
    format!(
        "Cannot reach pow/view at {}. Is the server running? Set POWVIEW_URL if it runs somewhere else.",
        context.server_url
    )
}

/// A tiny alias so the signature above reads without a second import.
mod rewest_method {
    pub(crate) use reqwest::Method;
}

/// `rawRequest`: one text request. A body adds `Content-Type: application/json`.
pub(crate) async fn raw_request(
    context: &Context,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: Option<&str>,
) -> Result<RawResponse, Error> {
    let method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|error| Error::message(format!("Invalid HTTP method: {error}")))?;
    let mut all_headers = headers.to_vec();
    if body.is_some() {
        all_headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
    }
    let response = send(
        context,
        method,
        path,
        headers_from(&all_headers)?,
        body.map(|body| reqwest::Body::from(body.to_owned())),
    )
    .await?;
    let status = response.status().as_u16();
    let bytes = response
        .bytes()
        .await
        .map_err(|_| Error::Unreachable(unreachable_message(context)))?;
    Ok(RawResponse {
        status,
        text: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

/// Starts a download. The export/job routes take the local key only.
pub(crate) async fn open_download(
    context: &Context,
    path: &str,
) -> Result<reqwest::Response, Error> {
    let headers = context.auth_headers(AuthMode::Local).await?;
    let response = send(
        context,
        reqwest::Method::GET,
        path,
        headers_from(&headers)?,
        None,
    )
    .await?;
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status().as_u16();
    if status == 401 {
        return Err(Error::message(context.local_key_rejected()));
    }
    let text = response
        .bytes()
        .await
        .map_err(|_| Error::Unreachable(unreachable_message(context)))?;
    let text = String::from_utf8_lossy(&text);
    Err(Error::message(error_message(status, &text)))
}

/// Uploads a file as the request body, streaming so large backups stay out of
/// memory. The reference sends `Content-Type: application/octet-stream`.
pub(crate) async fn upload_file(
    context: &Context,
    path: &str,
    file: &Path,
) -> Result<RawResponse, Error> {
    let headers = context.auth_headers(AuthMode::Local).await?;
    let mut headers = headers_from(&headers)?;
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    let handle = tokio::fs::File::open(file)
        .await
        .map_err(|_| Error::message(format!("No file at {}.", file.display())))?;
    let stream = ReaderStream::new(handle);
    let response = send(
        context,
        reqwest::Method::POST,
        path,
        headers,
        Some(reqwest::Body::wrap_stream(stream)),
    )
    .await?;
    let status = response.status().as_u16();
    let bytes = response
        .bytes()
        .await
        .map_err(|_| Error::Unreachable(unreachable_message(context)))?;
    Ok(RawResponse {
        status,
        text: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

/// `api`: a JSON request with the reference's 401 handling.
pub(crate) async fn api(
    context: &Context,
    method: &str,
    path: &str,
    auth: AuthMode,
    body: Option<&Value>,
) -> Result<Value, Error> {
    let headers = context.auth_headers(auth).await?;
    let text_body = if method == "GET" {
        None
    } else {
        let value = body.cloned().unwrap_or_else(|| json!({}));
        Some(serde_json::to_string(&value)?)
    };
    let response = raw_request(context, method, path, &headers, text_body.as_deref()).await?;
    if response.status == 401 {
        return Err(Error::message(if auth == AuthMode::Local {
            context.local_key_rejected()
        } else {
            SIGN_IN_HINT.join("\n")
        }));
    }
    if !(200..=299).contains(&response.status) {
        return Err(Error::message(error_message(
            response.status,
            &response.text,
        )));
    }
    serde_json::from_str(&response.text).map_err(|_| Error::NotJson)
}

/// The `message` of `{ "error": { "message": "..." } }`, when present.
pub(crate) fn api_error_message(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    value
        .get("error")?
        .get("message")?
        .as_str()
        .map(ToOwned::to_owned)
}

/// `errorMessage`: the API message, else `HTTP <status>: <body>`, else `HTTP <status>`.
pub(crate) fn error_message(status: u16, text: &str) -> String {
    if let Some(message) = api_error_message(text) {
        return message;
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {}", js_slice(trimmed, 300))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_component_matches_javascript() {
        assert_eq!(encode_uri_component("a b"), "a%20b");
        assert_eq!(encode_uri_component("a+b"), "a%2Bb");
        assert_eq!(encode_uri_component("é✓"), "%C3%A9%E2%9C%93");
        assert_eq!(encode_uri_component("~*()!'"), "~*()!'");
        assert_eq!(encode_uri_component("-._"), "-._");
    }

    #[test]
    fn form_encoding_matches_url_search_params() {
        assert_eq!(form_encode("a b"), "a+b");
        assert_eq!(form_encode("a&b=c"), "a%26b%3Dc");
        assert_eq!(form_encode("~*()!'"), "%7E*%28%29%21%27");
        assert_eq!(form_encode("connection=c d"), "connection%3Dc+d");
    }

    #[test]
    fn error_message_uses_the_api_message_first() {
        assert_eq!(
            error_message(400, r#"{"error":{"code":"x","message":"bad thing"}}"#),
            "bad thing"
        );
        assert_eq!(error_message(500, "  nope  "), "HTTP 500: nope");
        assert_eq!(error_message(404, "  "), "HTTP 404");
    }

    #[test]
    fn connection_and_job_paths_are_encoded() {
        assert_eq!(conn_path("a/b c"), "/api/v1/connections/a%2Fb%20c");
        assert_eq!(job_path("id"), "/api/jobs/id");
        assert_eq!(job_download_path("id"), "/api/jobs/id/download");
    }
}
