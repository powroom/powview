//! Receiving an upload: the bytes of a request become the file that the restore tool reads.
//!
//! The first bytes decide whether the format is the chosen one, before anything is written. A gzip
//! file is unpacked on the way. A dump for a server older than PostgreSQL 17 loses its
//! `transaction_timeout` line (see [`TimeoutFilter`]). Nothing is held in memory.
//!
//! The source has the size limit: it fails when more than the allowed bytes arrive.

use std::borrow::Cow;
use std::io::Cursor;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use async_compression::tokio::bufread::GzipDecoder;
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader, ReadBuf};
use tokio_util::sync::CancellationToken;

use crate::json_file::open_new_private_file;
use crate::transfer::format::BackupFormat;
use crate::transfer::restore::{RESTORE_SNIFF_BYTES, TimeoutFilter, restore_format_mismatch};

/// The size of the read buffer.
const CHUNK_BYTES: usize = 64 * 1024;

/// Why an upload did not become a file.
#[derive(Debug)]
pub enum UploadError {
    /// The file is empty, has another format, or is damaged. This is the text for the user.
    Refused(String),
    /// The upload was cancelled.
    Cancelled,
    /// The source failed: the client went away, or the upload is over its limit.
    Read(std::io::Error),
    /// The file could not be written.
    Write(std::io::Error),
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(message) => formatter.write_str(message),
            Self::Cancelled => formatter.write_str("The upload was cancelled."),
            Self::Read(error) => write!(formatter, "Could not read the upload: {error}"),
            Self::Write(error) => write!(formatter, "Could not write the upload: {error}"),
        }
    }
}

impl std::error::Error for UploadError {}

/// Receives an upload into `file`, which must not exist yet, and returns the size of that file.
///
/// The first bytes must match `format`; no file is created before they do. A gzip file is
/// unpacked, and `drop_timeout` removes the `transaction_timeout` line of a dump. Only the owner
/// can read the file.
///
/// # Errors
/// [`UploadError`]. A file that was begun is left for the caller to remove.
pub async fn receive_upload(
    reader: impl AsyncRead + Unpin,
    file: &Path,
    format: BackupFormat,
    drop_timeout: bool,
    cancel: &CancellationToken,
) -> Result<u64, UploadError> {
    cancel
        .run_until_cancelled(receive(reader, file, format, drop_timeout))
        .await
        .unwrap_or(Err(UploadError::Cancelled))
}

/// The work of [`receive_upload`], which a cancel drops.
async fn receive(
    mut reader: impl AsyncRead + Unpin,
    file: &Path,
    format: BackupFormat,
    drop_timeout: bool,
) -> Result<u64, UploadError> {
    let mut head = Vec::with_capacity(RESTORE_SNIFF_BYTES);
    (&mut reader)
        .take(RESTORE_SNIFF_BYTES as u64)
        .read_to_end(&mut head)
        .await
        .map_err(UploadError::Read)?;
    if head.is_empty() {
        return Err(UploadError::Refused("The file is empty.".to_owned()));
    }
    if let Some(message) = restore_format_mismatch(&head, format) {
        return Err(UploadError::Refused(message));
    }
    let mut source = Cursor::new(head).chain(reader);
    let mut sink = open_new_private_file(file)
        .await
        .map_err(UploadError::Write)?;
    let filter = drop_timeout.then(TimeoutFilter::new);
    if format != BackupFormat::SqlGz {
        return copy(&mut source, &mut sink, filter).await;
    }
    let mut decoder = GzipDecoder::new(BufReader::new(Source {
        inner: source,
        failed: false,
    }));
    // A gzip file is a series of members (RFC 1952 §2.2): `pg_dump` writes one, `cat` joins them.
    // The decoder ends after the first member unless told otherwise.
    decoder.multiple_members(true);
    match copy(&mut decoder, &mut sink, filter).await {
        Err(UploadError::Read(_)) if !decoder.get_ref().get_ref().failed => Err(
            UploadError::Refused("The compressed file is damaged or incomplete.".to_owned()),
        ),
        result => result,
    }
}

