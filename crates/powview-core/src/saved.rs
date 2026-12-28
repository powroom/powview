//! Saved SQL queries and saved table views.
//!
//! Both kinds live in their own JSON file in the data directory. The two files share the rules
//! that this module holds: the `version` key, the name check and the way a number is written in a
//! message.

use std::fmt;

use serde::de::{self, Deserializer, Expected, Unexpected};
use serde::{Deserialize, Serialize, Serializer};

pub mod queries;
pub mod views;

/// The version that both files are written with.
const FILE_VERSION: u8 = 1;

/// The `version` key of a saved file. It is always written as [`FILE_VERSION`]. A file without the
/// key is read as that version. Any other version is refused, because this program does not know
/// its layout, and the file is then left unchanged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FileVersion;

impl Serialize for FileVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(FILE_VERSION)
    }
}

impl<'de> Deserialize<'de> for FileVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match u8::deserialize(deserializer)? {
            FILE_VERSION => Ok(Self),
            other => Err(de::Error::invalid_value(
                Unexpected::Unsigned(u64::from(other)),
                &KnownVersion,
            )),
        }
    }
}

/// What [`FileVersion`] accepts, for the error message.
struct KnownVersion;

impl Expected for KnownVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "version {FILE_VERSION}")
    }
}

/// Why a name cannot be stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameError {
    /// The name is blank.
    Blank,
    /// The name is longer than the limit.
    TooLong,
}

/// Checks the name of a saved record against its limit of `max` characters. The text is not
/// changed: the route trims a label once, before it gets here.
///
/// # Errors
/// [`NameError::Blank`] for a blank name and [`NameError::TooLong`] above `max` characters.
pub(crate) fn check_name(name: &str, max: usize) -> Result<(), NameError> {
    if name.trim().is_empty() {
        return Err(NameError::Blank);
    }
    if name.chars().count() > max {
        return Err(NameError::TooLong);
    }
    Ok(())
}

/// A number written with a comma before every group of three digits, as the messages show limits:
/// `1,000,000`.
pub(crate) fn with_separators(number: usize) -> String {
    let digits = number.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.char_indices() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Helpers that the tests of both saved files share.

    use std::path::{Path, PathBuf};

    /// A folder for one test of the file `store` (such as `saved-queries`). The name is unique to
    /// this process and test, and the folder is removed first. The test removes it at its end.
    pub(crate) fn scratch(store: &str, name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("powview-{store}-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// The message of a file that cannot be used, as the user reads it.
    pub(crate) fn refused(file: &Path, reason: &str) -> String {
        format!(
            "{} is not valid: {reason}. Fix the file, or restore it from a backup.",
            file.to_string_lossy()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_separators_groups_digits_in_threes() {
        assert_eq!(with_separators(0), "0");
        assert_eq!(with_separators(80), "80");
        assert_eq!(with_separators(999), "999");
        assert_eq!(with_separators(1_000), "1,000");
        assert_eq!(with_separators(2_000), "2,000");
        assert_eq!(with_separators(10_000), "10,000");
        assert_eq!(with_separators(1_234_567), "1,234,567");
        assert_eq!(with_separators(1_000_000), "1,000,000");
    }

    #[test]
    fn check_name_refuses_blank_and_long_names_by_characters() {
        assert_eq!(check_name("  a ", 4), Ok(()));
        assert_eq!(check_name("   ", 4), Err(NameError::Blank));
        assert_eq!(check_name("12345", 4), Err(NameError::TooLong));
        // An emoji is one character.
        assert_eq!(check_name(&"😀".repeat(4), 4), Ok(()));
        assert_eq!(check_name(&"😀".repeat(5), 4), Err(NameError::TooLong));
    }

    #[test]
    fn the_version_is_written_as_one_and_only_one_is_read() {
        assert_eq!(serde_json::to_string(&FileVersion).expect("writes"), "1");
        let read: FileVersion = serde_json::from_str("1").expect("reads");
        assert_eq!(read, FileVersion);
        let error = serde_json::from_str::<FileVersion>("2").expect_err("unknown version");
        assert!(
            error
                .to_string()
                .starts_with("invalid value: integer `2`, expected version 1"),
            "{error}"
        );
        assert!(serde_json::from_str::<FileVersion>("\"1\"").is_err());
    }
}
