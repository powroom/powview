//! Atomic JSON file IO for the data directory.
//!
//! Parent directories are created with mode 0700. A write is flushed to disk before it is renamed
//! over the file, so a power cut leaves either the old file or the new one, never an empty file.
//!
//! [`write_json_file`] and [`read_json_file`] are synchronous and each write is atomic. Concurrent
//! writes to the same file each finish with a complete file; the last rename wins. A change that
//! reads and then writes the same file needs the lock of a [`JsonStore`], which runs the change on
//! a blocking thread. File modes are unix-only; other platforms keep the OS default.

use std::io::{ErrorKind, Write};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde::Serialize;
use serde::de::DeserializeOwned;
use tempfile::NamedTempFile;

/// Reading or writing a JSON file in the data directory failed.
#[derive(Debug)]
pub enum FileError {
    /// The path could not be read, written, or renamed. Serialization of the
    /// value is folded in here: our values are plain data, so a failure
    /// carries the full serde message for diagnosis.
    Io {
        /// The path that was being accessed, as passed by the caller.
        file: String,
        /// The underlying OS or serialization error.
        error: std::io::Error,
    },
    /// The file holds bytes that are not UTF-8 text. The message never shows the bytes.
    NotUtf8 {
        /// The path that was being read.
        file: String,
    },
    /// The file is not valid JSON. The message never quotes the file: a JSON
    /// syntax error can echo a password.
    NotJson {
        /// The path that was being read.
        file: String,
    },
    /// The file parsed but does not match the expected shape.
    Invalid {
        /// The path that was being read.
        file: String,
        /// What is wrong with the shape; names the field, never secrets.
        message: String,
    },
}

impl FileError {
    /// Why the file cannot be used, without the name of the file. The text never shows the value
    /// of a file that is not valid.
    pub(crate) fn reason(&self) -> String {
        match self {
            Self::Io { error, .. } => error.to_string(),
            Self::NotUtf8 { .. } => "the file is not UTF-8 text".to_owned(),
            Self::NotJson { .. } => "the file is not valid JSON".to_owned(),
            Self::Invalid { message, .. } => message.clone(),
        }
    }
}

impl std::fmt::Display for FileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { file, error } => write!(formatter, "{file}: {error}"),
            Self::NotUtf8 { file } | Self::NotJson { file } | Self::Invalid { file, .. } => {
                write!(
                    formatter,
                    "{file} is not valid: {}. Fix the file, or restore it from a backup.",
                    self.reason()
                )
            }
        }
    }
}

impl std::error::Error for FileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { error, .. } => Some(error),
            Self::NotUtf8 { .. } | Self::NotJson { .. } | Self::Invalid { .. } => None,
        }
    }
}

/// The UTF-8 encoding of U+FEFF, the byte order mark. Some editors write it at the start of a text
/// file. Nothing that pow/view writes has one.
pub(crate) const BYTE_ORDER_MARK: &[u8] = "\u{feff}".as_bytes();

/// The bytes without one byte order mark at the start. RFC 8259 section 8.1 allows a reader to
/// skip it. A second mark is left in place, so the caller refuses it.
pub(crate) fn without_byte_order_mark(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(BYTE_ORDER_MARK).unwrap_or(bytes)
}

/// Reads a file as UTF-8 text, without one byte order mark at the start. A file that cannot be read
/// is [`FileError::Io`]; a file that is not UTF-8 is refused as [`FileError::NotUtf8`] and is never
/// changed by the caller.
pub(crate) fn read_text(path: &Path) -> Result<String, FileError> {
    let file = path.to_string_lossy().into_owned();
    let bytes = std::fs::read(path).map_err(|error| FileError::Io {
        file: file.clone(),
        error,
    })?;
    std::str::from_utf8(without_byte_order_mark(&bytes))
        .map(str::to_owned)
        .map_err(|_| FileError::NotUtf8 { file })
}

/// Reads and validates a JSON file. Missing files and OS errors are [`FileError::Io`];
/// callers that accept a missing file check existence first.
pub(crate) fn read_json_file<T>(path: &Path) -> Result<T, FileError>
where
    T: DeserializeOwned,
{
    let raw = read_text(path)?;
    parse_json(&raw, &path.to_string_lossy())
}

