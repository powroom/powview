//! `/api/update-info`: the newest pow/view release, when it is newer.
//!
//! Port of `updateInfoFn` in `src/api/update.functions.ts`,
//! `src/server/update-check.server.ts` and the version helpers in
//! `src/lib/version.ts`. GitHub is asked at most once a day per process; a
//! failure is cached for an hour and never fails the response (the newest
//! release is simply `null`).
//!
//! Path: `GET /api/update-info`.

use std::cmp::Ordering;
use std::sync::OnceLock;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::any;
use powview_core::config::{self, InstallMethod};
use powview_core::text::javascript_trim;
use serde::Serialize;
use tokio::sync::Mutex;
use utoipa::ToSchema;

use crate::http::error::{ApiError, json_response};
use crate::http::principal::UNAUTHENTICATED_MESSAGE;
use crate::http::state::ApiState;
use crate::http::util::{empty_response, guard_mutation};

/// The request timeout, like the reference's `AbortSignal.timeout(5000)`.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// A successful check is reused for this long.
const SUCCESS_TTL_MS: i64 = 24 * 60 * 60 * 1_000;

/// A failed check is retried after this long.
const FAILURE_TTL_MS: i64 = 60 * 60 * 1_000;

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

/// The `updateInfoFn` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub(crate) struct UpdateInfoBody {
    /// The running version.
    pub current: String,
    /// `docker`, `npm` or `source`.
    pub install: String,
    /// The newer release, or `null`.
    pub latest: Option<ReleaseInfoBody>,
}

/// One cached check.
#[derive(Debug, Clone)]
struct Cached {
    release: Option<ReleaseInfoBody>,
    expires_at: i64,
}

/// The process-wide cache and its failure-log throttle.
#[derive(Debug, Default)]
struct Checker {
    state: Mutex<CacheState>,
}

/// What the checker remembers between calls.
#[derive(Debug, Default)]
struct CacheState {
    cached: Option<Cached>,
    last_logged: Option<i64>,
}

/// The reference's single shared checker (`getUpdateInfo`).
static CHECKER: OnceLock<Checker> = OnceLock::new();

/// One `/api/update-info` request.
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
    let _ = body;
    let tail = uri
        .path()
        .strip_prefix("/api/update-info")
        .unwrap_or(uri.path());
    let Some(decoded) = crate::http::util::decode_path(tail) else {
        return Ok(empty_response(StatusCode::BAD_REQUEST));
    };
    if !decoded.trim_matches('/').is_empty() {
        return Err(ApiError::not_found("No such update endpoint."));
    }
    if *method != Method::GET {
        return Err(ApiError::method_not_allowed(&["GET"]));
    }
    guard_mutation(method, headers, uri)?;
    require_auth(&state, headers).await?;
    info().await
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
pub(crate) async fn info() -> Result<Response, ApiError> {
    let checked = check().await;
    json_response(&checked, StatusCode::OK)
}

/// The reference's `getUpdateInfo`, with the process-wide cache.
async fn check() -> UpdateInfoBody {
    let current = powview_core::VERSION.to_owned();
    let install = install_value(config::install_method(
        std::env::var("POWVIEW_INSTALL").ok().as_deref(),
    ))
    .to_owned();
    let enabled =
        config::update_check_enabled(std::env::var("POWVIEW_UPDATE_CHECK").ok().as_deref());
    if !enabled {
        return UpdateInfoBody {
            current,
            install,
            latest: None,
        };
    }
    let url = config::update_url(std::env::var("POWVIEW_UPDATE_URL").ok().as_deref()).to_owned();

    let checker = CHECKER.get_or_init(Checker::default);
    let fetch_current = current.clone();
    let release = {
        let mut state = checker.state.lock().await;
        let now = now_ms();
        match state.cached.as_ref() {
            Some(cached) if now < cached.expires_at => cached.release.clone(),
            _ => {
                let fetched =
                    tokio::task::spawn_blocking(move || fetch_release(&url, &fetch_current)).await;
                match fetched {
                    Ok(Fetched::Release(release)) => {
                        state.cached = Some(Cached {
                            release: release.clone(),
                            expires_at: now + SUCCESS_TTL_MS,
                        });
                        release
                    }
                    Ok(Fetched::Failure(reason)) => {
                        state.cached = Some(Cached {
                            release: None,
                            expires_at: now + FAILURE_TTL_MS,
                        });
                        log_failure(&mut state, &reason, now);
                        None
                    }
                    Err(error) => {
                        state.cached = Some(Cached {
                            release: None,
                            expires_at: now + FAILURE_TTL_MS,
                        });
                        log_failure(&mut state, &format!("the check task failed: {error}"), now);
                        None
                    }
                }
            }
        }
    };
    let latest = release.filter(|release| is_newer(&release.version, &current));
    UpdateInfoBody {
        current,
        install,
        latest,
    }
}

