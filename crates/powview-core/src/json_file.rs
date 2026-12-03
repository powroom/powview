//! Atomic JSON file IO for the data directory.
//!
//! Port of `src/server/json-file.server.ts`: reads validate and name the file
//! (never its contents); writes go to `<file>.<pid>.tmp` with mode 0600 and
//! are renamed over the target, so a crash never leaves a half-written file.
//! Parent directories are created with mode 0700. Like the reference, there is
//! no `fsync`: durability is rename atomicity.
//!
//! The reference serializes all writes through one process-wide promise chain.
//! These functions are synchronous and each call is atomic; layers above
//! serialize concurrent writes to the same file with their own mutex.
//! Per-file locking keeps the guarantee and lets different files write in
//! parallel. File modes below are unix-only; other platforms keep the OS
//! default, which matches the reference's node `mode` semantics there.

use std::path::Path;

use serde::Serialize;
use serde::de::DeserializeOwned;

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

impl std::fmt::Display for FileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { file, error } => write!(formatter, "{file}: {error}"),
            Self::NotJson { file } => write!(
                formatter,
                "{} is not valid: {file}: the file is not valid JSON",
                file_basename(file)
            ),
            Self::Invalid { file, message } => write!(
                formatter,
                "{} is not valid: {file}: {message}",
                file_basename(file)
            ),
        }
    }
}

impl std::error::Error for FileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { error, .. } => Some(error),
            Self::NotJson { .. } | Self::Invalid { .. } => None,
        }
    }
}

fn file_basename(file: &str) -> &str {
    Path::new(file)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(file)
}

/// Reads and validates a JSON file. Missing files and OS errors are [`FileError::Io`];
/// callers that accept a missing file check existence first, like the reference.
pub fn read_json_file<T>(path: &Path) -> Result<T, FileError>
where
    T: DeserializeOwned,
{
    let file = path.to_string_lossy().into_owned();
    let raw = std::fs::read_to_string(path).map_err(|error| FileError::Io {
        file: file.clone(),
        error,
    })?;
    // Parse twice on purpose: the first pass separates "not JSON" from "wrong
    // shape", so the messages match the reference exactly.
    let value: serde_json::Value =
        serde_json::from_str(&raw).map_err(|_| FileError::NotJson { file: file.clone() })?;
    T::deserialize(value).map_err(|error| FileError::Invalid {
        file,
        message: error.to_string(),
    })
}

/// Writes a JSON file atomically: temp file in the same directory, then rename.
///
/// The payload is pretty-printed with two spaces, like the reference.
pub fn write_json_file(path: &Path, value: &impl Serialize) -> Result<(), FileError> {
    let file = path.to_string_lossy().into_owned();
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        create_dir_0700(parent).map_err(|error| FileError::Io {
            file: file.clone(),
            error,
        })?;
    }
    let text = serde_json::to_string_pretty(value).map_err(|error| FileError::Io {
        file: file.clone(),
        error: std::io::Error::new(std::io::ErrorKind::InvalidInput, error),
    })?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = Path::new(&tmp);
    std::fs::write(tmp, &text).map_err(|error| FileError::Io {
        file: file.clone(),
        error,
    })?;
    restrict_0600(tmp).map_err(|error| FileError::Io {
        file: file.clone(),
        error,
    })?;
    std::fs::rename(tmp, path).map_err(|error| FileError::Io { file, error })?;
    Ok(())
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

fn restrict_0600(file: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(())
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
                "broken.json is not valid: {}: the file is not valid JSON",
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
}