/// JSON text that could not be read as the wanted type. A value can be a secret, so neither case
/// quotes the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonTextError {
    /// The text is not JSON, or more text follows the value.
    NotJson,
    /// The JSON does not fit the type: the path of the field, as `tokens.0.id`, and what the field
    /// needs. An error at the top has no path.
    Invalid(String),
}

/// Reads JSON text in one pass.
///
/// # Errors
/// [`JsonTextError`] when the text is not JSON or does not fit `T`.
pub fn from_json_text<T>(raw: &str) -> Result<T, JsonTextError>
where
    T: DeserializeOwned,
{
    let mut deserializer = serde_json::Deserializer::from_str(raw);
    let value = serde_path_to_error::deserialize(&mut deserializer)
        .map_err(|error| classify_error(&error))?;
    deserializer.end().map_err(|_| JsonTextError::NotJson)?;
    Ok(value)
}

/// [`from_json_text`] for the text of a file. The error names the file.
pub(crate) fn parse_json<T>(raw: &str, file: &str) -> Result<T, FileError>
where
    T: DeserializeOwned,
{
    from_json_text(raw).map_err(|error| {
        let file = file.to_owned();
        match error {
            JsonTextError::NotJson => FileError::NotJson { file },
            JsonTextError::Invalid(message) => FileError::Invalid { file, message },
        }
    })
}

fn classify_error(error: &serde_path_to_error::Error<serde_json::Error>) -> JsonTextError {
    if error.inner().classify() != serde_json::error::Category::Data {
        return JsonTextError::NotJson;
    }
    let reason = describe_data_error(error.inner());
    JsonTextError::Invalid(at_path(&error_path(error), &reason))
}

/// The reason with the path of its field in front. An empty path is the top of the document and is
/// left out.
pub(crate) fn at_path(path: &str, reason: &str) -> String {
    if path.is_empty() {
        reason.to_owned()
    } else {
        format!("{path}: {reason}")
    }
}

/// The path of a failed field in dot notation, like `tokens.0.id` (array indexes are numbers),
/// unlike `serde_path_to_error`'s default `tokens[0].id`. Empty when the error is at the top.
pub(crate) fn error_path(error: &serde_path_to_error::Error<serde_json::Error>) -> String {
    let mut path = String::new();
    for segment in error.path() {
        match segment {
            serde_path_to_error::Segment::Seq { index } => {
                if !path.is_empty() {
                    path.push('.');
                }
                path.push_str(&index.to_string());
            }
            serde_path_to_error::Segment::Map { key }
            | serde_path_to_error::Segment::Enum { variant: key } => {
                if !path.is_empty() {
                    path.push('.');
                }
                path.push_str(key);
            }
            serde_path_to_error::Segment::Unknown => {
                if !path.is_empty() {
                    path.push('.');
                }
                path.push('?');
            }
        }
    }
    path
}

/// Turns a serde data error into text that never shows a value of the file.
///
/// serde_json writes the wrong value into its message (`invalid type: string "hunter2", expected
/// u16 at line 1 column 9`), and a value can be a password. The location is cut off as well. The
/// expected type is kept: it is the last part, after `, expected `. A name of a field, a
/// missing or repeated field, and a length quote no value, so their text is kept as it is.
/// The tests `data_errors_never_repeat_the_value` and `data_error_texts_keep_names_and_drop_values`
/// pin the texts.
pub(crate) fn describe_data_error(error: &serde_json::Error) -> String {
    let message = error.to_string();
    let location = format!(" at line {} column {}", error.line(), error.column());
    let text = if error.line() == 0 {
        message.as_str()
    } else {
        message.strip_suffix(&location).unwrap_or(&message)
    };
    const KEPT: [&str; 4] = [
        "unknown field `",
        "missing field `",
        "duplicate field `",
        "invalid length ",
    ];
    if KEPT.iter().any(|start| text.starts_with(start)) {
        return text.to_owned();
    }
    match text.rsplit_once(", expected ") {
        Some((_, expected)) => format!("invalid value, expected {expected}"),
        None => "invalid value".to_owned(),
    }
}

