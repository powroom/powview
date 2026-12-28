//! `/api/update-info`: the newest pow/view release, when it is newer.
//!
//! GitHub is asked at most once a day per server; a failure is cached for an
//! hour and never fails the response (the newest release is simply `null`).
//!
//! Path: `GET /api/update-info`.

use std::cmp::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::routing::get;
use powview_core::config::InstallMethod;
use semver::Version;
use serde::Serialize;
use tokio::sync::Mutex;
use tokio::time::Instant;
use utoipa::ToSchema;

use crate::http::principal::BrowserUser;
use crate::http::state::ApiState;

mod body;

use self::body::GitHubRelease;

/// The GitHub request timeout, for the whole request and its body.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// A successful check is reused for this long.
const SUCCESS_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// A failed check is retried after this long.
const FAILURE_TTL: Duration = Duration::from_secs(60 * 60);

/// Release notes are cut to this many characters.
const MAX_NOTES: usize = 4_000;

/// One release as the UI reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReleaseInfoBody {
    /// The version without the leading `v`.
    pub version: String,
    /// The release page.
    pub url: String,
    /// GitHub's publication time.
    pub published_at: String,
    /// The release notes, up to 4000 characters.
    pub notes: String,
}

/// How pow/view was installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum InstallBody {
    /// The Docker image.
    Docker,
    /// The npm launcher.
    Npm,
    /// Anything else, including the default.
    Source,
}

impl From<InstallMethod> for InstallBody {
    fn from(method: InstallMethod) -> Self {
        match method {
            InstallMethod::Docker => Self::Docker,
            InstallMethod::Npm => Self::Npm,
            InstallMethod::Source => Self::Source,
        }
    }
}

/// The update info result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub(crate) struct UpdateInfoBody {
    /// The running version.
    pub current: String,
    /// How pow/view was installed.
    pub install: InstallBody,
    /// The newer release, or `null`.
    pub latest: Option<ReleaseInfoBody>,
}

/// A release that passed the checks, with its parsed version for the comparison.
#[derive(Debug, Clone)]
pub(crate) struct Release {
    /// The parsed version of the release tag.
    pub(crate) version: Version,
    /// The release as the UI reads it.
    pub(crate) info: ReleaseInfoBody,
}

/// The last check and when its answer stops being reused.
#[derive(Debug)]
struct Cached {
    /// The newest release, or `None` when there is none or the check failed.
    release: Option<Release>,
    expires_at: Instant,
}

impl Cached {
    /// Whether the answer may still be reused at `now`.
    fn is_fresh(&self, now: Instant) -> bool {
        now < self.expires_at
    }
}

/// The update check of one server, with its cached answer.
#[derive(Debug, Default)]
pub(crate) struct UpdateChecker {
    cache: Arc<Mutex<Option<Cached>>>,
}

impl UpdateChecker {
    /// The newest release at `url`, through the cache.
    ///
    /// The lock is held for the whole check, so callers that arrive together
    /// share one request. The request runs in its own task, which owns the lock:
    /// a caller that goes away neither cancels the request nor loses its answer,
    /// and the next caller waits for that answer instead of asking again.
    async fn latest_release(&self, url: &str) -> Option<Release> {
        let mut cache = Arc::clone(&self.cache).lock_owned().await;
        if let Some(cached) = cache.as_ref()
            && cached.is_fresh(Instant::now())
        {
            return cached.release.clone();
        }
        let url = url.to_owned();
        let checked = tokio::spawn(async move {
            let (release, ttl) = match fetch_release(&url).await {
                Ok(release) => (release, SUCCESS_TTL),
                Err(reason) => {
                    tracing::error!(
                        "pow/view update check failed: {reason}. It will try again later."
                    );
                    (None, FAILURE_TTL)
                }
            };
            *cache = Some(Cached {
                release: release.clone(),
                expires_at: Instant::now() + ttl,
            });
            release
        })
        .await;
        match checked {
            Ok(release) => release,
            Err(error) => {
                tracing::error!("pow/view update check did not finish: {error}");
                None
            }
        }
    }
}

