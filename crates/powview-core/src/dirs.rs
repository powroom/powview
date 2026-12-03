//! Data directory resolution.
//!
//! Port of `dataDir()` in `src/server/store.server.ts`: everything pow/view
//! keeps on disk lives in `$POWVIEW_DATA_DIR`, else in `./.data`. The
//! environment is read on every call so tests can point it elsewhere, exactly
//! like the reference.

use std::path::PathBuf;

/// Resolves the data directory, always as an absolute path when the current
/// directory is known.
///
/// An empty or missing `POWVIEW_DATA_DIR` falls back to `./.data`, matching the
/// reference (an empty string is falsy in TypeScript). Relative values resolve
/// against the current directory, like `path.resolve`.
pub fn data_dir() -> PathBuf {
    let raw = std::env::var("POWVIEW_DATA_DIR").unwrap_or_default();
    let base = if raw.is_empty() {
        current_dir().join(".data")
    } else {
        PathBuf::from(raw)
    };
    if base.is_absolute() {
        base
    } else {
        current_dir().join(base)
    }
}

/// The current directory, or `.` when it cannot be read.
pub(crate) fn current_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    /// Restores `POWVIEW_DATA_DIR` when the test ends. Everything runs in one
    /// test function because environment variables are process-global.
    struct Restore(Option<String>);

    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: this test binary touches `POWVIEW_DATA_DIR` only here,
            // and only from this one sequential test.
            unsafe {
                match &self.0 {
                    Some(value) => env::set_var("POWVIEW_DATA_DIR", value),
                    None => env::remove_var("POWVIEW_DATA_DIR"),
                }
            }
        }
    }

    #[test]
    fn resolves_like_the_reference() {
        let _restore = Restore(env::var("POWVIEW_DATA_DIR").ok());
        // SAFETY: see `Restore`.
        unsafe {
            env::remove_var("POWVIEW_DATA_DIR");
            assert_eq!(data_dir(), env::current_dir().unwrap().join(".data"));

            env::set_var("POWVIEW_DATA_DIR", "");
            assert_eq!(data_dir(), env::current_dir().unwrap().join(".data"));

            env::set_var("POWVIEW_DATA_DIR", "/var/lib/powview");
            assert_eq!(data_dir(), PathBuf::from("/var/lib/powview"));

            env::set_var("POWVIEW_DATA_DIR", "relative/dir");
            assert_eq!(data_dir(), env::current_dir().unwrap().join("relative/dir"));
        }
    }
}
