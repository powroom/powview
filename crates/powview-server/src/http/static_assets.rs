//! The client build that the binary embeds, and the `ServeDir` backend that
//! serves it.
//!
//! `build.rs` copies the Vite build (`dist/spa`) into `OUT_DIR/assets` before
//! compilation, or the checked-in `assets/index.html` placeholder when the
//! client has not been built. `rust-embed` puts those files into the binary.
//! [`EmbeddedBackend`] lets `tower-http`'s `ServeDir` read them: conditional
//! requests, ranges, `HEAD`, content types and the choice of a precompressed
//! copy all come from `ServeDir`.
//!
//! The precompressed copies that `scripts/precompress.ts` writes (`x.br`,
//! `x.gz`) are ordinary files of the backend. `ServeDir` picks one for a
//! request that accepts its coding, so a request for `x.br` by name gets the
//! raw file.

use std::borrow::Cow;
use std::future::{Ready, ready};
use std::io::{self, Cursor, SeekFrom};
use std::marker::PhantomData;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rust_embed::{EmbeddedFile, RustEmbed};
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};
use tower_http::services::fs::{Backend, File, Metadata};

/// The files of the client build, as `build.rs` copies them into `OUT_DIR/assets`.
#[derive(RustEmbed)]
#[folder = "$OUT_DIR/assets"]
pub struct EmbeddedAssets;

/// A `ServeDir` backend that reads the files of `E`.
///
/// The keys are the file paths relative to the root of `E`, with `/`
/// separators. A directory is not a file, so it is not found.
pub struct EmbeddedBackend<E> {
    files: PhantomData<fn() -> E>,
}

impl<E> EmbeddedBackend<E> {
    /// A backend for the files of `E`.
    pub fn new() -> Self {
        Self { files: PhantomData }
    }
}

impl<E> Default for EmbeddedBackend<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E> Clone for EmbeddedBackend<E> {
    fn clone(&self) -> Self {
        Self::new()
    }
}

impl<E: RustEmbed + 'static> Backend for EmbeddedBackend<E> {
    type File = AssetFile;
    type Metadata = AssetMetadata;
    type OpenFuture = Ready<io::Result<AssetFile>>;
    type MetadataFuture = Ready<io::Result<AssetMetadata>>;

    fn open(&self, path: PathBuf) -> Self::OpenFuture {
        ready(find::<E>(&path).map(AssetFile::from))
    }

    fn metadata(&self, path: PathBuf) -> Self::MetadataFuture {
        ready(find::<E>(&path).map(|file| AssetMetadata::from(&file)))
    }
}

/// The embedded file that a `ServeDir` path names.
///
/// `ServeDir` passes the root joined with the request path. Only normal
/// segments and `.` name a file; anything else is not found.
fn find<E: RustEmbed>(path: &Path) -> io::Result<EmbeddedFile> {
    let not_found = || io::Error::new(io::ErrorKind::NotFound, "no embedded file has this path");
    let mut segments = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(segment) => segments.push(segment.to_str().ok_or_else(not_found)?),
            _ => return Err(not_found()),
        }
    }
    if segments.is_empty() {
        return Err(not_found());
    }
    E::get(&segments.join("/")).ok_or_else(not_found)
}

/// An opened embedded file. Its bytes are read from the memory of the program
/// and are not copied.
pub struct AssetFile {
    data: Cursor<Cow<'static, [u8]>>,
    metadata: AssetMetadata,
}

impl From<EmbeddedFile> for AssetFile {
    fn from(file: EmbeddedFile) -> Self {
        Self {
            metadata: AssetMetadata::from(&file),
            data: Cursor::new(file.data),
        }
    }
}

impl AsyncRead for AssetFile {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.data).poll_read(context, buffer)
    }
}

impl AsyncSeek for AssetFile {
    fn start_seek(mut self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        Pin::new(&mut self.data).start_seek(position)
    }

    fn poll_complete(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Pin::new(&mut self.data).poll_complete(context)
    }
}

impl File for AssetFile {
    type Metadata = AssetMetadata;
    type MetadataFuture<'a>
        = Ready<io::Result<AssetMetadata>>
    where
        Self: 'a;

    fn metadata(&self) -> Self::MetadataFuture<'_> {
        ready(Ok(self.metadata.clone()))
    }
}

/// The size and modification time of an embedded file.
#[derive(Debug, Clone)]
pub struct AssetMetadata {
    len: u64,
    /// Seconds since the Unix epoch, when the build recorded one.
    modified_secs: Option<u64>,
}

impl From<&EmbeddedFile> for AssetMetadata {
    fn from(file: &EmbeddedFile) -> Self {
        Self {
            len: file.data.len() as u64,
            modified_secs: file.metadata.last_modified(),
        }
    }
}

impl Metadata for AssetMetadata {
    fn is_dir(&self) -> bool {
        false
    }

    /// The build time of the file. `ServeDir` makes its ETag and its
    /// `Last-Modified` header from it; without it, the file has neither.
    fn modified(&self) -> io::Result<SystemTime> {
        self.modified_secs
            .map(|secs| UNIX_EPOCH + Duration::from_secs(secs))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "the platform gave no modification time for this embedded file",
                )
            })
    }

    fn len(&self) -> u64 {
        self.len
    }
}
