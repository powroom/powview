//! The statements that databases, roles and privileges share: the result the client shows, the
//! runs of planned statements, and the checks and texts of names and settings.
//!
//! Every statement is built here or in the module that plans it, from identifiers quoted with
//! `quote_ident` and values quoted with [`quote_literal`]. Nothing from the client is run as SQL.

use serde::Serialize;

use crate::admin::error::AdminError;
use crate::admin::introspect::DatabaseSetting;
use crate::postgres::{Connection, PgError};
use crate::query::literal::quote_literal;
use crate::query::pg_error::PgErrorInfo;

/// The settings whose value is a list of names. PostgreSQL quotes each literal of such a value as
/// one name, so the list has to be written one literal per name.
const LIST_SETTINGS: [&str; 5] = [
    "local_preload_libraries",
    "output_plugin_libraries",
    "search_path",
    "session_preload_libraries",
    "temp_tablespaces",
];

/// The outcome of a run of statements, as the client shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminResult {
    /// Whether every planned statement finished.
    pub ok: bool,
    /// Every statement that was planned, in the order they run.
    pub statements: Vec<String>,
    /// How many statements finished before the end or the error.
    pub ran: usize,
    /// The statement that failed, or `null`.
    pub failed_statement: Option<String>,
    /// The error of the failed statement, or `null`.
    pub error: Option<PgErrorInfo>,
}

impl AdminResult {
    /// A result where every statement ran.
    pub(crate) fn success(statements: &[String], ran: usize) -> Self {
        Self {
            ok: true,
            statements: statements.to_vec(),
            ran,
            failed_statement: None,
            error: None,
        }
    }

    /// A result that stopped at `failed` with `error`.
    fn failure(statements: &[String], ran: usize, failed: &str, error: &PgError) -> Self {
        Self {
            ok: false,
            statements: statements.to_vec(),
            ran,
            failed_statement: Some(failed.to_owned()),
            error: Some(PgErrorInfo::from(error)),
        }
    }

    /// Replaces PostgreSQL's message by one the user can act on when the failure has this SQLSTATE.
    pub(crate) fn explain(&mut self, code: &str, message: &str) {
        if let Some(error) = self.error.as_mut()
            && error.code.as_deref() == Some(code)
        {
            error.message = message.to_owned();
        }
    }
}

/// Whether a change runs its planned statements or only returns them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Run {
    /// Plans the statements and returns them. Nothing is changed and no pool is closed.
    Preview,
    /// Plans the statements and runs them.
    Execute,
}

/// Runs the statements one by one, stopping at the first error.
///
/// There is no transaction: each statement commits on its own. A failure is a value in the result,
/// also a lost connection, because the caller decides what to show.
pub async fn run_statements(connection: &mut Connection, statements: Vec<String>) -> AdminResult {
    let mut ran = 0_usize;
    for statement in &statements {
        match connection.execute(statement.as_str()).await {
            Ok(_) => ran += 1,
            Err(error) => return AdminResult::failure(&statements, ran, statement, &error),
        }
    }
    AdminResult::success(&statements, ran)
}

/// Runs the statements in one transaction.
///
/// Either all of them commit or none does: on the first error the transaction is rolled back and
/// `ran` is 0. A failed `ROLLBACK` needs no handling here. The connection then still has an open
/// transaction, and the pool closes such a connection when it is given back.
pub async fn run_transaction(connection: &mut Connection, statements: Vec<String>) -> AdminResult {
    if let Err(error) = connection.batch("BEGIN").await {
        return AdminResult::failure(&statements, 0, "BEGIN", &error);
    }
    for statement in &statements {
        if let Err(error) = connection.execute(statement.as_str()).await {
            let _ = connection.batch("ROLLBACK").await;
            return AdminResult::failure(&statements, 0, statement, &error);
        }
    }
    if let Err(error) = connection.batch("COMMIT").await {
        let _ = connection.batch("ROLLBACK").await;
        return AdminResult::failure(&statements, 0, "COMMIT", &error);
    }
    AdminResult::success(&statements, statements.len())
}

/// Why a database or role name cannot be used, or `None`. `taken` lists the existing names. The
/// name is compared exactly: PostgreSQL keeps a space in a name, so nothing is trimmed.
pub(crate) fn name_problem(name: &str, taken: &[String]) -> Option<&'static str> {
    if name.is_empty() {
        return Some("The name is required.");
    }
    if name.len() > 63 {
        return Some("The name can have at most 63 bytes.");
    }
    if taken.iter().any(|taken| taken == name) {
        return Some("The name is already used.");
    }
    None
}

