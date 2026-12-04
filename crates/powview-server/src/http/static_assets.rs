//! The in-memory static asset table, ported from `src/lib/static-assets.ts`
//! and the asset parts of `server.ts`.
//!
//! `rust-embed` supplies the files: `build.rs` copies the Vite SPA build
//! (`dist/spa`) into `OUT_DIR/assets` before compilation, or the checked-in
//! `assets/index.html` placeholder when the client has not been built.
//! Precompressed `.br` and `.gz` siblings are stored next to their original and
//! chosen from `Accept-Encoding`; `bun run build` writes them.
//!
//! A key is a path relative to the asset root, with forward slashes and no
//! leading slash. A file named `x.js.br` is a representation of `x.js` only
//! when `x.js` exists; otherwise it is a key of its own.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use http_body::Frame;
use rust_embed::RustEmbed;

/// One stored form of a file: the bytes, the coding they are in (`None` for
/// the original) and their ETag.
#[derive(Debug, Clone)]
pub struct Representation {
    /// The file bytes.
    pub body: Vec<u8>,
    /// The coding, when this is a precompressed copy.
    pub encoding: Option<Encoding>,
    /// A strong ETag for these bytes.
    pub etag: String,
}

/// A precompressed coding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Encoding {
    /// Brotli (`.br`).
    Brotli,
    /// Gzip (`.gz`).
    Gzip,
}

impl Encoding {
    /// The suffix `scripts/precompress.ts` writes.
    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Brotli => ".br",
            Self::Gzip => ".gz",
        }
    }

    /// The `Content-Encoding` value.
    pub const fn content_encoding(self) -> &'static str {
        match self {
            Self::Brotli => "br",
            Self::Gzip => "gzip",
        }
    }
}

/// The preference order when the client accepts more than one coding.
const CODINGS: [Encoding; 2] = [Encoding::Brotli, Encoding::Gzip];

/// Hashed build output never changes under the same name.
const IMMUTABLE_CACHE: &str = "public, max-age=31536000, immutable";
/// Everything else is revalidated.
const REVALIDATE_CACHE: &str = "no-cache";

/// One file as read from disk.
#[derive(Debug, Clone)]
pub struct SourceFile {
    /// Path relative to the asset root, with `/` separators and no leading `/`.
    pub path: String,
    /// The file bytes.
    pub bytes: Vec<u8>,
    /// The MIME type, as `Bun.file().type` reports it.
    pub content_type: String,
}

/// One servable asset: the original and whichever precompressed copies exist.
#[derive(Debug, Clone)]
pub struct StaticAsset {
    /// The `Content-Type` for the original file.
    pub content_type: String,
    /// The `Cache-Control` value.
    pub cache_control: &'static str,
    /// The original bytes.
    pub identity: Representation,
    /// The precompressed copies.
    pub encoded: BTreeMap<Encoding, Representation>,
}

/// The lookup table, keyed by asset path.
#[derive(Debug, Default, Clone)]
pub struct AssetTable {
    entries: BTreeMap<String, StaticAsset>,
}

impl AssetTable {
    /// Builds the table. Copies whose original is missing are normal keys.
    pub fn from_sources(files: Vec<SourceFile>) -> Self {
        let by_path: BTreeMap<String, SourceFile> = files
            .iter()
            .map(|file| (file.path.clone(), file.clone()))
            .collect();
        let mut entries = BTreeMap::new();
        for file in &files {
            if CODINGS.iter().any(|encoding| {
                file.path
                    .strip_suffix(encoding.suffix())
                    .is_some_and(|base| by_path.contains_key(base))
            }) {
                continue;
            }
            let mut encoded = BTreeMap::new();
            for encoding in CODINGS {
                if let Some(copy) = by_path.get(&format!("{}{}", file.path, encoding.suffix())) {
                    encoded.insert(encoding, representation(copy.bytes.clone(), Some(encoding)));
                }
            }
            entries.insert(
                file.path.clone(),
                StaticAsset {
                    content_type: file.content_type.clone(),
                    cache_control: if file.path.starts_with("assets/") {
                        IMMUTABLE_CACHE
                    } else {
                        REVALIDATE_CACHE
                    },
                    identity: representation(file.bytes.clone(), None),
                    encoded,
                },
            );
        }
        Self { entries }
    }

