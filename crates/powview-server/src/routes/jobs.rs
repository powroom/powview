//! `/api/jobs` and everything under it.
//!
//! Routes:
//!
//! ```text
//! GET    /api/jobs              list
//! GET    /api/jobs/{id}         one job, with its log
//! DELETE /api/jobs/{id}         remove a finished job and its files
//! POST   /api/jobs/{id}/cancel  stop it
//! GET    /api/jobs/{id}/download the finished export
//! ```
//!
//! The job id is checked before any credential: a malformed id is a 404. Then
//! the user is checked, and the state-changing methods also pass the origin
//! and content-type rules. A wrong method is the router's 405.

use axum::Router;
use axum::body::Body;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use powview_core::transfer::jobs::{
    DismissOutcome, Download, Job, JobKind, JobStatus, download_disposition,
};
use serde::{Deserialize, Serialize};
use tower_http::services::ServeFile;

use crate::http::error::{ApiError, ErrorCode};
use crate::http::extract::ApiPath;
use crate::http::principal::{SignedInUser, UserRule};
use crate::http::state::ApiState;
use crate::http::util::{NoStore, no_store};

/// The 404 message of every route that names a job that does not exist.
pub(crate) const JOB_NOT_FOUND: &str = "Job not found.";

/// The `GET /api/jobs` answer: every job, newest first, without its log.
#[derive(Debug, Serialize)]
pub(crate) struct JobList {
    /// The jobs.
    jobs: Vec<Job>,
}

/// The `{ job }` answer of the job routes, and of the backup and restore routes that start a job.
/// The CLI reads the same shape.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct JobReply {
    /// The job. A listed or started job has no log; a job read in full has its log.
    pub(crate) job: Job,
}

/// The rule for seeing jobs: signed-in users only.
pub(crate) struct SeeJobsRule;

impl UserRule for SeeJobsRule {
    const SIGN_IN: &'static str = "Sign in, or send the local key, to see jobs.";
    const TOKENS: &'static str = "Jobs are for signed-in users only. API tokens cannot see them.";
}

/// The rule for cancelling and removing jobs: signed-in users only.
pub(crate) struct ManageJobsRule;

impl UserRule for ManageJobsRule {
    const SIGN_IN: &'static str = "Sign in, or send the local key, to manage jobs.";
    const TOKENS: &'static str =
        "Jobs are for signed-in users only. API tokens cannot manage them.";
}

/// The rule for downloading a backup: signed-in users only.
pub(crate) struct DownloadRule;

impl UserRule for DownloadRule {
    const SIGN_IN: &'static str = "Sign in, or send the local key, to download a backup.";
    const TOKENS: &'static str =
        "Backups are for signed-in users only. API tokens cannot download them.";
}

/// The `{id}` path parameter, checked to be a job id. Declared before the
/// user extractor, so a malformed id is a 404 before any credential is read.
pub(crate) struct JobId(String);

impl FromRequestParts<ApiState> for JobId {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ApiState,
    ) -> Result<Self, Self::Rejection> {
        let ApiPath(id) = ApiPath::<String>::from_request_parts(parts, state).await?;
        if !powview_core::transfer::jobs::is_job_id(&id) {
            return Err(ApiError::not_found(JOB_NOT_FOUND));
        }
        Ok(Self(id))
    }
}

/// `GET /api/jobs` → `{ jobs }`, the records without logs.
pub(crate) async fn list(
    State(state): State<ApiState>,
    _: SignedInUser<SeeJobsRule>,
) -> Result<NoStore<JobList>, ApiError> {
    let jobs = state.jobs().list();
    Ok(no_store(JobList { jobs }))
}

/// `GET /api/jobs/{id}` → `{ job }`, with its log.
pub(crate) async fn get_job(
    State(state): State<ApiState>,
    JobId(id): JobId,
    _: SignedInUser<SeeJobsRule>,
) -> Result<NoStore<JobReply>, ApiError> {
    let Some(job) = state.jobs().get(&id) else {
        return Err(ApiError::not_found(JOB_NOT_FOUND));
    };
    Ok(no_store(JobReply { job }))
}

/// `DELETE /api/jobs/{id}` removes a finished job and its files: 204.
pub(crate) async fn dismiss(
    State(state): State<ApiState>,
    JobId(id): JobId,
    _: SignedInUser<ManageJobsRule>,
) -> Result<StatusCode, ApiError> {
    match state.jobs().dismiss(&id).await.map_err(internal)? {
        DismissOutcome::Removed => Ok(StatusCode::NO_CONTENT),
        DismissOutcome::NotFinished => Err(ApiError::new(
            StatusCode::CONFLICT,
            ErrorCode::NotFinished,
            "Only a finished job can be removed.",
        )),
        DismissOutcome::NotFound => Err(ApiError::not_found(JOB_NOT_FOUND)),
    }
}

/// `POST /api/jobs/{id}/cancel` → `{ job }`, the job after the cancel.
pub(crate) async fn cancel(
    State(state): State<ApiState>,
    JobId(id): JobId,
    _: SignedInUser<ManageJobsRule>,
) -> Result<NoStore<JobReply>, ApiError> {
    let Some(job) = state.jobs().cancel(&id).await.map_err(internal)? else {
        return Err(ApiError::not_found(JOB_NOT_FOUND));
    };
    Ok(no_store(JobReply { job }))
}

/// `GET /api/jobs/{id}/download` streams a finished export: the whole file, or the
/// byte ranges that `ServeFile` serves.
pub(crate) async fn download(
    State(state): State<ApiState>,
    JobId(id): JobId,
    _: SignedInUser<DownloadRule>,
    request: Request,
) -> Result<Response, ApiError> {
    let jobs = state.jobs();
    let Some(job) = jobs.get(&id) else {
        return Err(ApiError::not_found(JOB_NOT_FOUND));
    };
    if job.status != JobStatus::Done || job.kind != JobKind::Export {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            ErrorCode::NotReady,
            "This backup is not ready to download.",
        ));
    }
    let Some(found) = jobs.download(&id).await.map_err(internal)? else {
        return Err(ApiError::new(
            StatusCode::GONE,
            ErrorCode::FileGone,
            "The backup file is no longer on the server.",
        ));
    };
    send_file(request, found).await
}

/// The group's routes. Each path lists the methods it serves; a wrong method is
/// answered by the router's fallback (see `lib.rs`).
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/jobs", get(list))
        .route("/api/jobs/{id}", get(get_job).delete(dismiss))
        .route("/api/jobs/{id}/cancel", post(cancel))
        .route("/api/jobs/{id}/download", get(download))
}

fn internal(error: powview_core::transfer::jobs::JobStoreError) -> ApiError {
    ApiError::internal(error)
}

/// Serves the finished export file with `ServeFile`, which answers ranges, conditional
/// requests and the 416 of a range that cannot be served. The headers of a backup are set on
/// top of its answer.
async fn send_file(request: Request, found: Download) -> Result<Response, ApiError> {
    let mut file = ServeFile::new(&found.file);
    let response = file.try_call(request).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ApiError::new(
                StatusCode::GONE,
                ErrorCode::FileGone,
                "The backup file is no longer on the server.",
            )
        } else {
            ApiError::internal(error)
        }
    })?;
    let disposition = HeaderValue::from_str(&download_disposition(&found.filename))
        .map_err(ApiError::internal)?;
    let (mut parts, body) = response.into_parts();
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    parts
        .headers
        .insert(header::CONTENT_DISPOSITION, disposition);
    parts
        .headers
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    parts.headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Ok(Response::from_parts(parts, Body::new(body)))
}
