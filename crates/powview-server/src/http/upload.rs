//! File uploads: the body of a request, read as a file up to a limit.

use std::io;

use axum::body::Body;
use axum::http::StatusCode;
use futures_util::TryStreamExt as _;
use http_body::Body as _;
use http_body_util::{BodyExt as _, LengthLimitError, Limited};
use powview_core::config::UploadLimit;
use powview_core::transfer::upload::UploadError;
use tokio::io::AsyncBufRead;
use tokio_util::io::StreamReader;

use super::error::{ApiError, ErrorCode};
use super::request_body::{idle_timeout_error, is_idle_timeout};

/// The body of an upload as a file. [`read_error`] says what a failed read means.
///
/// # Errors
/// 413 `too_large` when the request declares a size over the limit.
pub(crate) fn open(
    body: Body,
    limit: UploadLimit,
) -> Result<impl AsyncBufRead + Send + Unpin, ApiError> {
    if limit.exceeded_by(body.size_hint().lower()) {
        return Err(too_large(limit));
    }
    let body = Limited::new(body, limit.bytes());
    Ok(StreamReader::new(
        body.into_data_stream().map_err(io::Error::other),
    ))
}

/// The answer to an upload that did not become a file.
pub(crate) fn failure(error: UploadError, limit: UploadLimit) -> ApiError {
    match error {
        UploadError::Refused(message) => ApiError::bad_request(message),
        UploadError::Cancelled => cancelled(),
        UploadError::Read(error) => read_error(&error, limit),
        UploadError::Write(_) => ApiError::internal(error),
    }
}

/// The answer to an upload that could not be read to its end: 413 `too_large` when it is over the
/// limit, 408 `request_timeout` when it stood still for too long, else 400 `aborted`, because the
/// client stopped sending.
pub(crate) fn read_error(error: &io::Error, limit: UploadLimit) -> ApiError {
    let source = error.get_ref();
    if source.is_some_and(|source| source.is::<LengthLimitError>()) {
        return too_large(limit);
    }
    if source.is_some_and(|source| is_idle_timeout(source)) {
        return idle_timeout_error();
    }
    cancelled()
}

/// 400 `aborted`: the upload was cancelled, or the client stopped sending.
fn cancelled() -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        ErrorCode::Aborted,
        UploadError::Cancelled.to_string(),
    )
}

/// 413 `too_large`, with the setting that allows more.
pub(crate) fn too_large(limit: UploadLimit) -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        ErrorCode::TooLarge,
        format!(
            "The file is larger than {} MB. Set {} to allow more.",
            limit.megabytes(),
            limit.setting()
        ),
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::Bytes;
    use futures_util::stream;
    use powview_core::config::import_limit;
    use tokio::io::AsyncReadExt as _;

    use super::*;

    const MEBIBYTE: usize = 1024 * 1024;

    /// Reads a body with a limit of 1 MB and returns its size.
    async fn read(body: Body) -> Result<usize, ApiError> {
        let limit = import_limit(Some("1")).expect("a limit");
        let mut content = Vec::new();
        open(body, limit)?
            .read_to_end(&mut content)
            .await
            .map_err(|error| read_error(&error, limit))
    }

    fn assert_too_large(result: Result<usize, ApiError>) {
        let error = result.expect_err("over the limit");
        assert_eq!(error.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            error.to_string(),
            "The file is larger than 1 MB. Set POWVIEW_MAX_IMPORT_MB to allow more."
        );
    }

    #[tokio::test]
    async fn a_body_that_declares_its_size_is_refused_before_it_is_read() {
        assert_eq!(read(Body::empty()).await.expect("empty"), 0);
        let full = Body::from(vec![b'x'; MEBIBYTE]);
        assert_eq!(read(full).await.expect("exactly the limit"), MEBIBYTE);
        let limit = import_limit(Some("1")).expect("a limit");
        assert!(open(Body::from(vec![b'x'; MEBIBYTE + 1]), limit).is_err());
        assert_too_large(read(Body::from(vec![b'x'; MEBIBYTE + 1])).await);
    }

    #[tokio::test]
    async fn a_body_that_arrives_in_pieces_is_read_up_to_the_limit() {
        let half = || Ok::<_, io::Error>(Bytes::from(vec![b'x'; MEBIBYTE / 2]));
        let pieces = |pieces: Vec<_>| Body::from_stream(stream::iter(pieces));
        let read_all = read(pieces(vec![half(), half()])).await;
        assert_eq!(read_all.expect("exactly the limit"), MEBIBYTE);
        let one_more = Ok(Bytes::from_static(b"x"));
        assert_too_large(read(pieces(vec![half(), half(), one_more])).await);

        let gone = Err(io::Error::from(io::ErrorKind::ConnectionReset));
        let error = read(pieces(vec![half(), gone])).await.expect_err("broken");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error.to_string(), "The upload was cancelled.");
    }

    #[tokio::test]
    async fn a_body_that_stands_still_is_answered_with_408() {
        let stalled = Body::from_stream(stream::pending::<Result<Bytes, io::Error>>());
        let idle = tower_http::timeout::TimeoutBody::new(Duration::from_millis(50), stalled);
        let error = read(Body::new(idle)).await.expect_err("it stood still");
        assert_eq!(error.status(), StatusCode::REQUEST_TIMEOUT);
    }

    #[tokio::test]
    async fn a_body_without_a_length_is_refused_when_it_reads_over_the_limit() {
        let half = || Ok::<_, io::Error>(Bytes::from(vec![b'x'; MEBIBYTE / 2]));
        let limit = import_limit(Some("1")).expect("a limit");
        // The stream declares no size, so the limit is reached while it is read.
        let body = Body::from_stream(stream::iter(vec![half(), half(), half()]));
        let mut reader = open(body, limit).expect("no size is declared");
        let mut content = Vec::new();
        let error = reader
            .read_to_end(&mut content)
            .await
            .map_err(|error| read_error(&error, limit))
            .expect_err("over the limit");
        assert_eq!(error.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            error.to_string(),
            "The file is larger than 1 MB. Set POWVIEW_MAX_IMPORT_MB to allow more."
        );
    }
}
