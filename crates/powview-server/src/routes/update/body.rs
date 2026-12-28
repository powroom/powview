//! GitHub's release payload and its check against the rules of the update check.

use semver::Version;
use serde::Deserialize;

use super::{MAX_NOTES, Release, ReleaseInfoBody};

/// The release fields that the update check reads. GitHub sends every field for
/// each release, drafts included; `published_at` and `body` may be `null`.
#[derive(Debug, Deserialize)]
pub(crate) struct GitHubRelease {
    tag_name: String,
    html_url: String,
    published_at: Option<String>,
    body: Option<String>,
    draft: bool,
    prerelease: bool,
}

impl GitHubRelease {
    /// Reads the release. A draft or a prerelease is `Ok(None)`: it is not the
    /// newest release. Any other release must have a version tag, a `https` page
    /// and a publication time.
    ///
    /// # Errors
    /// The reason the release is not usable.
    pub(crate) fn into_release(self) -> Result<Option<Release>, &'static str> {
        if self.draft || self.prerelease {
            return Ok(None);
        }
        let Some(published_at) = self.published_at else {
            return Err("the release has no publication time");
        };
        let version_text = self.tag_name.strip_prefix('v').unwrap_or(&self.tag_name);
        let Ok(version) = Version::parse(version_text) else {
            return Err("the release tag is not a version");
        };
        if !is_web_link(&self.html_url) {
            return Err("the release page is not an https link");
        }
        let notes: String = self
            .body
            .unwrap_or_default()
            .chars()
            .take(MAX_NOTES)
            .collect();
        Ok(Some(Release {
            version,
            info: ReleaseInfoBody {
                version: version_text.to_owned(),
                url: self.html_url,
                published_at,
                notes,
            },
        }))
    }
}

/// True when the text parses as an absolute URL whose scheme is `https`.
fn is_web_link(text: &str) -> bool {
    url::Url::parse(text).is_ok_and(|url| url.scheme() == "https")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Reads one GitHub answer as `fetch_release` does: the typed deserializer,
    /// then the release rules.
    fn parse(value: serde_json::Value) -> Result<Option<Release>, String> {
        let release: GitHubRelease = serde_json::from_value(value).map_err(|e| e.to_string())?;
        release.into_release().map_err(str::to_owned)
    }

    fn published() -> serde_json::Value {
        json!({
            "tag_name": "v0.1.1",
            "html_url": "https://github.com/powroom/powview/releases/tag/v0.1.1",
            "published_at": "2026-11-20T10:00:00Z",
            "body": "Faster table loading.",
            "draft": false,
            "prerelease": false
        })
    }

    fn with(key: &str, value: serde_json::Value) -> serde_json::Value {
        let mut object = published().as_object().cloned().expect("object");
        object.insert(key.to_owned(), value);
        serde_json::Value::Object(object)
    }

    #[test]
    fn a_published_release_is_read() {
        let parsed = parse(published()).expect("valid").expect("release");
        assert_eq!(parsed.info.version, "0.1.1");
        assert_eq!(parsed.version, Version::parse("0.1.1").expect("version"));
        assert_eq!(parsed.info.notes, "Faster table loading.");
        assert_eq!(parsed.info.published_at, "2026-11-20T10:00:00Z");
    }

    #[test]
    fn a_draft_or_a_prerelease_is_no_release_whatever_its_other_fields() {
        let draft = json!({
            "tag_name": "v0.1.1",
            "html_url": "https://github.com/powroom/powview/releases/tag/v0.1.1",
            "published_at": null,
            "body": null,
            "draft": true,
            "prerelease": false
        });
        assert!(parse(draft).expect("draft").is_none());
        assert!(
            parse(with("prerelease", json!(true)))
                .expect("prerelease")
                .is_none()
        );
    }

    #[test]
    fn a_wrong_or_missing_field_is_refused() {
        for bad in [
            json!({ "tag_name": "v0.1.1" }),
            with("tag_name", json!("latest")),
            with("tag_name", json!("v0.1")),
            with("html_url", json!("javascript:alert(1)")),
            with("html_url", json!("http://github.com/x")),
            with("body", json!(42)),
            with("draft", json!("no")),
            with("published_at", json!(null)),
            json!(null),
            json!([1]),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_null_body_is_empty_notes() {
        let parsed = parse(with("body", json!(null)))
            .expect("valid")
            .expect("release");
        assert_eq!(parsed.info.notes, "");
    }

    #[test]
    fn notes_are_cut_to_the_limit() {
        let long = parse(with("body", json!("x".repeat(5000))))
            .expect("valid")
            .expect("release");
        assert_eq!(long.info.notes.chars().count(), MAX_NOTES);
    }

    #[test]
    fn web_links_must_be_https() {
        assert!(is_web_link("https://example.test/a"));
        assert!(!is_web_link("http://example.test/a"));
        assert!(!is_web_link("javascript:alert(1)"));
        assert!(!is_web_link("not a url"));
    }
}