/// `GET /api/update-info` → [`UpdateInfoBody`].
#[utoipa::path(
    get,
    path = "/api/update-info",
    tag = "update",
    responses(
        (status = 200, description = "The running version and any newer release", body = UpdateInfoBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn info(_: BrowserUser, State(state): State<ApiState>) -> Json<UpdateInfoBody> {
    Json(check(&state).await)
}

/// The update info. The check runs only when it is enabled, and only a release
/// newer than the running version is reported.
async fn check(state: &ApiState) -> UpdateInfoBody {
    let config = state.config();
    let current = current_version();
    let latest = if config.update_check_enabled {
        state
            .update()
            .latest_release(&config.update_url)
            .await
            .filter(|release| release.version.cmp_precedence(&current) == Ordering::Greater)
            .map(|release| release.info)
    } else {
        None
    };
    UpdateInfoBody {
        current: powview_core::VERSION.to_owned(),
        install: InstallBody::from(config.install_method),
        latest,
    }
}

/// The running version. `powview_core::VERSION` is a semantic version; a unit
/// test checks it.
fn current_version() -> Version {
    Version::parse(powview_core::VERSION).expect("the package version is a semantic version")
}

/// Asks the release URL for the newest release.
///
/// `Ok(None)` means no release: a 404, a draft or a prerelease. The reason of a
/// failure names its cause; the URL is never part of it.
async fn fetch_release(url: &str) -> Result<Option<Release>, String> {
    // A client of its own for each check, because a new client reads the certificates of the system. A
    // machine that has none fails the check and nothing else.
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent(format!("powview/{}", powview_core::VERSION))
        .build()
        .map_err(describe_error)?;
    let response = client
        .get(url)
        .header(header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(describe_error)?;
    let status = response.status();
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(format!("GitHub answered {}", status.as_u16()));
    }
    let release: GitHubRelease = response.json().await.map_err(describe_error)?;
    release.into_release().map_err(str::to_owned)
}

/// The cause of a failed request, without the URL: the text of the error and of
/// each error in its chain of sources, joined with `: `. A text that repeats an
/// earlier one is written once.
fn describe_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        return format!(
            "the request timed out after {} seconds",
            REQUEST_TIMEOUT.as_secs()
        );
    }
    let error = error.without_url();
    let mut texts: Vec<String> = Vec::new();
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(link) = current {
        let text = link.to_string();
        if !texts.contains(&text) {
            texts.push(text);
        }
        current = link.source();
    }
    texts.join(": ")
}

/// The group's routes. The path lists its method; the router answers any other
/// method with the shared 405 (see `lib.rs`).
pub fn router() -> Router<ApiState> {
    Router::new().route("/api/update-info", get(info))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses a version the way the check does.
    fn version(text: &str) -> Version {
        Version::parse(text).expect("test version")
    }

    #[test]
    fn the_package_version_is_a_semantic_version() {
        assert_eq!(current_version().to_string(), powview_core::VERSION);
    }

    #[test]
    fn versions_compare_by_precedence() {
        let newer = |latest: &str, current: &str| {
            version(latest).cmp_precedence(&version(current)) == Ordering::Greater
        };
        assert!(newer("0.1.1", "0.1.0"));
        assert!(newer("1.10.0", "1.9.0"));
        assert!(newer("0.1.0", "0.1.0-rc.1"));
        assert!(newer("0.1.1-rc.1", "0.1.0"));
        // A prerelease number compares as a number: rc.10 is after rc.9.
        assert!(newer("0.1.0-rc.10", "0.1.0-rc.9"));
        assert!(!newer("0.1.0-rc.9", "0.1.0-rc.10"));
        assert!(!newer("0.1.0-rc.1", "0.1.0"));
        // Build metadata does not change the precedence.
        assert!(!newer("0.1.0+abc", "0.1.0"));
        assert!(!newer("0.1.0", "0.1.0"));
    }

    #[test]
    fn install_names_each_method() {
        assert_eq!(
            InstallBody::from(InstallMethod::Docker),
            InstallBody::Docker
        );
        assert_eq!(InstallBody::from(InstallMethod::Npm), InstallBody::Npm);
        assert_eq!(
            InstallBody::from(InstallMethod::Source),
            InstallBody::Source
        );
        assert_eq!(
            serde_json::to_string(&InstallBody::Npm).expect("serializes"),
            "\"npm\""
        );
    }

    #[test]
    fn a_cached_answer_is_fresh_until_it_expires() {
        let now = Instant::now();
        let cached = Cached {
            release: None,
            expires_at: now + FAILURE_TTL,
        };
        assert!(cached.is_fresh(now + FAILURE_TTL - Duration::from_millis(1)));
        assert!(!cached.is_fresh(now + FAILURE_TTL));
    }

    /// A local port with nothing listening on it.
    async fn closed_port() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let port = listener.local_addr().expect("address").port();
        drop(listener);
        port
    }

    #[tokio::test]
    async fn a_refused_connection_names_the_reason_and_not_the_address() {
        let port = closed_port().await;
        let text = fetch_release(&format!("http://127.0.0.1:{port}/release"))
            .await
            .expect_err("nothing listens on the port");
        assert!(text.contains("Connection refused"), "{text}");
        assert!(!text.contains("127.0.0.1"), "{text}");
        assert!(!text.contains(&port.to_string()), "{text}");
        assert!(!text.contains("http"), "{text}");
    }

    #[tokio::test]
    async fn a_body_that_is_not_json_names_the_parser_reason_and_not_the_address() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accepts");
            let mut request = [0_u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut request).await;
            let body = "not json";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes())
                .await
                .expect("writes");
        });
        let url = format!("http://{address}/release");
        let reason = fetch_release(&url)
            .await
            .expect_err("the body is not a release");
        assert!(reason.contains("line 1 column"), "{reason}");
        assert!(!reason.contains("127.0.0.1"), "{reason}");
        assert!(!reason.contains(&address.port().to_string()), "{reason}");
    }
}