/// Why a connection limit cannot be used, or `None`. No limit is `None`, never a negative number.
pub(crate) fn connection_limit_problem(limit: Option<i32>) -> Option<&'static str> {
    limit.is_some_and(|limit| limit < 0).then_some(
        "Connection limit must be a whole number, 0 or more. Leave it empty for no limit.",
    )
}

/// Whether a text can be the name of a setting. The name goes into a statement without quotes.
fn is_setting_name(name: &str) -> bool {
    name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '.'))
}

/// Whether the setting is one of [`LIST_SETTINGS`]. The name is compared without case.
fn is_list_setting(name: &str) -> bool {
    LIST_SETTINGS
        .iter()
        .any(|list| list.eq_ignore_ascii_case(name))
}

/// Whether a character separates words of a list, as `scanner_isspace` does in PostgreSQL.
fn is_space(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | '\r' | '\u{0b}' | '\u{0c}')
}

/// The names of a list setting, split the way PostgreSQL splits them: commas separate names, white
/// space around a name does not count, and a name in double quotes can hold anything (`""` stands
/// for one quote). Another name ends at white space or a comma and is taken as it is written.
///
/// An empty text is an empty list. `None` when the text is no list: an empty name without quotes,
/// two names without a comma, or a quote that is not closed.
pub(crate) fn list_names(value: &str) -> Option<Vec<String>> {
    let characters: Vec<char> = value.chars().collect();
    let mut at = 0;
    let skip_space = |at: &mut usize| {
        while characters
            .get(*at)
            .is_some_and(|character| is_space(*character))
        {
            *at += 1;
        }
    };
    skip_space(&mut at);
    let mut names = Vec::new();
    if at == characters.len() {
        return Some(names);
    }
    loop {
        let name = if characters.get(at) == Some(&'"') {
            let mut name = String::new();
            at += 1;
            loop {
                match characters.get(at) {
                    None => return None,
                    Some('"') if characters.get(at + 1) == Some(&'"') => {
                        name.push('"');
                        at += 2;
                    }
                    Some('"') => {
                        at += 1;
                        break;
                    }
                    Some(character) => {
                        name.push(*character);
                        at += 1;
                    }
                }
            }
            name
        } else {
            let start = at;
            while characters
                .get(at)
                .is_some_and(|character| *character != ',' && !is_space(*character))
            {
                at += 1;
            }
            if at == start {
                return None;
            }
            characters[start..at].iter().collect()
        };
        names.push(name);
        skip_space(&mut at);
        match characters.get(at) {
            None => return Some(names),
            Some(',') => {
                at += 1;
                skip_space(&mut at);
            }
            Some(_) => return None,
        }
    }
}

/// The value of a setting in SQL, or `None` when the setting is a list and the value is no list.
///
/// A list setting gets one literal per name, joined with `, `, as `pg_dump` writes it. An empty list
/// is `''`. Any other setting gets its value as one literal.
pub(crate) fn setting_value_sql(name: &str, value: &str) -> Option<String> {
    if !is_list_setting(name) {
        return Some(quote_literal(value));
    }
    let names = list_names(value)?;
    if names.is_empty() {
        return Some("''".to_owned());
    }
    Some(
        names
            .iter()
            .map(|name| quote_literal(name))
            .collect::<Vec<_>>()
            .join(", "),
    )
}