/// Logs a failure at most once an hour, like the reference.
fn log_failure(state: &mut CacheState, reason: &str, now: i64) {
    if let Some(last) = state.last_logged
        && now - last < FAILURE_TTL_MS
    {
        return;
    }
    state.last_logged = Some(now);
    tracing::error!("pow/view update check failed: {reason}. It will try again later.");
}

/// `docker`, `npm` or `source`.
fn install_value(method: InstallMethod) -> &'static str {
    match method {
        InstallMethod::Docker => "docker",
        InstallMethod::Npm => "npm",
        InstallMethod::Source => "source",
    }
}

/// One GitHub answer, or the reason it failed.
enum Fetched {
    /// The check completed; `None` means no release (404, draft, prerelease).
    Release(Option<ReleaseInfoBody>),
    /// The check failed; `latest` stays `null` and the reason is logged.
    Failure(String),
}

/// Asks the release URL. Blocking; the caller runs it on the blocking pool.
fn fetch_release(url: &str, current: &str) -> Fetched {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .build(),
    );
    let user_agent = format!("powview/{current}");
    let result = agent
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", &user_agent)
        .call();
    let mut response = match result {
        Ok(response) => response,
        Err(ureq::Error::Timeout(_)) => {
            return Fetched::Failure("the request timed out".to_owned());
        }
        Err(_) => return Fetched::Failure("could not reach GitHub".to_owned()),
    };
    let status = response.status().as_u16();
    if status == 404 {
        return Fetched::Release(None);
    }
    if !(200..300).contains(&status) {
        return Fetched::Failure(format!("GitHub answered {status}"));
    }
    let text = match response.body_mut().read_to_string() {
        Ok(text) => text,
        Err(_) => return Fetched::Failure("the response is not JSON".to_owned()),
    };
    let data: serde_json::Value = match serde_json::from_str(&text) {
        Ok(data) => data,
        Err(_) => return Fetched::Failure("the response is not JSON".to_owned()),
    };
    match parse_release_response(&data) {
        Ok(release) => Fetched::Release(release),
        Err(reason) => Fetched::Failure(reason.to_owned()),
    }
}

/// Reads GitHub's release JSON. Drafts and prereleases count as "no release";
/// anything else unexpected is a failure, like `parseReleaseResponse`.
fn parse_release_response(
    data: &serde_json::Value,
) -> Result<Option<ReleaseInfoBody>, &'static str> {
    let Some(fields) = data.as_object() else {
        return Err("unexpected response from GitHub");
    };
    if fields.get("draft") == Some(&serde_json::Value::Bool(true))
        || fields.get("prerelease") == Some(&serde_json::Value::Bool(true))
    {
        return Ok(None);
    }
    let tag = fields.get("tag_name").and_then(serde_json::Value::as_str);
    let url = fields.get("html_url").and_then(serde_json::Value::as_str);
    let published_at = fields
        .get("published_at")
        .and_then(serde_json::Value::as_str);
    let body = match fields.get("body") {
        None | Some(serde_json::Value::Null) => "",
        Some(serde_json::Value::String(body)) => body.as_str(),
        Some(_) => return Err("unexpected response from GitHub"),
    };
    let (Some(tag), Some(url), Some(published_at)) = (tag, url, published_at) else {
        return Err("unexpected response from GitHub");
    };
    let version = tag.strip_prefix('v').unwrap_or(tag);
    if !is_version(version) || !is_web_link(url) {
        return Err("unexpected response from GitHub");
    }
    let notes: String = body.chars().take(MAX_NOTES).collect();
    Ok(Some(ReleaseInfoBody {
        version: version.to_owned(),
        url: url.to_owned(),
        published_at: published_at.to_owned(),
        notes,
    }))
}

/// `new URL(text).protocol === 'https:'`.
fn is_web_link(text: &str) -> bool {
    url::Url::parse(text).is_ok_and(|url| url.scheme() == "https")
}

/// The reference's version regex, applied to the trimmed text.
fn parse_version(text: &str) -> Option<([f64; 3], String)> {
    let text = javascript_trim(text);
    let mut rest = text.strip_prefix('v').unwrap_or(text);
    let mut core = [0.0; 3];
    for (index, part) in core.iter_mut().enumerate() {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let (number, tail) = rest.split_at(digits);
        *part = number.parse::<f64>().unwrap_or(f64::INFINITY);
        rest = tail;
        if index < 2 {
            rest = rest.strip_prefix('.')?;
        }
    }
    let prerelease = if let Some(tail) = rest.strip_prefix('-') {
        let end = tail.find('+').unwrap_or(tail.len());
        let (prerelease, after) = tail.split_at(end);
        if prerelease.is_empty() || !is_version_suffix(prerelease) {
            return None;
        }
        rest = after;
        prerelease.to_owned()
    } else {
        String::new()
    };
    if let Some(build) = rest.strip_prefix('+') {
        if build.is_empty() || !is_version_suffix(build) {
            return None;
        }
        rest = "";
    }
    if !rest.is_empty() {
        return None;
    }
    Some((core, prerelease))
}