/// Writes a JSON file atomically.
///
/// The payload goes to a new temporary file in the same directory, which is flushed to disk and
/// then renamed over `path`. Every call uses its own temporary name, so writes to one file from
/// several threads do not share a temporary file. The temporary file is created with mode 0600 on
/// unix, and it is removed when a step fails.
///
/// The payload is pretty-printed with two spaces.
pub(crate) fn write_json_file(path: &Path, value: &impl Serialize) -> Result<(), FileError> {
    let file = path.to_string_lossy().into_owned();
    let directory = folder_of(path).ok_or_else(|| FileError::Io {
        file: file.clone(),
        error: std::io::Error::new(ErrorKind::InvalidInput, "the path has no folder"),
    })?;
    create_dir_0700(directory).map_err(|error| FileError::Io {
        file: file.clone(),
        error,
    })?;
    let text = serde_json::to_string_pretty(value).map_err(|error| FileError::Io {
        file: file.clone(),
        error: std::io::Error::new(ErrorKind::InvalidInput, error),
    })?;
    let io_error = |error| FileError::Io {
        file: file.clone(),
        error,
    };
    let mut temporary = NamedTempFile::new_in(directory).map_err(io_error)?;
    temporary.write_all(text.as_bytes()).map_err(io_error)?;
    temporary.as_file().sync_all().map_err(io_error)?;
    temporary
        .persist(path)
        .map_err(|error| io_error(error.error))?;
    Ok(())
}

/// Creates `path` with `contents`, but only when nothing exists at `path` yet.
///
/// The contents go to a new temporary file in the same folder. It is flushed to disk and then
/// linked to `path`, and the link fails when `path` exists, so a file that another caller created
/// first is never replaced. Returns `true` when the file was created and `false` when it already
/// existed; the existing file is left as it is. The temporary file is removed in every case. The
/// file has mode 0600 on unix.
///
/// # Errors
/// [`std::io::Error`] when the folder cannot be created, or the file cannot be written, flushed or
/// linked for another reason.
pub(crate) fn create_new_file(path: &Path, contents: &[u8]) -> std::io::Result<bool> {
    let directory = folder_of(path).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "the path has no folder")
    })?;
    create_dir_0700(directory)?;
    let mut temporary = NamedTempFile::new_in(directory)?;
    temporary.write_all(contents)?;
    temporary.as_file().sync_all()?;
    match temporary.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.error),
    }
}

/// The folder that holds `path`. A bare file name is in the current directory. `None` when the
/// path has no folder at all, as `/` has none.
fn folder_of(path: &Path) -> Option<&Path> {
    path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        }
    })
}

/// Creates `path` for writing, with mode 0600 on unix. It fails when `path` exists already, so a
/// file that a job or an upload is writing is never reused.
///
/// # Errors
/// [`std::io::Error`] when the file exists, or cannot be created.
pub(crate) async fn open_new_private_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path).await
}

/// Creates a directory and parents with mode 0700 (unix; best effort elsewhere).
pub(crate) fn create_dir_0700(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// Runs `work` on a blocking thread while `lock` is held, and returns what `work` returns.
///
/// The lock is taken on the blocking thread, so it stays held until `work` ends, even when the
/// caller has stopped waiting. A panic in `work` is passed on to the caller. `None` means that the
/// runtime stopped the task before it ran, so `work` did nothing.
pub(crate) async fn run_locked<T>(
    lock: Arc<Mutex<()>>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T>
where
    T: Send + 'static,
{
    let task = tokio::task::spawn_blocking(move || {
        let _guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        work()
    });
    match task.await {
        Ok(value) => Some(value),
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_) => None,
        },
    }
}

/// One JSON file of the data directory, read and changed under a lock.
///
/// Each operation runs on a blocking thread and holds the lock until its work is done, also when the
/// caller has stopped waiting, so two changes never overwrite each other. A change is written only
/// when it succeeds. Clones share the lock. A missing or blank file is read as `T::default()`. A
/// file that is not UTF-8, not JSON or not of the shape of `T` is refused, and it is never
/// overwritten.
#[derive(Debug)]
pub(crate) struct JsonStore<T> {
    path: Arc<PathBuf>,
    lock: Arc<Mutex<()>>,
    marker: PhantomData<fn() -> T>,
}

impl<T> JsonStore<T> {
    /// A store for the file at `path`. Nothing is read until the first operation.
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path: Arc::new(path),
            lock: Arc::new(Mutex::new(())),
            marker: PhantomData,
        }
    }
}