    /// The table built from the files embedded at compile time.
    pub fn embedded() -> Self {
        let files = EmbeddedAssets::iter()
            .filter_map(|path| {
                let file = EmbeddedAssets::get(path.as_ref())?;
                let path = path.into_owned();
                let content_type = content_type_for(&path).to_owned();
                Some(SourceFile {
                    path,
                    bytes: file.data.into_owned(),
                    content_type,
                })
            })
            .collect();
        Self::from_sources(files)
    }

    /// The asset for one key, or `None`.
    pub fn get(&self, key: &str) -> Option<&StaticAsset> {
        self.entries.get(key)
    }

    /// The number of servable assets.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the table is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The response for a `GET`/`HEAD` of a table entry, or `None` when the
    /// key is not an asset. `304` when `If-None-Match` matches; no body for
    /// `HEAD`.
    pub fn response(&self, key: &str, method: &Method, headers: &HeaderMap) -> Option<Response> {
        let asset = self.entries.get(key)?;
        Some(serve_asset(asset, method, headers))
    }
}

/// The directory embedded into the binary: the SPA build `build.rs` copied, or
/// the checked-in placeholder.
#[derive(RustEmbed)]
#[folder = "$OUT_DIR/assets"]
struct EmbeddedAssets;

/// A strong ETag for one body.
///
/// The reference uses `Bun.hash` (wyhash); this is a deterministic 64-bit FNV
/// hash, so the *format* matches (`"<lowercase hex>"`) but the value differs
/// from the reference for the same bytes. Listed in the phase report.
pub fn etag_for(body: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in body {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("\"{hash:x}\"")
}

fn representation(body: Vec<u8>, encoding: Option<Encoding>) -> Representation {
    Representation {
        etag: etag_for(&body),
        body,
        encoding,
    }
}

/// Whether an `Accept-Encoding` header allows the coding. An entry for the
/// coding itself wins over `*`; a `q` value of 0 refuses it; names are
/// case-insensitive. Port of `acceptsEncoding`.
pub fn accepts_encoding(header: Option<&str>, encoding: Encoding) -> bool {
    let Some(header) = header else {
        return false;
    };
    let names: &[&str] = match encoding {
        Encoding::Brotli => &["br"],
        Encoding::Gzip => &["gzip", "x-gzip"],
    };
    let wildcard_names: &[&str] = &["*"];
    let mut named: Option<f64> = None;
    let mut wildcard: Option<f64> = None;
    for entry in header.split(',') {
        let mut parts = entry.split(';');
        let name = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        let params: Vec<&str> = parts.collect();
        if names.contains(&name.as_str()) {
            if named.is_none() {
                named = Some(quality_of(&params));
            }
        } else if wildcard_names.contains(&name.as_str()) && wildcard.is_none() {
            wildcard = Some(quality_of(&params));
        }
    }
    named.or(wildcard).unwrap_or(0.0) > 0.0
}

/// The `q` value of one `Accept-Encoding` entry. Missing means 1, invalid
/// means 0; only `0`, `0.x` (up to three decimals), `1` and `1.0…0` are valid.
fn quality_of(params: &[&str]) -> f64 {
    for param in params {
        let Some((key, value)) = param.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("q") {
            continue;
        }
        let value = value.trim();
        return if valid_quality(value) {
            value.parse().unwrap_or(0.0)
        } else {
            0.0
        };
    }
    1.0
}

fn valid_quality(value: &str) -> bool {
    if value == "0" || value == "1" {
        return true;
    }
    if let Some(rest) = value.strip_prefix("0.") {
        return rest.len() <= 3 && rest.bytes().all(|byte| byte.is_ascii_digit());
    }
    if let Some(rest) = value.strip_prefix("1.") {
        return rest.len() <= 3 && rest.bytes().all(|byte| byte == b'0');
    }
    false
}

/// Whether an `If-None-Match` header matches an ETag. GET uses weak
/// comparison, so `W/` prefixes are ignored; `*` matches everything.
pub fn matches_if_none_match(header: Option<&str>, etag: &str) -> bool {
    let Some(header) = header else {
        return false;
    };
    if header.trim() == "*" {
        return true;
    }
    header.split(',').any(|candidate| {
        candidate
            .trim()
            .strip_prefix("W/")
            .unwrap_or(candidate.trim())
            == etag
    })
}

/// The representation to send: br, then gzip, when accepted; otherwise the
/// original.
pub fn choose_representation<'a>(
    asset: &'a StaticAsset,
    accept_encoding: Option<&str>,
) -> &'a Representation {
    for encoding in CODINGS {
        if let Some(representation) = asset.encoded.get(&encoding)
            && accepts_encoding(accept_encoding, encoding)
        {
            return representation;
        }
    }
    &asset.identity
}