/// Whether two texts name the same setting. PostgreSQL compares the names of settings without case.
fn is_same_setting(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// Why a setting cannot be used, or `None`: its name, or for a list setting a value that is no
/// list.
fn setting_problem(setting: &DatabaseSetting) -> Option<String> {
    let DatabaseSetting { name, value } = setting;
    if name.is_empty() {
        return Some("A setting needs a name.".to_owned());
    }
    let problem = if !is_setting_name(name) {
        "Use letters, digits, underscores and dots, starting with a letter or underscore."
    } else if is_list_setting(name) && list_names(value).is_none() {
        "Separate names with commas. Put a name with spaces or commas in double quotes."
    } else {
        return None;
    };
    Some(format!("Setting \"{name}\": {problem}"))
}

/// Every problem with a list of settings, one text each, in the order of the list. A setting that is
/// listed twice is a problem too, because only one value can apply.
pub(crate) fn settings_problems(settings: &[DatabaseSetting]) -> Vec<String> {
    let mut problems = Vec::new();
    for (index, setting) in settings.iter().enumerate() {
        let earlier = settings[..index]
            .iter()
            .filter(|earlier| is_same_setting(&earlier.name, &setting.name))
            .count();
        if let Some(problem) = setting_problem(setting) {
            if !problems.contains(&problem) {
                problems.push(problem);
            }
        } else if earlier == 1 {
            problems.push(format!("Setting \"{}\": It is listed twice.", setting.name));
        }
    }
    problems
}

/// One `COMMENT ON <target> IS ...` statement. `None` removes the comment. A text is written as it
/// is given.
pub(crate) fn comment_sql(target: &str, comment: Option<&str>) -> String {
    let value = comment.map_or_else(|| "NULL".to_owned(), quote_literal);
    format!("COMMENT ON {target} IS {value}")
}

/// `SET` for new or changed settings, `RESET` for removed ones. `head` is the start of each
/// statement, such as `ALTER DATABASE "shop"` or `ALTER ROLE "app"`.
///
/// # Errors
/// [`AdminError::Refused`] for the first problem that [`settings_problems`] reports.
pub(crate) fn settings_sql(
    head: &str,
    before: &[DatabaseSetting],
    after: &[DatabaseSetting],
) -> Result<Vec<String>, AdminError> {
    if let Some(problem) = settings_problems(after).into_iter().next() {
        return Err(AdminError::Refused(problem));
    }
    let find = |settings: &[DatabaseSetting], name: &str| {
        settings
            .iter()
            .find(|setting| is_same_setting(&setting.name, name))
            .map(|setting| setting.value.clone())
    };
    let mut statements = Vec::new();
    for DatabaseSetting { name, value } in after {
        if find(before, name).as_ref() != Some(value) {
            let value =
                setting_value_sql(name, value).expect("the value was checked by settings_problems");
            statements.push(format!("{head} SET {name} = {value}"));
        }
    }
    for DatabaseSetting { name, .. } in before {
        if find(after, name).is_none() {
            statements.push(format!("{head} RESET {name}"));
        }
    }
    Ok(statements)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct ListCase {
        name: String,
        value: String,
        sql: Option<String>,
    }

    fn setting(name: &str, value: &str) -> DatabaseSetting {
        DatabaseSetting {
            name: name.to_owned(),
            value: value.to_owned(),
        }
    }

    #[test]
    fn name_problem_counts_utf8_bytes_and_compares_the_exact_text() {
        assert_eq!(name_problem("", &[]), Some("The name is required."));
        assert_eq!(name_problem(&"x".repeat(63), &[]), None);
        assert_eq!(
            name_problem(&"x".repeat(64), &[]),
            Some("The name can have at most 63 bytes.")
        );
        assert_eq!(
            name_problem(&"é".repeat(32), &[]),
            Some("The name can have at most 63 bytes.")
        );
        assert_eq!(
            name_problem("shop", &["shop".to_owned()]),
            Some("The name is already used.")
        );
        // A name with a space is another name, and a space alone is a name.
        assert_eq!(name_problem("shop ", &["shop".to_owned()]), None);
        assert_eq!(name_problem(" ", &[]), None);
        assert_eq!(name_problem("shop", &[]), None);
    }

    #[test]
    fn a_setting_name_is_an_identifier_with_or_without_dots() {
        for name in ["work_mem", "app.tenant_id", "_x1"] {
            assert_eq!(setting_problem(&setting(name, "1")), None, "{name}");
        }
        for name in [" app.tenant_id ", "1abc", "a-b", "a; DROP"] {
            assert_eq!(
                setting_problem(&setting(name, "1")),
                Some(format!(
                    "Setting \"{name}\": Use letters, digits, underscores and dots, starting with a letter or underscore."
                ))
            );
        }
        assert_eq!(
            setting_problem(&setting("", "1")).as_deref(),
            Some("A setting needs a name.")
        );
    }

    #[test]
    fn a_connection_limit_is_zero_or_more_or_not_set() {
        assert_eq!(connection_limit_problem(None), None);
        assert_eq!(connection_limit_problem(Some(0)), None);
        assert!(connection_limit_problem(Some(-1)).is_some());
    }

    #[test]
    fn comment_sql_quotes_the_text_as_it_is_and_an_empty_one_removes_it() {
        assert_eq!(
            comment_sql("DATABASE \"shop\"", Some("  it's  ")),
            "COMMENT ON DATABASE \"shop\" IS '  it''s  '"
        );
        assert_eq!(
            comment_sql("ROLE \"ann\"", None),
            "COMMENT ON ROLE \"ann\" IS NULL"
        );
    }

    #[test]
    fn settings_set_reset_and_skip_unchanged_values() {
        let before = [setting("work_mem", "4MB"), setting("search_path", "app")];
        let after = [setting("work_mem", "8MB"), setting("search_path", "app")];
        let statements = settings_sql("ALTER DATABASE \"shop\"", &before, &after).expect("sql");
        assert_eq!(statements, ["ALTER DATABASE \"shop\" SET work_mem = '8MB'"]);
        let statements = settings_sql("ALTER ROLE \"ann\"", &before, &[]).expect("sql");
        assert_eq!(
            statements,
            [
                "ALTER ROLE \"ann\" RESET work_mem",
                "ALTER ROLE \"ann\" RESET search_path"
            ]
        );
    }

    #[test]
    fn the_name_of_a_setting_is_compared_without_case() {
        let before = [setting("work_mem", "4MB"), setting("DateStyle", "ISO, DMY")];
        let after = [setting("Work_Mem", "8MB"), setting("datestyle", "ISO, DMY")];
        let statements = settings_sql("ALTER DATABASE \"shop\"", &before, &after).expect("sql");
        assert_eq!(statements, ["ALTER DATABASE \"shop\" SET Work_Mem = '8MB'"]);
    }

    #[test]
    fn every_problem_of_a_list_of_settings_is_reported_once() {
        let settings = [
            setting("work_mem", "4MB"),
            setting("", "x"),
            setting("WORK_MEM", "8MB"),
            setting("search_path", "a b"),
            setting("work_mem", "4MB"),
        ];
        assert_eq!(
            settings_problems(&settings),
            [
                "A setting needs a name.",
                "Setting \"WORK_MEM\": It is listed twice.",
                "Setting \"search_path\": Separate names with commas. Put a name with spaces or commas in double quotes.",
            ]
        );
        let error = settings_sql("ALTER ROLE \"ann\"", &[], &settings).expect_err("refused");
        assert_eq!(error.to_string(), "A setting needs a name.");
    }

    #[test]
    fn a_list_setting_gets_one_literal_per_name() {
        let statements = settings_sql(
            "ALTER DATABASE \"shop\"",
            &[],
            &[setting("search_path", "app, public")],
        )
        .expect("sql");
        assert_eq!(
            statements,
            ["ALTER DATABASE \"shop\" SET search_path = 'app', 'public'"]
        );
        let statements = settings_sql(
            "ALTER DATABASE \"shop\"",
            &[],
            &[setting("DateStyle", "ISO, DMY")],
        )
        .expect("sql");
        assert_eq!(
            statements,
            ["ALTER DATABASE \"shop\" SET DateStyle = 'ISO, DMY'"]
        );
    }

    #[test]
    fn a_list_setting_that_is_no_list_is_refused_with_its_name() {
        let error = settings_sql(
            "ALTER DATABASE \"shop\"",
            &[],
            &[setting("search_path", "a b")],
        )
        .expect_err("refused");
        assert_eq!(
            error.to_string(),
            "Setting \"search_path\": Separate names with commas. Put a name with spaces or commas in double quotes."
        );
    }

    #[test]
    fn a_list_is_split_as_postgresql_splits_it() {
        let cases: Vec<ListCase> =
            serde_json::from_str(include_str!("../../tests/fixtures/list-settings.json"))
                .expect("the fixture is valid JSON");
        assert!(cases.len() > 10);
        for case in cases {
            assert_eq!(
                setting_value_sql(&case.name, &case.value),
                case.sql,
                "{} = {:?}",
                case.name,
                case.value
            );
        }
    }

    #[test]
    fn list_names_splits_like_postgresql() {
        assert_eq!(list_names(""), Some(vec![]));
        assert_eq!(list_names("   "), Some(vec![]));
        assert_eq!(list_names("\"a\"\"b\""), Some(vec!["a\"b".to_owned()]));
        assert_eq!(list_names("a\\b"), Some(vec!["a\\b".to_owned()]));
        assert_eq!(list_names("a b"), None);
    }
}