/// Copies `source` into `sink`, through the filter when there is one, and returns the number of
/// bytes written.
async fn copy(
    source: &mut (impl AsyncRead + Unpin),
    sink: &mut File,
    mut filter: Option<TimeoutFilter>,
) -> Result<u64, UploadError> {
    let mut chunk = vec![0_u8; CHUNK_BYTES];
    let mut written = 0;
    loop {
        let read = source.read(&mut chunk).await.map_err(UploadError::Read)?;
        if read == 0 {
            break;
        }
        let pieces = match &mut filter {
            None => vec![Cow::Borrowed(&chunk[..read])],
            Some(filter) => filter.push(&chunk[..read]),
        };
        for piece in pieces {
            sink.write_all(&piece).await.map_err(UploadError::Write)?;
            written += piece.len() as u64;
        }
    }
    let rest = filter.map(TimeoutFilter::finish).unwrap_or_default();
    sink.write_all(&rest).await.map_err(UploadError::Write)?;
    sink.flush().await.map_err(UploadError::Write)?;
    Ok(written + rest.len() as u64)
}

/// The source of a gzip file. It notes when it failed itself, because the decoder reports a damaged
/// file with the same type of error.
struct Source<R> {
    inner: R,
    failed: bool,
}

impl<R: AsyncRead + Unpin> AsyncRead for Source<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let read = ready!(Pin::new(&mut self.inner).poll_read(context, buffer));
        self.failed = read.is_err();
        Poll::Ready(read)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};
    use std::path::PathBuf;

    use futures_util::stream;
    use tokio_util::io::StreamReader;

    use super::*;

    /// A folder of its own for one test, removed at the end.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let folder =
                std::env::temp_dir().join(format!("powview-upload-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&folder);
            std::fs::create_dir_all(&folder).expect("scratch folder");
            Self(folder)
        }

        fn file(&self) -> PathBuf {
            self.0.join("dump.sql")
        }

        fn text(&self) -> String {
            std::fs::read_to_string(self.file()).expect("the file is text")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn upload(
        scratch: &Scratch,
        reader: impl AsyncRead + Unpin,
        format: BackupFormat,
    ) -> Result<u64, UploadError> {
        receive_upload(
            reader,
            &scratch.file(),
            format,
            false,
            &CancellationToken::new(),
        )
        .await
    }

    /// The bytes as a reader that returns one byte per read.
    fn one_by_one(bytes: &[u8]) -> impl AsyncRead + Unpin {
        StreamReader::new(stream::iter(bytes.chunks(1).map(Ok::<_, Error>)))
    }

    /// The bytes as a reader that fails after the last one.
    fn broken_off(bytes: &[u8]) -> impl AsyncRead + Unpin {
        StreamReader::new(stream::iter([
            Ok(bytes),
            Err(Error::from(ErrorKind::ConnectionReset)),
        ]))
    }

    #[tokio::test]
    async fn a_plain_file_is_stored_as_it_is() {
        // "AB" is shorter than the first bytes that decide the format.
        for content in ["CREATE TABLE t (id integer);\n-- done\n", "AB"] {
            let scratch = Scratch::new("plain");
            let size = upload(&scratch, content.as_bytes(), BackupFormat::Sql)
                .await
                .expect("received");
            assert_eq!(size, content.len() as u64);
            assert_eq!(scratch.text(), content);
        }
    }

    #[tokio::test]
    async fn an_empty_file_and_another_format_are_refused_before_a_file_exists() {
        let scratch = Scratch::new("refused");
        for (content, format, text) in [
            (&b""[..], BackupFormat::Sql, "The file is empty."),
            (
                b"PGDMP binary bytes here",
                BackupFormat::Sql,
                "The file looks like pg_dump custom, not SQL.",
            ),
        ] {
            let error = upload(&scratch, one_by_one(content), format)
                .await
                .expect_err("refused");
            assert!(matches!(error, UploadError::Refused(_)), "{error:?}");
            assert_eq!(error.to_string(), text);
            assert!(!scratch.file().exists());
        }
    }

    #[tokio::test]
    async fn chunks_of_one_byte_are_put_together() {
        let scratch = Scratch::new("one-plain");
        upload(&scratch, one_by_one(b"SELECT 1;\n"), BackupFormat::Sql)
            .await
            .expect("received");
        assert_eq!(scratch.text(), "SELECT 1;\n");

        let scratch = Scratch::new("one-gzip");
        let packed = gzip_bytes(b"SELECT 2;\n");
        upload(&scratch, one_by_one(&packed), BackupFormat::SqlGz)
            .await
            .expect("received");
        assert_eq!(scratch.text(), "SELECT 2;\n");
    }

    #[tokio::test]
    async fn a_gzip_file_is_unpacked_and_loses_its_timeout_line() {
        let scratch = Scratch::new("gzip");
        let packed = gzip_bytes(b"SET transaction_timeout = 0;\nCREATE TABLE t (id integer);\n");
        let size = receive_upload(
            packed.as_slice(),
            &scratch.file(),
            BackupFormat::SqlGz,
            true,
            &CancellationToken::new(),
        )
        .await
        .expect("received");
        assert_eq!(scratch.text(), "\nCREATE TABLE t (id integer);\n");
        assert_eq!(size, scratch.text().len() as u64, "the size of the file");
    }

    #[tokio::test]
    async fn every_member_of_a_gzip_file_is_unpacked() {
        let scratch = Scratch::new("members");
        let packed = [gzip_bytes(b"SELECT 1;\n"), gzip_bytes(b"SELECT 2;\n")].concat();
        upload(&scratch, packed.as_slice(), BackupFormat::SqlGz)
            .await
            .expect("received");
        assert_eq!(scratch.text(), "SELECT 1;\nSELECT 2;\n");
    }

    #[tokio::test]
    async fn a_damaged_gzip_file_differs_from_a_broken_connection() {
        let packed = gzip_bytes(b"SELECT 1;\nSELECT 2;\n");
        let half = &packed[..packed.len() / 2];

        let scratch = Scratch::new("damaged");
        let error = upload(&scratch, half, BackupFormat::SqlGz)
            .await
            .expect_err("cut off");
        assert!(matches!(error, UploadError::Refused(_)), "{error:?}");
        assert_eq!(
            error.to_string(),
            "The compressed file is damaged or incomplete."
        );

        for (content, format) in [
            (half, BackupFormat::SqlGz),
            (b"SELECT 1;\n", BackupFormat::Sql),
            (b"SE", BackupFormat::Sql),
        ] {
            let scratch = Scratch::new("broken");
            let error = upload(&scratch, broken_off(content), format)
                .await
                .expect_err("broken off");
            assert!(
                matches!(&error, UploadError::Read(error) if error.kind() == ErrorKind::ConnectionReset),
                "{error:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_cancel_ends_an_upload_that_waits_for_more_bytes() {
        let scratch = Scratch::new("cancelled");
        let cancel = CancellationToken::new();
        let (mut client, server) = tokio::io::duplex(64);
        client
            .write_all(b"SELECT 1;\n")
            .await
            .expect("the first bytes");
        let file = scratch.file();
        let receiving = receive_upload(server, &file, BackupFormat::Sql, false, &cancel);
        let cancelling = async {
            // The file exists when the first bytes were accepted.
            while !file.exists() {
                tokio::task::yield_now().await;
            }
            cancel.cancel();
        };
        let (received, ()) = tokio::join!(receiving, cancelling);
        let error = received.expect_err("cancelled");
        assert!(matches!(error, UploadError::Cancelled), "{error:?}");
        assert_eq!(error.to_string(), "The upload was cancelled.");
    }

    #[tokio::test]
    async fn an_existing_file_is_never_overwritten() {
        let scratch = Scratch::new("exists");
        std::fs::write(scratch.file(), "keep").expect("existing file");
        let error = upload(&scratch, &b"SELECT 1;\n"[..], BackupFormat::Sql)
            .await
            .expect_err("exists");
        assert!(matches!(error, UploadError::Write(_)), "{error:?}");
        assert_eq!(scratch.text(), "keep");
    }

    /// Minimal gzip encoder for the tests (stored blocks, crc32 + size).
    fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03];
        // Final stored DEFLATE block, split into 65535-byte pieces.
        let pieces: Vec<&[u8]> = raw.chunks(65535).collect();
        for (index, piece) in pieces.iter().enumerate() {
            let last = index + 1 == pieces.len();
            out.push(if last { 0x01 } else { 0x00 });
            let len = piece.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(piece);
        }
        if raw.is_empty() {
            out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
        }
        out.extend_from_slice(&crc32(raw).to_le_bytes());
        out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        out
    }

    fn crc32(raw: &[u8]) -> u32 {
        let mut crc = 0xffff_ffff_u32;
        for byte in raw {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
}