/// The response for a `GET` or `HEAD` of one asset.
pub fn serve_asset(asset: &StaticAsset, method: &Method, headers: &HeaderMap) -> Response {
    let accept_encoding = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok());
    let representation = choose_representation(asset, accept_encoding);
    let mut response_headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(&representation.etag) {
        response_headers.insert(header::ETAG, value);
    }
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(asset.cache_control),
    );
    response_headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok());
    if matches_if_none_match(if_none_match, &representation.etag) {
        let mut response = Response::new(Body::new(NoBody));
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        *response.headers_mut() = response_headers;
        return response;
    }
    if let Ok(value) = HeaderValue::from_str(&asset.content_type) {
        response_headers.insert(header::CONTENT_TYPE, value);
    }
    if let Ok(value) = HeaderValue::from_str(&representation.body.len().to_string()) {
        response_headers.insert(header::CONTENT_LENGTH, value);
    }
    if let Some(encoding) = representation.encoding {
        response_headers.insert(
            header::CONTENT_ENCODING,
            HeaderValue::from_static(encoding.content_encoding()),
        );
    }
    let body = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(representation.body.clone())
    };
    let mut response = Response::new(body);
    *response.headers_mut() = response_headers;
    response
}

/// An empty body whose size hint is not exact, so axum does not add a
/// `Content-Length` header to the 304 the reference sends without one.
struct NoBody;

impl http_body::Body for NoBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Poll::Ready(None)
    }
}

/// The request path after percent-decoding, or `None` when the encoding is
/// malformed.
pub fn decode_request_path(path: &str) -> Option<String> {
    super::util::decode_path(path)
}

/// The table key for a decoded request path, or `None` when the path cannot
/// name a file: no leading slash, backslashes, NUL bytes, empty segments, and
/// `.` or `..` segments are refused.
pub fn asset_key(decoded: &str) -> Option<&str> {
    let key = decoded.strip_prefix('/')?;
    if key.is_empty() || key.contains('\\') || key.contains('\0') {
        return None;
    }
    if key
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return None;
    }
    Some(key)
}

/// Paths that are clearly static. A miss on one of them gets a plain 404
/// instead of the SPA document.
pub fn is_static_request_path(decoded: &str) -> bool {
    if decoded.starts_with("/assets/") || decoded == "/favicon.ico" || decoded == "/robots.txt" {
        return true;
    }
    if let Some(rest) = decoded.strip_prefix("/apple-touch-icon")
        && !rest.contains('/')
        && rest.ends_with(".png")
    {
        return true;
    }
    decoded.ends_with(".map")
}

/// The plain 404 for a static path that is not in the table.
pub fn not_found_response() -> Response {
    super::util::text_response(StatusCode::NOT_FOUND, "Not Found", true)
}

