//! GitHub's release payload and its typed parser.

use serde::Deserialize;

use super::{MAX_NOTES, ReleaseInfoBody, is_version, is_web_link};

/// The failure both a wrong release shape and an invalid release report.
pub(crate) const UNEXPECTED_RELEASE: &str = "unexpected response from GitHub";

/// GitHub's release answer, after the draft/prerelease check.
#[derive(Debug)]
pub(crate) enum GitHubReleaseResponse {
    /// A draft or prerelease: the reference reports no release without reading
    /// the remaining fields.
    NoRelease,
    /// A published release, with the fields the parser needs.
    Release(GitHubRelease),
}

/// The release fields `parseReleaseResponse` reads.
#[derive(Debug)]
pub(crate) struct GitHubRelease {
    tag_name: Option<String>,
    html_url: Option<String>,
    published_at: Option<String>,
    body: String,
}

impl<'de> Deserialize<'de> for GitHubReleaseResponse {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let data = serde_json::Value::deserialize(deserializer)?;
        let Some(fields) = data.as_object() else {
            return Err(serde::de::Error::custom(UNEXPECTED_RELEASE));
        };
        // `parseReleaseResponse` checks these before reading any other field,
        // so a draft with a malformed body is still just "no release".
        if fields.get("draft") == Some(&serde_json::Value::Bool(true))
            || fields.get("prerelease") == Some(&serde_json::Value::Bool(true))
        {
            return Ok(Self::NoRelease);
        }
        let tag_name = release_string(fields, "tag_name")?;
        let html_url = release_string(fields, "html_url")?;
        let published_at = release_string(fields, "published_at")?;
        let body = match fields.get("body") {
            None | Some(serde_json::Value::Null) => String::new(),
            Some(serde_json::Value::String(body)) => body.clone(),
            Some(_) => return Err(serde::de::Error::custom(UNEXPECTED_RELEASE)),
        };
        Ok(Self::Release(GitHubRelease {
            tag_name,
            html_url,
            published_at,
            body,
        }))
    }
}

/// One optional string field of GitHub's answer; a wrong type is the parser's
/// unexpected-response failure.
fn release_string<E>(
    fields: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Option<String>, E>
where
    E: serde::de::Error,
{
    match fields.get(key) {
        None => Ok(None),
        Some(serde_json::Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(E::custom(UNEXPECTED_RELEASE)),
    }
}

/// Reads a parsed GitHub release. Drafts and prereleases count as "no release";
/// anything else unexpected is a failure, like `parseReleaseResponse`.
pub(crate) fn parse_release_response(
    response: &GitHubReleaseResponse,
) -> Result<Option<ReleaseInfoBody>, &'static str> {
    let GitHubReleaseResponse::Release(release) = response else {
        return Ok(None);
    };
    let (Some(tag), Some(url), Some(published_at)) =
        (&release.tag_name, &release.html_url, &release.published_at)
    else {
        return Err(UNEXPECTED_RELEASE);
    };
    let version = tag.strip_prefix('v').unwrap_or(tag);
    if !is_version(version) || !is_web_link(url) {
        return Err(UNEXPECTED_RELEASE);
    }
    let notes: String = release.body.chars().take(MAX_NOTES).collect();
    Ok(Some(ReleaseInfoBody {
        version: version.to_owned(),
        url: url.to_owned(),
        published_at: published_at.to_owned(),
        notes,
    }))
}