impl<T> Clone for JsonStore<T> {
    fn clone(&self) -> Self {
        Self {
            path: Arc::clone(&self.path),
            lock: Arc::clone(&self.lock),
            marker: PhantomData,
        }
    }
}

impl<T> JsonStore<T>
where
    T: Default + Serialize + DeserializeOwned + Send + 'static,
{
    /// Reads the file and returns what `read` makes of it.
    ///
    /// # Errors
    /// [`FileError`] when the file cannot be used, or when the read was stopped by a shutdown.
    pub(crate) async fn read<R>(
        &self,
        read: impl FnOnce(T) -> R + Send + 'static,
    ) -> Result<R, FileError>
    where
        R: Send + 'static,
    {
        let path = Arc::clone(&self.path);
        let task = run_locked(Arc::clone(&self.lock), move || load::<T>(&path).map(read)).await;
        task.unwrap_or_else(|| Err(stopped(&self.path)))
    }

    /// Reads the file, applies `apply` and writes the result. An error of `apply` writes nothing.
    ///
    /// # Errors
    /// The error of `apply`, or [`FileError`] (converted into `E`) when the file cannot be read or
    /// written, or when the change was stopped by a shutdown.
    pub(crate) async fn change<R, E>(
        &self,
        apply: impl FnOnce(&mut T) -> Result<R, E> + Send + 'static,
    ) -> Result<R, E>
    where
        R: Send + 'static,
        E: From<FileError> + Send + 'static,
    {
        let path = Arc::clone(&self.path);
        let task = run_locked(Arc::clone(&self.lock), move || -> Result<R, E> {
            let mut value = load::<T>(&path)?;
            let result = apply(&mut value)?;
            write_json_file(&path, &value)?;
            Ok(result)
        })
        .await;
        task.unwrap_or_else(|| Err(E::from(stopped(&self.path))))
    }
}

/// Reads a store file. A missing or blank file is `T::default()`.
fn load<T>(path: &Path) -> Result<T, FileError>
where
    T: Default + DeserializeOwned,
{
    match read_text(path) {
        Ok(raw) if raw.trim().is_empty() => Ok(T::default()),
        Ok(raw) => parse_json(&raw, &path.to_string_lossy()),
        Err(FileError::Io { error, .. }) if error.kind() == ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error),
    }
}