/// `[0-9A-Za-z.-]+` from the reference regex.
fn is_version_suffix(text: &str) -> bool {
    text.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
}

/// `isVersion`.
fn is_version(text: &str) -> bool {
    parse_version(text).is_some()
}

/// `compareVersions`: `None` when either side is not a version.
fn compare_versions(left: &str, right: &str) -> Option<Ordering> {
    let (left_core, left_pre) = parse_version(left)?;
    let (right_core, right_pre) = parse_version(right)?;
    for index in 0..3 {
        match left_core[index].partial_cmp(&right_core[index])? {
            Ordering::Equal => {}
            ordering => return Some(ordering),
        }
    }
    if left_pre == right_pre {
        Some(Ordering::Equal)
    } else if left_pre.is_empty() {
        Some(Ordering::Greater)
    } else if right_pre.is_empty() {
        Some(Ordering::Less)
    } else {
        Some(left_pre.cmp(&right_pre))
    }
}

/// `isNewer`.
fn is_newer(latest: &str, current: &str) -> bool {
    compare_versions(latest, current) == Some(Ordering::Greater)
}

/// `Date.now()`, in milliseconds.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/update-info", any(handle))
        .route("/api/update-info/", any(handle))
        .route("/api/update-info/{*splat}", any(handle))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn versions_compare_like_the_reference() {
        assert_eq!(compare_versions("0.1.1", "0.1.0"), Some(Ordering::Greater));
        assert_eq!(compare_versions("1.10.0", "1.9.0"), Some(Ordering::Greater));
        assert_eq!(compare_versions("v1.0.0", "1.0.0"), Some(Ordering::Equal));
        assert_eq!(
            compare_versions("0.1.0-rc.1", "0.1.0"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("0.1.0", "0.1.0-rc.1"),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_versions("0.1.0+abc", "0.1.0"),
            Some(Ordering::Equal)
        );
        assert_eq!(compare_versions("latest", "0.1.0"), None);
        assert_eq!(compare_versions("0.1", "0.1.0"), None);
        assert_eq!(compare_versions("0.1.0", ""), None);
        assert!(is_newer("0.1.1", "0.1.0"));
        assert!(is_newer("0.1.1-rc.1", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("garbage", "0.1.0"));
        assert!(is_version("1.2.3"));
        assert!(is_version("v1.2.3-rc.1"));
        assert!(!is_version("1.2"));
    }

    #[test]
    fn release_responses_match_the_reference() {
        let release = json!({
            "tag_name": "v0.1.1",
            "html_url": "https://github.com/powroom/powview/releases/tag/v0.1.1",
            "published_at": "2026-11-20T10:00:00Z",
            "body": "Faster table loading.",
            "draft": false,
            "prerelease": false
        });
        let parsed = parse_release_response(&release)
            .expect("valid")
            .expect("release");
        assert_eq!(parsed.version, "0.1.1");
        assert_eq!(parsed.notes, "Faster table loading.");
        assert!(
            parse_release_response(&json!({ "draft": true, "tag_name": "v0.1.1" }))
                .expect("draft")
                .is_none()
        );
        let with = |key: &str, value: serde_json::Value| {
            let mut object = release.as_object().cloned().expect("object");
            object.insert(key.to_owned(), value);
            serde_json::Value::Object(object)
        };
        for bad in [
            json!({ "tag_name": "v0.1.1" }),
            with("tag_name", json!("latest")),
            with("html_url", json!("javascript:alert(1)")),
            with("body", json!(42)),
            json!(null),
            json!([1]),
        ] {
            assert!(parse_release_response(&bad).is_err());
        }
        let long = parse_release_response(&with("body", json!("x".repeat(5000))))
            .expect("valid")
            .expect("release");
        assert_eq!(long.notes.chars().count(), 4000);
    }

    #[test]
    fn install_and_toggle_follow_the_environment() {
        assert_eq!(
            install_value(config::install_method(Some("DOCKER"))),
            "docker"
        );
        assert_eq!(
            install_value(config::install_method(Some("brew"))),
            "source"
        );
        assert_eq!(install_value(config::install_method(None)), "source");
        assert!(!config::update_check_enabled(Some(" 0 ")));
        assert!(config::update_check_enabled(None));
    }

    #[test]
    fn web_links_must_be_https() {
        assert!(is_web_link("https://example.test/a"));
        assert!(!is_web_link("http://example.test/a"));
        assert!(!is_web_link("javascript:alert(1)"));
        assert!(!is_web_link("not a url"));
    }
}
