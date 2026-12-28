//! Reads what a handler leaves of a request body, and ends a body that stands still.
//!
//! A handler can answer before it has read the whole body, for example when it refuses a file.
//! hyper then closes the connection while the client is still sending, and a browser may report a
//! network error instead of the answer. RFC 9112 (section 9.6) asks a server to go on reading, so
//! the rest of the body is read and thrown away, for [`LINGERING_LIMIT`] at most.
//!
//! A body that a handler reads may also stand still. [`BODY_IDLE_LIMIT`] ends such a body with a
//! timeout error, which the extractors answer with 408.

use std::error::Error;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use http_body::{Body as _, Frame, SizeHint};
use http_body_util::BodyExt as _;
use tower_http::timeout::TimeoutError;

use super::error::{ApiError, ErrorCode};

/// The longest a request body may stand still, with no byte arriving, before the request is ended.
///
/// It is the default of nginx's `client_body_timeout`. The clock starts again with every part of
/// the body, so a slow upload that keeps sending is not cut. Stalled connections are ended after
/// this time, not after the system's TCP keepalive time, which is hours.
pub(crate) const BODY_IDLE_LIMIT: Duration = Duration::from_secs(60);

/// The longest time that the rest of an unread body is read before the connection is closed.
///
/// It is the default of nginx's `lingering_time`. The answer is sent at once; the client gets this
/// long to finish its upload, so that it can read the answer.
const LINGERING_LIMIT: Duration = Duration::from_secs(30);

/// The middleware for all routes.
pub(crate) async fn read_to_end(request: Request, next: Next) -> Response {
    // A client that asks before it sends the body is ready for an early answer.
    if request.headers().contains_key(header::EXPECT) || request.body().is_end_stream() {
        return next.run(request).await;
    }
    next.run(request.map(|body| Body::new(ReadToEnd(body))))
        .await
}

/// Whether `error`, or an error it was made from, is the idle limit of a request body.
pub(crate) fn is_idle_timeout(error: &(dyn Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if error.is::<TimeoutError>() {
            return true;
        }
        current = error.source();
    }
    false
}

/// The answer to a request body that stood still for [`BODY_IDLE_LIMIT`]: 408, as nginx gives.
pub(crate) fn idle_timeout_error() -> ApiError {
    ApiError::new(
        StatusCode::REQUEST_TIMEOUT,
        ErrorCode::RequestTimeout,
        "The request body did not arrive in time.",
    )
}

/// A request body whose rest is read when it is dropped.
struct ReadToEnd(Body);

impl http_body::Body for ReadToEnd {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let frame = ready!(Pin::new(&mut self.0).poll_frame(context));
        if !matches!(frame, Some(Ok(_))) {
            // The body is over, or the client is gone.
            self.0 = Body::empty();
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.0.size_hint()
    }
}

impl Drop for ReadToEnd {
    fn drop(&mut self) {
        let rest = std::mem::take(&mut self.0);
        if !rest.is_end_stream() {
            tokio::spawn(linger(rest, LINGERING_LIMIT));
        }
    }
}

/// Reads and throws away `rest` until its end, or for `limit` at most. Then the body is dropped,
/// which makes hyper close the connection.
///
/// The answer has already gone out, so a failure while the rest is read has no one to tell.
async fn linger(mut rest: Body, limit: Duration) {
    let read_rest = async { while let Some(Ok(_)) = rest.frame().await {} };
    let _ = tokio::time::timeout(limit, read_rest).await;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    use axum::Router;
    use axum::body::to_bytes;
    use axum::http::Method;
    use axum::routing::post;
    use futures_util::stream;
    use tower::ServiceExt as _;
    use tower_http::timeout::RequestBodyTimeoutLayer;

    use super::*;
    use crate::http::extract::ApiJson;

    /// The idle limit of the tests: short, and much longer than a piece that arrives at once.
    const LIMIT: Duration = Duration::from_millis(200);
    /// Something that has not happened after this time does not happen.
    const PATIENCE: Duration = Duration::from_secs(10);

    async fn read_json(ApiJson(value): ApiJson<serde_json::Value>) -> String {
        value.to_string()
    }

    /// A router with one JSON route, under the idle limit as in production.
    fn router() -> Router {
        Router::new()
            .route("/json", post(read_json))
            .layer(RequestBodyTimeoutLayer::new(LIMIT))
    }

    fn json_request(body: Body) -> Request {
        Request::builder()
            .method(Method::POST)
            .uri("/json")
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .expect("the request is built")
    }

    #[tokio::test]
    async fn a_body_that_stands_still_ends_with_408_and_no_500() {
        // The stream never yields: the body is idle from its first poll.
        let stalled = Body::from_stream(stream::pending::<Result<Bytes, std::io::Error>>());
        let answer = tokio::time::timeout(PATIENCE, router().oneshot(json_request(stalled)))
            .await
            .expect("the request ends")
            .expect("the router answers");
        assert_eq!(answer.status(), StatusCode::REQUEST_TIMEOUT);
        let bytes = to_bytes(answer.into_body(), 1024).await.expect("a body");
        let text = String::from_utf8(bytes.to_vec()).expect("text");
        assert!(text.contains("\"request_timeout\""), "{text}");
    }

    #[tokio::test]
    async fn a_slow_but_steady_body_passes_even_when_it_takes_longer_than_the_limit() {
        // Five pieces, each after a quarter of the limit: the whole takes longer than the limit,
        // but no single wait does.
        let pieces = stream::unfold(0_u8, |index| async move {
            if index == 5 {
                return None;
            }
            tokio::time::sleep(LIMIT / 4).await;
            let piece = match index {
                0 => r#"{"a":"#,
                1 => "1,",
                2 => r#""b":"#,
                3 => "2,",
                _ => r#""c":3}"#,
            };
            Some((Ok::<_, std::io::Error>(Bytes::from(piece)), index + 1))
        });
        let started = Instant::now();
        let answer = router()
            .oneshot(json_request(Body::from_stream(pieces)))
            .await
            .expect("the router answers");
        assert!(started.elapsed() > LIMIT, "the body must outlast the limit");
        assert_eq!(answer.status(), StatusCode::OK);
        let bytes = to_bytes(answer.into_body(), 1024).await.expect("a body");
        assert_eq!(bytes.as_ref(), br#"{"a":1,"b":2,"c":3}"#);
    }

    /// Flags its drop, so a test can see that the body was dropped.
    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn the_rest_of_an_unread_body_is_read_for_the_lingering_limit_at_most() {
        // A body that never stops sending: a piece every few milliseconds, for ever.
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = DropFlag(Arc::clone(&dropped));
        let trickle = stream::unfold(flag, |flag| async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            Some((Ok::<_, std::io::Error>(Bytes::from_static(b"x")), flag))
        });
        let started = Instant::now();
        tokio::time::timeout(PATIENCE, linger(Body::from_stream(trickle), LIMIT))
            .await
            .expect("the linger ends");
        let waited = started.elapsed();
        assert!(waited >= LIMIT, "it stopped before the limit: {waited:?}");
        assert!(waited < PATIENCE, "it did not stop: {waited:?}");
        assert!(dropped.load(Ordering::SeqCst), "the body was not dropped");
    }

    #[tokio::test]
    async fn the_rest_of_a_body_that_ends_is_read_at_once() {
        let started = Instant::now();
        linger(Body::from("the rest"), LIMIT).await;
        assert!(started.elapsed() < LIMIT, "it waited for the limit");
    }
}