/// The error of an operation that the runtime stopped before it ran.
fn stopped(path: &Path) -> FileError {
    FileError::Io {
        file: path.to_string_lossy().into_owned(),
        error: std::io::Error::new(
            ErrorKind::Interrupted,
            "the operation was stopped by a shutdown",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Sample {
        name: String,
        count: u32,
    }

    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    struct Counter {
        #[serde(default)]
        count: u32,
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("powview-json-file-{}-{name}", std::process::id()))
    }

    #[test]
    fn round_trips_pretty_json_without_tmp_leftovers() {
        let dir = scratch("roundtrip");
        let path = dir.join("nested").join("sample.json");
        let value = Sample {
            name: "demo".to_owned(),
            count: 7,
        };
        write_json_file(&path, &value).expect("write works");
        assert_eq!(read_json_file::<Sample>(&path).expect("read works"), value);
        let raw = std::fs::read_to_string(&path).expect("raw read works");
        assert!(
            raw.contains("\n  \"name\""),
            "two-space pretty print: {raw}"
        );
        assert!(
            std::fs::read_dir(dir.join("nested"))
                .expect("list works")
                .all(|entry| entry.expect("entry works").file_name() == "sample.json"),
            "no .tmp leftover"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn concurrent_writes_each_finish_with_a_complete_file() {
        let dir = scratch("concurrent");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let path = dir.join("shared.json");
        let writers = 20;
        let start = std::sync::Arc::new(std::sync::Barrier::new(writers));
        let handles: Vec<_> = (0..writers)
            .map(|index| {
                let path = path.clone();
                let start = std::sync::Arc::clone(&start);
                std::thread::spawn(move || {
                    let value = Sample {
                        name: format!("writer {index}"),
                        count: u32::try_from(index).expect("index fits"),
                    };
                    start.wait();
                    write_json_file(&path, &value).map(|()| value)
                })
            })
            .collect();
        let written: Vec<Sample> = handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .expect("writer does not panic")
                    .expect("every write succeeds")
            })
            .collect();

        let stored = read_json_file::<Sample>(&path).expect("read works");
        assert!(
            written.contains(&stored),
            "the file holds one written value"
        );
        let names: Vec<String> = std::fs::read_dir(&dir)
            .expect("list works")
            .map(|entry| {
                entry
                    .expect("entry works")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(names, ["shared.json"], "no temporary file is left");
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn errors_name_the_file_and_never_quote_secrets() {
        let dir = scratch("errors");
        std::fs::create_dir_all(&dir).expect("mkdir works");

        let missing = dir.join("missing.json");
        let error = read_json_file::<Sample>(&missing).expect_err("missing file fails");
        assert!(matches!(error, FileError::Io { .. }), "{error}");
        assert!(error.to_string().contains("missing.json"), "{error}");

        let broken = dir.join("broken.json");
        std::fs::write(&broken, r#"{"name": "s3cr3t-value", broken"#).expect("write works");
        let error = read_json_file::<Sample>(&broken).expect_err("broken JSON fails");
        assert_eq!(
            error.to_string(),
            format!(
                "{} is not valid: the file is not valid JSON. Fix the file, or restore it from a backup.",
                broken.to_string_lossy()
            )
        );
        assert!(!error.to_string().contains("s3cr3t"), "{error}");

        let wrong_shape = dir.join("shape.json");
        std::fs::write(&wrong_shape, r#"{"name": "demo"}"#).expect("write works");
        let error = read_json_file::<Sample>(&wrong_shape).expect_err("shape fails");
        assert!(
            matches!(error, FileError::Invalid { .. }),
            "wrong shape is Invalid: {error}"
        );
        assert!(
            error.to_string().contains("shape.json is not valid"),
            "{error}"
        );
        assert!(error.to_string().contains("count"), "{error}");
        assert!(
            error
                .to_string()
                .ends_with("Fix the file, or restore it from a backup."),
            "{error}"
        );

        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn data_errors_never_repeat_the_value() {
        let text = |raw: &str| {
            parse_json::<Sample>(raw, "sample.json")
                .expect_err("shape fails")
                .to_string()
        };
        let wrong_type = text(r#"{"name": "demo", "count": "hunter2-secret"}"#);
        assert_eq!(
            wrong_type,
            "sample.json is not valid: count: invalid value, expected u32. Fix the file, or restore it from a backup."
        );
        assert!(!wrong_type.contains("hunter2"), "{wrong_type}");

        // The value itself contains the marker text: the cut must still land on serde's own
        // "expected" part, which is the last one.
        let marker = text(r#"{"name": "demo", "count": "a, expected b"}"#);
        assert_eq!(
            marker,
            "sample.json is not valid: count: invalid value, expected u32. Fix the file, or restore it from a backup."
        );

        let out_of_range = text(r#"{"name": "demo", "count": -5}"#);
        assert!(!out_of_range.contains("-5"), "{out_of_range}");
        assert!(
            out_of_range.contains("count: invalid value, expected u32"),
            "{out_of_range}"
        );

        let missing = text(r#"{"name": "demo"}"#);
        assert_eq!(
            missing,
            "sample.json is not valid: missing field `count`. Fix the file, or restore it from a backup."
        );
    }

    // The types below are only read through `Deserialize`, which never reads their fields or
    // variants, so the lint is expected here.
    #[derive(Debug, Deserialize)]
    enum Mode {
        Read,
        Write,
    }

    #[derive(Debug, Deserialize)]
    #[expect(dead_code, reason = "only deserialized; the test reads the error text")]
    struct WithMode {
        mode: Mode,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    #[expect(dead_code, reason = "only deserialized; the test reads the error text")]
    struct Strict {
        name: String,
    }

    #[derive(Debug, Deserialize)]
    #[expect(dead_code, reason = "only deserialized; the test reads the error text")]
    struct WithPair {
        pair: (u8, u8),
    }

    /// The message of the shape error that `parse_json` makes of `raw`: the path and the reason.
    fn shape_message<T: DeserializeOwned>(raw: &str) -> String {
        match parse_json::<T>(raw, "sample.json")
            .err()
            .expect("the shape is wrong")
        {
            FileError::Invalid { message, .. } => message,
            other => panic!("expected a shape error, got {other}"),
        }
    }

    #[test]
    fn data_error_texts_keep_names_and_drop_values() {
        // Field names, variant names and lengths are no values of the file, so they stay. A value
        // that is wrong for its type goes, and so does the value of a variant that is unknown.
        let unknown_field = shape_message::<Strict>(r#"{"name": "a", "password": "hunter2"}"#);
        assert_eq!(
            unknown_field,
            "password: unknown field `password`, expected `name`"
        );
        let unknown_variant = shape_message::<WithMode>(r#"{"mode": "hunter2"}"#);
        assert_eq!(
            unknown_variant,
            "mode: invalid value, expected `Read` or `Write`"
        );
        let duplicate = shape_message::<Sample>(r#"{"name": "a", "name": "hunter2", "count": 1}"#);
        assert_eq!(duplicate, "duplicate field `name`");
        let short = shape_message::<WithPair>(r#"{"pair": [1]}"#);
        assert_eq!(short, "pair: invalid length 1, expected a tuple of size 2");
        let wrong_type = shape_message::<Sample>(r#"{"name": "demo", "count": true}"#);
        assert_eq!(wrong_type, "count: invalid value, expected u32");
        for message in [
            &unknown_field,
            &unknown_variant,
            &duplicate,
            &short,
            &wrong_type,
        ] {
            assert!(!message.contains("hunter2"), "{message}");
        }
    }

    #[tokio::test]
    async fn a_byte_order_mark_at_the_start_is_skipped() {
        let dir = scratch("bom");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let path = dir.join("sample.json");
        std::fs::write(
            &path,
            [BYTE_ORDER_MARK, br#"{"name": "demo", "count": 7}"#].concat(),
        )
        .expect("write works");
        assert_eq!(
            read_json_file::<Sample>(&path).expect("a mark is skipped"),
            Sample {
                name: "demo".to_owned(),
                count: 7
            }
        );

        let store_path = dir.join("counter.json");
        std::fs::write(&store_path, [BYTE_ORDER_MARK, br#"{"count": 5}"#].concat())
            .expect("write works");
        let store = JsonStore::<Counter>::new(store_path);
        assert_eq!(
            store
                .read(|counter| counter.count)
                .await
                .expect("a mark is skipped"),
            5
        );
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn a_second_byte_order_mark_is_refused_as_not_json() {
        let dir = scratch("bom-twice");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let path = dir.join("sample.json");
        std::fs::write(
            &path,
            [
                BYTE_ORDER_MARK,
                BYTE_ORDER_MARK,
                br#"{"name": "demo", "count": 7}"#,
            ]
            .concat(),
        )
        .expect("write works");
        let error = read_json_file::<Sample>(&path).expect_err("two marks fail");
        assert!(matches!(error, FileError::NotJson { .. }), "{error}");
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn a_file_of_only_a_byte_order_mark_is_as_empty_as_an_empty_file() {
        let dir = scratch("bom-only");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let empty = dir.join("empty.json");
        std::fs::write(&empty, b"").expect("write works");
        let mark = dir.join("mark.json");
        std::fs::write(&mark, BYTE_ORDER_MARK).expect("write works");
        let empty_error = read_json_file::<Sample>(&empty).expect_err("empty fails");
        let mark_error = read_json_file::<Sample>(&mark).expect_err("mark only fails");
        assert!(
            matches!(mark_error, FileError::NotJson { .. }),
            "{mark_error}"
        );
        assert_eq!(
            mark_error.to_string().replace("mark.json", "empty.json"),
            empty_error.to_string()
        );
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn parse_json_rejects_trailing_text_as_not_json() {
        let error =
            parse_json::<Sample>(r#"{"name": "demo", "count": 1} tail-secret"#, "sample.json")
                .expect_err("trailing text fails");
        assert!(matches!(error, FileError::NotJson { .. }), "{error}");
        assert!(!error.to_string().contains("tail-secret"), "{error}");
    }

    #[test]
    fn nested_errors_use_dot_paths_for_indexes() {
        #[derive(Debug, Deserialize)]
        struct Outer {
            #[expect(dead_code, reason = "only deserialized; the test reads the error text")]
            items: Vec<Sample>,
        }
        let error = parse_json::<Outer>(
            r#"{"items": [{"name": "a", "count": 1}, {"name": "b", "count": "x"}]}"#,
            "outer.json",
        )
        .expect_err("second item fails");
        assert_eq!(
            error.to_string(),
            "outer.json is not valid: items.1.count: invalid value, expected u32. Fix the file, or restore it from a backup."
        );
    }

    #[tokio::test]
    async fn a_file_that_is_not_utf_8_is_refused_and_never_read_lossily() {
        let dir = scratch("utf8");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let path = dir.join("bytes.json");
        std::fs::write(&path, b"{\"name\": \"caf\xff\", \"count\": 1}").expect("write works");

        let error = read_json_file::<Sample>(&path).expect_err("invalid UTF-8 fails");
        assert!(matches!(error, FileError::NotUtf8 { .. }), "{error}");
        assert_eq!(
            error.to_string(),
            format!(
                "{} is not valid: the file is not UTF-8 text. Fix the file, or restore it from a backup.",
                path.to_string_lossy()
            )
        );

        let store = JsonStore::<Counter>::new(path.clone());
        let error = store
            .read(|counter| counter.count)
            .await
            .expect_err("the store refuses it too");
        assert!(matches!(error, FileError::NotUtf8 { .. }), "{error}");
        assert_eq!(
            std::fs::read(&path).expect("read works"),
            b"{\"name\": \"caf\xff\", \"count\": 1}"
        );

        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn create_new_file_never_replaces_an_existing_file() {
        let dir = scratch("create-new");
        let path = dir.join("nested").join("key");
        assert!(create_new_file(&path, b"first").expect("creates the file"));
        assert!(
            !create_new_file(&path, b"second").expect("an existing file is not an error"),
            "the second caller is told the file exists"
        );
        assert_eq!(std::fs::read(&path).expect("read works"), b"first");
        let names: Vec<String> = std::fs::read_dir(dir.join("nested"))
            .expect("list works")
            .map(|entry| {
                entry
                    .expect("entry works")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(names, ["key"], "no temporary file is left");
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[cfg(unix)]
    #[test]
    fn written_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("perms");
        let path = dir.join("secret.json");
        write_json_file(
            &path,
            &Sample {
                name: "x".to_owned(),
                count: 1,
            },
        )
        .expect("write works");
        let mode = std::fs::metadata(&path)
            .expect("stat works")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "file mode is 0600");
        let dir_mode = std::fs::metadata(&dir)
            .expect("stat works")
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700, "dir mode is 0700");
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn a_store_reads_a_missing_or_blank_file_as_the_default() {
        let dir = scratch("store-default");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let path = dir.join("counter.json");
        let store = JsonStore::<Counter>::new(path.clone());
        assert_eq!(
            store.read(|counter| counter).await.expect("missing"),
            Counter::default()
        );

        std::fs::write(&path, " \n\t").expect("write works");
        assert_eq!(
            store.read(|counter| counter).await.expect("blank"),
            Counter::default()
        );
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn a_failing_change_writes_nothing_and_a_good_one_is_saved() {
        let dir = scratch("store-change");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let path = dir.join("counter.json");
        let store = JsonStore::<Counter>::new(path.clone());

        let error = store
            .change(|_| {
                Err::<(), FileError>(FileError::Io {
                    file: "test".to_owned(),
                    error: std::io::Error::other("refused"),
                })
            })
            .await
            .expect_err("the change fails");
        assert!(error.to_string().contains("refused"), "{error}");
        assert!(!path.exists(), "a failing change writes no file");

        let total = store
            .change(|counter| {
                counter.count += 5;
                Ok::<_, FileError>(counter.count)
            })
            .await
            .expect("change works");
        assert_eq!(total, 5);
        assert_eq!(
            read_json_file::<Counter>(&path).expect("file reads"),
            Counter { count: 5 }
        );
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn changes_of_one_store_run_one_after_another() {
        let dir = scratch("store-serial");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let store = JsonStore::<Counter>::new(dir.join("counter.json"));
        let mut tasks = Vec::new();
        for _ in 0..30 {
            let store = store.clone();
            tasks.push(tokio::spawn(async move {
                store
                    .change(|counter| {
                        counter.count += 1;
                        Ok::<_, FileError>(())
                    })
                    .await
                    .expect("change works");
            }));
        }
        for task in tasks {
            task.await.expect("task does not panic");
        }
        assert_eq!(
            store
                .read(|counter| counter.count)
                .await
                .expect("read works"),
            30
        );
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }
}