/// The MIME type `Bun.file().type` reports for these extensions; the ones a
/// built client can contain, plus the placeholder's `.html`.
pub fn content_type_for(path: &str) -> &'static str {
    let extension = path.rsplit_once('.').map(|(_, extension)| extension);
    match extension.map(str::to_ascii_lowercase).as_deref() {
        Some("html") | Some("htm") => "text/html;charset=utf-8",
        Some("js") | Some("mjs") | Some("cjs") => "text/javascript;charset=utf-8",
        Some("css") => "text/css;charset=utf-8",
        Some("json") | Some("map") => "application/json;charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("txt") => "text/plain;charset=utf-8",
        Some("xml") => "application/xml",
        Some("webmanifest") => "application/manifest+json",
        Some("ico") => "image/x-icon",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("apng") => "image/apng",
        Some("bmp") => "image/x-ms-bmp",
        Some("tif") | Some("tiff") => "image/tiff",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("eot") => "application/vnd.ms-fontobject",
        Some("wasm") => "application/wasm",
        Some("pdf") => "application/pdf",
        Some("zip") => "application/zip",
        Some("csv") => "text/csv",
        Some("md") => "text/markdown",
        Some("yaml") | Some("yml") => "text/yaml",
        Some("toml") => "application/toml",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("ogv") => "video/ogg",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/x-wav",
        Some("ogg") => "audio/ogg",
        Some("flac") => "audio/x-flac",
        Some("aac") => "audio/x-aac",
        Some("gz") => "application/gzip",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(path: &str, bytes: &[u8]) -> SourceFile {
        SourceFile {
            path: path.to_owned(),
            bytes: bytes.to_vec(),
            content_type: content_type_for(path).to_owned(),
        }
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).expect("name"),
                HeaderValue::from_str(value).expect("value"),
            );
        }
        headers
    }

    fn table() -> AssetTable {
        AssetTable::from_sources(vec![
            source("index.html", b"<html>index</html>"),
            source("assets/app.js", b"console.log(1)"),
            source("assets/app.js.br", b"brotli"),
            source("assets/app.js.gz", b"gzip"),
            source("assets/only.gz", b"orphan"),
            source("assets/small.css", b"body{}"),
            source("favicon.ico", b"icon"),
        ])
    }

    #[test]
    fn copies_belong_to_their_original_and_orphans_are_keys() {
        let table = table();
        let app = table.get("assets/app.js").expect("app.js");
        assert_eq!(app.encoded.len(), 2);
        assert_eq!(app.encoded[&Encoding::Brotli].body, b"brotli".to_vec());
        assert!(table.get("assets/app.js.br").is_none());
        assert!(table.get("assets/only.gz").is_some());
        assert_eq!(
            table.get("assets/small.css").expect("css").cache_control,
            IMMUTABLE_CACHE
        );
        assert_eq!(
            table.get("index.html").expect("index").cache_control,
            REVALIDATE_CACHE
        );
    }

    #[test]
    fn accept_encoding_rules_match_the_reference() {
        assert!(accepts_encoding(Some("gzip"), Encoding::Gzip));
        assert!(accepts_encoding(Some("x-gzip"), Encoding::Gzip));
        assert!(accepts_encoding(Some("br, gzip"), Encoding::Brotli));
        assert!(accepts_encoding(Some("BR"), Encoding::Brotli));
        assert!(accepts_encoding(Some("*"), Encoding::Gzip));
        assert!(!accepts_encoding(Some("gzip;q=0"), Encoding::Gzip));
        assert!(!accepts_encoding(Some("*;q=0"), Encoding::Gzip));
        assert!(!accepts_encoding(Some("gzip;q=0, *"), Encoding::Gzip));
        assert!(accepts_encoding(Some("gzip;q=0.5"), Encoding::Gzip));
        assert!(accepts_encoding(Some("gzip;q=1.000"), Encoding::Gzip));
        assert!(!accepts_encoding(Some("gzip;q=1.5"), Encoding::Gzip));
        assert!(!accepts_encoding(Some("gzip;q=0.1234"), Encoding::Gzip));
        assert!(!accepts_encoding(Some("gzip;q=nope"), Encoding::Gzip));
        assert!(!accepts_encoding(None, Encoding::Gzip));
        assert!(!accepts_encoding(Some(""), Encoding::Gzip));
        assert!(!accepts_encoding(Some("deflate"), Encoding::Gzip));
    }

    #[test]
    fn representations_are_chosen_br_then_gzip() {
        let table = table();
        let app = table.get("assets/app.js").expect("app.js");
        assert_eq!(
            choose_representation(app, Some("gzip, br")).encoding,
            Some(Encoding::Brotli)
        );
        assert_eq!(
            choose_representation(app, Some("gzip")).encoding,
            Some(Encoding::Gzip)
        );
        assert_eq!(choose_representation(app, Some("identity")).encoding, None);
        assert_eq!(
            choose_representation(app, Some("br;q=0, gzip")).encoding,
            Some(Encoding::Gzip)
        );
    }

    #[test]
    fn etags_match_weakly_and_wildcards() {
        let etag = etag_for(b"abc");
        assert_eq!(etag, etag_for(b"abc"));
        assert_ne!(etag, etag_for(b"abd"));
        assert!(matches_if_none_match(Some(&etag), &etag));
        assert!(matches_if_none_match(Some(&format!("W/{etag}")), &etag));
        assert!(matches_if_none_match(Some("*"), &etag));
        assert!(matches_if_none_match(Some(&format!("x, {etag}")), &etag));
        assert!(!matches_if_none_match(Some("\"nope\""), &etag));
        assert!(!matches_if_none_match(None, &etag));
    }

    #[test]
    fn responses_carry_the_reference_headers() {
        let table = table();
        let app = table.get("assets/app.js").expect("app.js");
        let response = serve_asset(app, &Method::GET, &headers(&[("accept-encoding", "br")]));
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "br");
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "6");
        assert_eq!(response.headers()[header::CACHE_CONTROL], IMMUTABLE_CACHE);
        assert_eq!(response.headers()[header::VARY], "Accept-Encoding");
        assert!(response.headers().contains_key(header::ETAG));

        let not_modified = serve_asset(
            app,
            &Method::GET,
            &headers(&[("if-none-match", &app.identity.etag)]),
        );
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
        assert!(!not_modified.headers().contains_key(header::CONTENT_LENGTH));

        let head = serve_asset(app, &Method::HEAD, &headers(&[]));
        assert_eq!(head.headers()[header::CONTENT_LENGTH], "14");
    }

    #[test]
    fn keys_and_static_paths_follow_the_reference() {
        assert_eq!(asset_key("/assets/app.js"), Some("assets/app.js"));
        assert_eq!(asset_key("/"), None);
        assert_eq!(asset_key("/assets/"), None);
        assert_eq!(asset_key("/assets//app.js"), None);
        assert_eq!(asset_key("/assets/./app.js"), None);
        assert_eq!(asset_key("/assets/../x"), None);
        assert_eq!(asset_key("/a\\b"), None);
        assert_eq!(asset_key("/a\0b"), None);
        assert_eq!(asset_key("assets/app.js"), None);

        assert!(is_static_request_path("/assets/app.js"));
        assert!(is_static_request_path("/favicon.ico"));
        assert!(is_static_request_path("/robots.txt"));
        assert!(is_static_request_path("/apple-touch-icon.png"));
        assert!(is_static_request_path("/apple-touch-icon-180x180.png"));
        assert!(!is_static_request_path("/apple-touch-icon/x.png"));
        assert!(is_static_request_path("/app.js.map"));
        assert!(!is_static_request_path("/login"));
        assert!(!is_static_request_path("/apple-touch-icon.jpg"));
    }

    #[test]
    fn content_types_follow_bun() {
        assert_eq!(content_type_for("index.html"), "text/html;charset=utf-8");
        assert_eq!(
            content_type_for("assets/app.js"),
            "text/javascript;charset=utf-8"
        );
        assert_eq!(content_type_for("assets/app.css"), "text/css;charset=utf-8");
        assert_eq!(content_type_for("a.json"), "application/json;charset=utf-8");
        assert_eq!(content_type_for("a.svg"), "image/svg+xml");
        assert_eq!(content_type_for("a.bin"), "application/octet-stream");
    }
}
