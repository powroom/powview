//! Moving data in and out: database backups and restores as background jobs, table export and CSV import.

mod csv_reader;
pub mod dump;
pub mod export;
pub mod format;
pub mod import_csv;
pub mod jobs;
pub mod local_port;
pub mod log_tail;
pub mod pg_target;
pub mod restore;
pub mod run;
#[cfg(all(test, unix))]
#[path = "../tests/common/program.rs"]
mod test_program;
pub mod upload;

/// The longest file name stem that [`safe_file_stem`] returns, in characters.
const MAX_STEM_CHARS: usize = 120;

/// A plain ASCII file name stem made from `name`, for a download. ASCII letters, digits, `.`, `_`
/// and `-` stay. The other characters are left out, and one `_` joins the parts between them. Dots
/// at the start are removed, because they would hide the file. At most 120 characters are kept.
/// When nothing is left, the stem is `fallback`.
pub(crate) fn safe_file_stem(name: &str, fallback: &str) -> String {
    let kept =
        |character: char| character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-');
    let parts: Vec<&str> = name
        .split(|character| !kept(character))
        .filter(|part| !part.is_empty())
        .collect();
    let stem: String = parts
        .join("_")
        .trim_start_matches('.')
        .chars()
        .take(MAX_STEM_CHARS)
        .collect();
    if stem.is_empty() {
        fallback.to_owned()
    } else {
        stem
    }
}

#[cfg(test)]
mod tests {
    use super::safe_file_stem;

    #[test]
    fn stems_keep_plain_names_and_replace_the_rest() {
        assert_eq!(safe_file_stem("shop", "x"), "shop");
        assert_eq!(safe_file_stem("my-table.v2", "x"), "my-table.v2");
        assert_eq!(safe_file_stem("a b/c\"d", "x"), "a_b_c_d");
        assert_eq!(safe_file_stem("a!!b", "x"), "a_b");
        assert_eq!(safe_file_stem("\"Größe\"", "x"), "Gr_e");
    }

    #[test]
    fn stems_keep_the_underscores_of_the_name_and_drop_leading_dots() {
        assert_eq!(
            safe_file_stem("_prisma_migrations", "x"),
            "_prisma_migrations"
        );
        assert_eq!(safe_file_stem("a__b_", "x"), "a__b_");
        assert_eq!(safe_file_stem("..hidden", "x"), "hidden");
        assert_eq!(safe_file_stem("../../etc", "x"), "_.._etc");
    }

    #[test]
    fn stems_have_the_fallback_when_nothing_is_left() {
        assert_eq!(safe_file_stem("", "export"), "export");
        assert_eq!(safe_file_stem("日本", "database"), "database");
        assert_eq!(safe_file_stem("..", "export"), "export");
    }

    #[test]
    fn stems_keep_at_most_120_characters() {
        let long = "a".repeat(200);
        assert_eq!(safe_file_stem(&long, "x").len(), 120);
        let exact = "b".repeat(120);
        assert_eq!(safe_file_stem(&exact, "x"), exact);
    }
}
