//! SQL editor execution: scripts, statements, offsets, errors and cancellation.
//!
//! Port of `src/server/execute.server.ts` (`executeSql`, `readOnlyViolation`)
//! and the statement helpers it uses from `src/lib/sql.ts`
//! (`splitStatements`, `firstKeyword`). Result rows are read with
//! [`crate::rows`] through `sqlx::raw_sql`, so values keep the exact text
//! PostgreSQL printed (see `docs/rust-spikes.md`, "Review decision").
//!
//! Dynamic result sets go through the simple protocol, which cannot take bind
//! parameters. The SQL editor has always sent user text and bound no values;
//! its statements are therefore executed verbatim with
//! [`sqlx::AssertSqlSafe`]. Values built by pow/view itself are always encoded
//! with [`crate::literal`], never formatted into SQL.
//!
//! # Known gaps of sqlx 0.9.1
//!
//! - PostgreSQL notices are decoded by the driver only to be logged through
//!   `tracing` (target `sqlx::postgres::notice`). There is no per-connection
//!   callback, so [`ExecuteResult::notices`] stays empty. This is reported,
//!   not hidden: implementing it needs a driver change or a tracing hook that
//!   cannot be scoped to one execution.
//! - The driver keeps only the affected-row count of a command tag, not the
//!   tag text. [`StatementResult::command`] therefore comes from the leading
//!   keyword, exactly the reference's own fallback, and a command whose tag
//!   differs from its leading keyword (for example `CREATE TABLE AS`, whose
//!   tag is `SELECT n`) shows that keyword instead. [`StatementResult::row_count`]
//!   uses the tag rule for the commands that carry a count.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Instant;

use serde::Serialize;
use sqlx::{Connection as _, PgPool, raw_sql};

use crate::cursor;
use crate::pg_error::{PgErrorInfo, is_pg_error, pg_error_info, sqlstate};
use crate::pg_types::{ValueKind, builtin_type, kind_from_pg_type};
use crate::rows::{Cell, RowColumn, RowsError};
use crate::text::{is_javascript_space, javascript_length};

/// One statement of a submitted script, with the reference's offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementRange {
    /// Statement text, without its semicolon and trailing whitespace.
    pub text: String,
    /// 0-based start offset in the script, in JavaScript string units (UTF-16).
    pub from: usize,
    /// 0-based end offset in the script, in JavaScript string units (UTF-16).
    pub to: usize,
}

/// One result column, with its type name and grid kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultField {
    /// Column name.
    pub name: String,
    /// PostgreSQL type OID.
    pub type_oid: u32,
    /// Short built-in name, or the `pg_type` name.
    pub type_name: String,
    /// Kind used by the grid.
    pub kind: ValueKind,
}

/// A notice shown in the editor's Messages tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Notice {
    /// `NOTICE`, `WARNING`, `INFO`, ...
    pub severity: String,
    /// The message text.
    pub message: String,
}

/// One successfully executed statement.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatementResult {
    /// The statement text, shortened to 4000 string units plus an ellipsis.
    pub statement: String,
    /// 0-based start offset in the script.
    pub from: usize,
    /// 0-based end offset in the script.
    pub to: usize,
    /// Command tag name, when known.
    pub command: Option<String>,
    /// Rows affected or returned; `null` when the command tag carries no count.
    pub row_count: Option<i64>,
    /// Result columns.
    pub fields: Vec<ResultField>,
    /// Result rows.
    pub rows: Vec<Vec<Cell>>,
    /// Whether more rows existed than `maxRows`.
    pub truncated: bool,
    /// Time spent on this statement, rounded to milliseconds.
    pub duration_ms: u64,
}

/// A failed statement, placed in the script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteError {
    /// PostgreSQL or driver error fields.
    #[serde(flatten)]
    pub info: PgErrorInfo,
    /// Absolute 0-based offset in the script, when PostgreSQL reported one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<usize>,
    /// Index of the failing statement, or -1 when it failed outside the loop.
    pub statement_index: i32,
    /// Start offset of the statement.
    pub from: usize,
    /// End offset of the statement.
    pub to: usize,
}

/// The result of one script run, shaped like `ExecuteResult`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteResult {
    /// Results of the statements that completed.
    pub results: Vec<StatementResult>,
    /// The first failure, if any.
    pub error: Option<ExecuteError>,
    /// Notices captured from PostgreSQL; always empty with sqlx 0.9.1 (see module docs).
    pub notices: Vec<Notice>,
    /// Total run time, rounded to milliseconds.
    pub duration_ms: u64,
    /// Whether an open transaction was rolled back after the script.
    pub rolled_back: bool,
    /// Whether the run ended because this execution was cancelled.
    pub cancelled: bool,
}

/// A cancellation request for one execution.
///
/// The RPC layer creates one token per run, gives a clone to the task that runs
/// [`execute_sql`], and calls [`CancelToken::cancel`] before sending
/// `pg_cancel_backend` to [`CancelToken::backend_pid`]. The flag matters
/// because SQLSTATE 57014 is also the statement-timeout error; only a run whose
/// own token was set reports `cancelled`.
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    state: Arc<CancelState>,
}

#[derive(Debug, Default)]
struct CancelState {
    cancelled: AtomicBool,
    backend_pid: AtomicI32,
}

impl CancelToken {
    /// A token for a run that has not started.
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the run as cancelled. Call this before cancelling the backend.
    pub fn cancel(&self) {
        self.state.cancelled.store(true, Ordering::SeqCst);
    }

    /// Whether [`CancelToken::cancel`] was called.
    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::SeqCst)
    }

    /// The PostgreSQL backend pid, once the run has checked out its connection.
    pub fn backend_pid(&self) -> Option<i32> {
        let pid = self.state.backend_pid.load(Ordering::SeqCst);
        (pid != 0).then_some(pid)
    }

    fn set_backend_pid(&self, pid: i32) {
        self.state.backend_pid.store(pid, Ordering::SeqCst);
    }
}

/// An error from a statement or from reading its rows.
#[derive(Debug)]
pub enum QueryError {
    /// The driver rejected the statement or the connection failed.
    Sql(sqlx::Error),
    /// A row could not be read losslessly.
    Rows(RowsError),
    /// A fetch batch size was not positive.
    InvalidBatchSize(i64),
    /// Random bytes for a cursor name could not be generated.
    Random(getrandom::Error),
}

impl std::fmt::Display for QueryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sql(error) => error.fmt(formatter),
            Self::Rows(error) => error.fmt(formatter),
            Self::InvalidBatchSize(size) => {
                write!(
                    formatter,
                    "batchSize must be a positive integer, got {size}"
                )
            }
            Self::Random(error) => write!(formatter, "could not generate a cursor name: {error}"),
        }
    }
}

impl std::error::Error for QueryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sql(error) => Some(error),
            Self::Rows(error) => Some(error),
            Self::InvalidBatchSize(_) => None,
            Self::Random(error) => Some(error),
        }
    }
}

impl From<sqlx::Error> for QueryError {
    fn from(error: sqlx::Error) -> Self {
        Self::Sql(error)
    }
}

impl From<RowsError> for QueryError {
    fn from(error: RowsError) -> Self {
        Self::Rows(error)
    }
}

impl QueryError {
    /// Error fields in the API shape.
    pub(crate) fn info(&self) -> PgErrorInfo {
        match self {
            Self::Sql(error) => pg_error_info(error),
            Self::Rows(error) => PgErrorInfo {
                message: error.to_string(),
                ..PgErrorInfo::default()
            },
            Self::InvalidBatchSize(size) => PgErrorInfo {
                message: format!("batchSize must be a positive integer, got {size}"),
                ..PgErrorInfo::default()
            },
            Self::Random(error) => PgErrorInfo {
                message: format!("could not generate a cursor name: {error}"),
                ..PgErrorInfo::default()
            },
        }
    }

    /// Whether PostgreSQL reported this error (as opposed to a driver or read error).
    pub(crate) fn is_pg(&self) -> bool {
        match self {
            Self::Sql(error) => is_pg_error(error),
            Self::Rows(_) | Self::InvalidBatchSize(_) | Self::Random(_) => false,
        }
    }
}

fn is_ascii_word(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_'
}

fn is_word_or_dollar(character: char) -> bool {
    is_ascii_word(character) || character == '$'
}

/// JavaScript's `\b` for a position at `index` in `characters`.
fn is_word_boundary(characters: &[char], index: usize) -> bool {
    let before = index.checked_sub(1).map(|i| characters[i]);
    let after = characters.get(index).copied();
    let before_word = before.is_some_and(is_ascii_word);
    let after_word = after.is_some_and(is_ascii_word);
    before_word != after_word
}

/// The index where the `--` comment starting at `start` ends.
fn line_comment_end(characters: &[char], start: usize) -> usize {
    let mut index = start;
    while index < characters.len() && characters[index] != '\n' && characters[index] != '\r' {
        index += 1;
    }
    index
}

const DOLLAR_TAG_MAX_UNITS: usize = 64;

/// Matches the dollar-quote tag at `start` (which must be `$`), limited to
/// `max_units` JavaScript string units like the reference's regex slice.
fn dollar_tag_at(characters: &[char], start: usize, max_units: usize) -> Option<(String, usize)> {
    let mut units = 1; // the opening `$`
    let end;
    if characters.get(start + 1) == Some(&'$') {
        end = start + 2;
        units += 1;
    } else {
        let first = *characters.get(start + 1)?;
        if !(first.is_ascii_alphabetic() || first == '_' || first >= '\u{80}') {
            return None;
        }
        units += first.len_utf16();
        let mut index = start + 2;
        while let Some(&character) = characters.get(index) {
            if is_ascii_word(character) || character >= '\u{80}' {
                units += character.len_utf16();
                if units > max_units {
                    return None;
                }
                index += 1;
            } else {
                break;
            }
        }
        if characters.get(index) != Some(&'$') {
            return None;
        }
        units += 1;
        end = index + 1;
    }
    if units > max_units {
        return None;
    }
    let tag = characters[start..end].iter().collect::<String>();
    Some((tag, end - start))
}

fn find_characters(characters: &[char], start: usize, needle: &[char]) -> Option<usize> {
    if needle.is_empty() || needle.len() > characters.len().saturating_sub(start) {
        return None;
    }
    (start..=characters.len() - needle.len())
        .find(|&index| characters[index..index + needle.len()] == *needle)
}

/// Case-insensitive ASCII search, like the reference's `/i` regexes.
fn find_ascii_case_insensitive(
    characters: &[char],
    start: usize,
    needle: &[char],
) -> Option<usize> {
    if needle.is_empty() || needle.len() > characters.len().saturating_sub(start) {
        return None;
    }
    (start..=characters.len() - needle.len()).find(|&index| {
        characters[index..index + needle.len()]
            .iter()
            .zip(needle)
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
    })
}

/// Index of the first character after leading whitespace, comments and `(`.
fn strip_leading(characters: &[char]) -> usize {
    let mut index = 0;
    loop {
        let before = index;
        while index < characters.len() && is_javascript_space(characters[index]) {
            index += 1;
        }
        if characters.get(index) == Some(&'-') && characters.get(index + 1) == Some(&'-') {
            index = line_comment_end(characters, index);
        }
        if characters.get(index) == Some(&'/') && characters.get(index + 1) == Some(&'*') {
            let mut cursor = index + 2;
            let mut closed = None;
            while cursor + 1 < characters.len() {
                if characters[cursor] == '*' && characters[cursor + 1] == '/' {
                    closed = Some(cursor + 2);
                    break;
                }
                cursor += 1;
            }
            if let Some(after) = closed {
                index = after;
            }
        }
        if characters.get(index) == Some(&'(') {
            index += 1;
        }
        if index == before {
            return index;
        }
    }
}

/// The first word of a statement, lower case, skipping whitespace, comments and
/// opening parentheses. `null` when there is no word.
pub fn first_keyword(sql: &str) -> Option<String> {
    let characters: Vec<char> = sql.chars().collect();
    let start = strip_leading(&characters);
    let mut end = start;
    while end < characters.len() && characters[end].is_ascii_alphabetic() {
        end += 1;
    }
    (end > start).then(|| {
        characters[start..end]
            .iter()
            .collect::<String>()
            .to_ascii_lowercase()
    })
}

/// The text after leading whitespace, comments and parentheses.
fn without_leading_comments(sql: &str) -> String {
    let characters: Vec<char> = sql.chars().collect();
    let start = strip_leading(&characters);
    characters[start..].iter().collect()
}

struct ScriptText<'a> {
    characters: &'a [char],
    sql: &'a str,
    byte_offsets: &'a [usize],
    utf16_offsets: &'a [usize],
}

/// Splits a script into statements, like `splitStatements`.
///
/// Understands single and double quotes, `E''` escapes, dollar quoting, line
/// comments and nested block comments. Comment-only statements are dropped.
/// Offsets count JavaScript string units (UTF-16), like the reference.
pub fn split_statements(sql: &str) -> Vec<StatementRange> {
    let characters: Vec<char> = sql.chars().collect();
    let mut byte_offsets = Vec::with_capacity(characters.len() + 1);
    let mut utf16_offsets = Vec::with_capacity(characters.len() + 1);
    let mut bytes = 0;
    let mut units = 0;
    for character in &characters {
        byte_offsets.push(bytes);
        utf16_offsets.push(units);
        bytes += character.len_utf8();
        units += character.len_utf16();
    }
    byte_offsets.push(bytes);
    utf16_offsets.push(units);

    let mut statements = Vec::new();
    let mut has_code = false;
    let mut code_start = 0;
    let mut index = 0;
    let length = characters.len();
    let text = ScriptText {
        characters: &characters,
        sql,
        byte_offsets: &byte_offsets,
        utf16_offsets: &utf16_offsets,
    };

    fn push_statement(
        text: &ScriptText<'_>,
        statements: &mut Vec<StatementRange>,
        end: usize,
        has_code: &mut bool,
        code_start: &mut usize,
    ) {
        if *has_code && *code_start < end.max(*code_start) {
            let mut to = end;
            while to > *code_start && is_javascript_space(text.characters[to - 1]) {
                to -= 1;
            }
            if to > *code_start {
                statements.push(StatementRange {
                    text: text.sql[text.byte_offsets[*code_start]..text.byte_offsets[to]]
                        .to_owned(),
                    from: text.utf16_offsets[*code_start],
                    to: text.utf16_offsets[to],
                });
            }
        }
        *has_code = false;
        *code_start = 0;
    }

    while index < length {
        let character = characters[index];
        let next = characters.get(index + 1).copied();

        if character == '-' && next == Some('-') {
            index = line_comment_end(&characters, index);
            continue;
        }
        if character == '/' && next == Some('*') {
            let mut depth = 1;
            index += 2;
            while index < length && depth > 0 {
                if characters[index] == '/' && characters.get(index + 1) == Some(&'*') {
                    depth += 1;
                    index += 2;
                } else if characters[index] == '*' && characters.get(index + 1) == Some(&'/') {
                    depth -= 1;
                    index += 2;
                } else {
                    index += 1;
                }
            }
            continue;
        }
        if character == ';' {
            push_statement(
                &text,
                &mut statements,
                index,
                &mut has_code,
                &mut code_start,
            );
            index += 1;
            continue;
        }
        if is_javascript_space(character) {
            index += 1;
            continue;
        }
        if !has_code {
            has_code = true;
            code_start = index;
        }

        if character == '\'' {
            let escape = index > 0
                && matches!(characters[index - 1], 'e' | 'E')
                && !characters
                    .get(index.wrapping_sub(2))
                    .is_some_and(|character| is_word_or_dollar(*character));
            index += 1;
            while index < length {
                if escape && characters[index] == '\\' {
                    index += 2;
                    continue;
                }
                if characters[index] == '\'' {
                    if characters.get(index + 1) == Some(&'\'') {
                        index += 2;
                        continue;
                    }
                    index += 1;
                    break;
                }
                index += 1;
            }
            continue;
        }
        if character == '"' {
            index += 1;
            while index < length {
                if characters[index] == '"' {
                    if characters.get(index + 1) == Some(&'"') {
                        index += 2;
                        continue;
                    }
                    index += 1;
                    break;
                }
                index += 1;
            }
            continue;
        }
        if character == '$'
            && !characters
                .get(index.wrapping_sub(1))
                .is_some_and(|character| is_word_or_dollar(*character))
            && let Some((tag, tag_length)) = dollar_tag_at(&characters, index, DOLLAR_TAG_MAX_UNITS)
        {
            let tag_characters: Vec<char> = tag.chars().collect();
            index = find_characters(&characters, index + tag_length, &tag_characters)
                .map_or(length, |close| close + tag_length);
            continue;
        }
        index += 1;
    }
    push_statement(
        &text,
        &mut statements,
        length,
        &mut has_code,
        &mut code_start,
    );
    statements
}

/// The statement text shortened like the reference: 4000 JavaScript string
/// units plus `…`.
fn shortened_statement(text: &str) -> String {
    if javascript_length(text) <= 4000 {
        return text.to_owned();
    }
    let mut shortened = String::new();
    let mut units = 0;
    for character in text.chars() {
        let next = units + character.len_utf16();
        if next > 4000 {
            break;
        }
        shortened.push(character);
        units = next;
    }
    shortened.push('…');
    shortened
}

fn words_of(sql: &str) -> Vec<String> {
    let characters: Vec<char> = sql.chars().collect();
    let (tokens, _) = lex(&characters);
    tokens
        .into_iter()
        .filter(|token| token.kind == TokenKind::Word)
        .map(|token| token.text)
        .collect()
}

fn is_prepare_transaction(sql: &str) -> bool {
    let words = words_of(sql);
    matches!(words.as_slice(), [prepare, transaction, ..] if prepare == "prepare" && transaction == "transaction")
}

fn is_rollback_to_savepoint(sql: &str) -> bool {
    let words = words_of(sql);
    match words.as_slice() {
        [rollback, to, ..] if rollback == "rollback" && to == "to" => true,
        [rollback, work, to, ..]
            if rollback == "rollback"
                && (work == "work" || work == "transaction")
                && to == "to" =>
        {
            true
        }
        _ => false,
    }
}

fn ends_with_chain(sql: &str) -> bool {
    let words = words_of(sql);
    match words.as_slice() {
        [.., and, chain] => and == "and" && chain == "chain",
        _ => false,
    }
}

/// The transaction-changing words of `TRANSACTION_WORDS` in `execute.server.ts`.
const TRANSACTION_WORDS: [&str; 8] = [
    "begin",
    "start",
    "commit",
    "end",
    "rollback",
    "abort",
    "savepoint",
    "release",
];

fn match_keyword(characters: &[char], start: usize, keyword: &str) -> Option<usize> {
    let keyword_characters: Vec<char> = keyword.chars().collect();
    let end = start + keyword_characters.len();
    if end > characters.len() {
        return None;
    }
    characters[start..end]
        .iter()
        .zip(&keyword_characters)
        .all(|(left, right)| left.eq_ignore_ascii_case(right))
        .then_some(end)
}

fn skip_required_spaces(characters: &[char], start: usize) -> Option<usize> {
    let mut index = start;
    while index < characters.len() && is_javascript_space(characters[index]) {
        index += 1;
    }
    (index > start).then_some(index)
}

fn keyword_boundary(characters: &[char], end: usize) -> bool {
    is_word_boundary(characters, end)
}

fn matches_prepare_transaction(text: &str) -> bool {
    let characters: Vec<char> = text.chars().collect();
    let Some(after_prepare) = match_keyword(&characters, 0, "prepare") else {
        return false;
    };
    if !keyword_boundary(&characters, after_prepare) {
        return false;
    }
    let Some(after_spaces) = skip_required_spaces(&characters, after_prepare) else {
        return false;
    };
    let Some(after_transaction) = match_keyword(&characters, after_spaces, "transaction") else {
        return false;
    };
    keyword_boundary(&characters, after_transaction)
}

fn matches_set_transaction(text: &str) -> bool {
    let characters: Vec<char> = text.chars().collect();
    let Some(after_set) = match_keyword(&characters, 0, "set") else {
        return false;
    };
    if !keyword_boundary(&characters, after_set) {
        return false;
    }
    let Some(after_spaces) = skip_required_spaces(&characters, after_set) else {
        return false;
    };

    // set [local|session] transaction
    let transaction_start = if let Some(after_mode) =
        match_keyword(&characters, after_spaces, "local")
            .or_else(|| match_keyword(&characters, after_spaces, "session"))
    {
        if !keyword_boundary(&characters, after_mode) {
            None
        } else {
            skip_required_spaces(&characters, after_mode)
        }
    } else {
        Some(after_spaces)
    };
    if let Some(start) = transaction_start
        && let Some(end) = match_keyword(&characters, start, "transaction")
        && keyword_boundary(&characters, end)
    {
        return true;
    }

    // set session characteristics
    let Some(after_session) = match_keyword(&characters, after_spaces, "session") else {
        return false;
    };
    if !keyword_boundary(&characters, after_session) {
        return false;
    }
    let Some(after_session_spaces) = skip_required_spaces(&characters, after_session) else {
        return false;
    };
    let Some(after_characteristics) =
        match_keyword(&characters, after_session_spaces, "characteristics")
    else {
        return false;
    };
    keyword_boundary(&characters, after_characteristics)
}

/// Whether a statement changes transaction state, like `isTransactionStatement`.
pub fn is_transaction_statement(sql: &str) -> bool {
    let Some(keyword) = first_keyword(sql) else {
        return false;
    };
    if TRANSACTION_WORDS.contains(&keyword.as_str()) {
        return true;
    }
    let stripped = without_leading_comments(sql);
    match keyword.as_str() {
        "prepare" => matches_prepare_transaction(&stripped),
        "set" => matches_set_transaction(&stripped),
        _ => false,
    }
}

/// Index of the first statement that changes transaction state, or `None`.
///
/// A read-only run wraps its statements in its own transaction, so the script
/// must not end or replace it.
pub fn read_only_violation(statements: &[StatementRange]) -> Option<usize> {
    statements
        .iter()
        .position(|statement| is_transaction_statement(&statement.text))
}

/// Whether a statement is `COPY ... FROM STDIN` or `COPY ... TO STDOUT`, which
/// needs the copy sub-protocol this editor does not speak.
fn copy_needs_protocol(sql: &str) -> bool {
    let characters: Vec<char> = sql.chars().collect();
    let mut index = 0;
    while index < characters.len() && is_javascript_space(characters[index]) {
        index += 1;
    }
    let Some(after_copy) = match_keyword(&characters, index, "copy") else {
        return false;
    };
    if !keyword_boundary(&characters, after_copy) {
        return false;
    }
    for word in ["stdin", "stdout"] {
        let needle: Vec<char> = word.chars().collect();
        let mut search = after_copy;
        while let Some(found) = find_ascii_case_insensitive(&characters, search, &needle) {
            if is_word_boundary(&characters, found)
                && is_word_boundary(&characters, found + needle.len())
            {
                return true;
            }
            search = found + 1;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Statement classification (port of src/lib/sql-safety.ts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Word,
    Open,
    Close,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    text: String,
    depth: i32,
    start: usize,
}

const READ_ONLY_COMMANDS: [&str; 14] = [
    "show", "values", "table", "fetch", "begin", "start", "commit", "rollback", "set", "reset",
    "discard", "declare", "close", "listen",
];

const EXPLAIN_OPTIONS: [&str; 21] = [
    "analyze",
    "analyse",
    "verbose",
    "costs",
    "buffers",
    "timing",
    "summary",
    "settings",
    "wal",
    "serialize",
    "memory",
    "generic_plan",
    "format",
    "text",
    "json",
    "xml",
    "yaml",
    "on",
    "off",
    "true",
    "false",
];

const NOT_A_WRITE_BEFORE: [&str; 4] = ["do", "for", "key", "on"];

const MAX_NESTING: i32 = 4;

fn lex(sql: &[char]) -> (Vec<Token>, bool) {
    let mut tokens = Vec::new();
    let mut depth = 0_i32;
    let mut ok = true;
    let mut index = 0;
    let length = sql.len();
    while index < length {
        let character = sql[index];
        let next = sql.get(index + 1).copied();

        if character == '-' && next == Some('-') {
            index = line_comment_end(sql, index);
            continue;
        }
        if character == '/' && next == Some('*') {
            let mut level = 1;
            index += 2;
            while index < length && level > 0 {
                if sql[index] == '/' && sql.get(index + 1) == Some(&'*') {
                    level += 1;
                    index += 2;
                } else if sql[index] == '*' && sql.get(index + 1) == Some(&'/') {
                    level -= 1;
                    index += 2;
                } else {
                    index += 1;
                }
            }
            if level > 0 {
                ok = false;
            }
            continue;
        }
        if is_javascript_space(character) {
            index += 1;
            continue;
        }
        if character == '\'' {
            let escape = index > 0
                && matches!(sql[index - 1], 'e' | 'E')
                && !sql
                    .get(index.wrapping_sub(2))
                    .is_some_and(|character| is_word_or_dollar(*character));
            index += 1;
            let mut closed = false;
            while index < length {
                if escape && sql[index] == '\\' {
                    index += 2;
                    continue;
                }
                if sql[index] == '\'' {
                    if sql.get(index + 1) == Some(&'\'') {
                        index += 2;
                        continue;
                    }
                    index += 1;
                    closed = true;
                    break;
                }
                index += 1;
            }
            if !closed {
                ok = false;
            }
            continue;
        }
        if character == '"' {
            index += 1;
            let mut closed = false;
            while index < length {
                if sql[index] == '"' {
                    if sql.get(index + 1) == Some(&'"') {
                        index += 2;
                        continue;
                    }
                    index += 1;
                    closed = true;
                    break;
                }
                index += 1;
            }
            if !closed {
                ok = false;
            }
            continue;
        }
        if character == '$'
            && !sql
                .get(index.wrapping_sub(1))
                .is_some_and(|character| is_word_or_dollar(*character))
            && let Some((tag, tag_length)) = dollar_tag_at(sql, index, 128)
        {
            let tag_characters: Vec<char> = tag.chars().collect();
            match find_characters(sql, index + tag_length, &tag_characters) {
                Some(close) => index = close + tag_length,
                None => {
                    ok = false;
                    index = length;
                }
            }
            continue;
        }
        if character == '(' {
            tokens.push(Token {
                kind: TokenKind::Open,
                text: "(".to_owned(),
                depth,
                start: index,
            });
            depth += 1;
            index += 1;
            continue;
        }
        if character == ')' {
            depth = (depth - 1).max(0);
            tokens.push(Token {
                kind: TokenKind::Close,
                text: ")".to_owned(),
                depth,
                start: index,
            });
            index += 1;
            continue;
        }
        if character.is_ascii_alphabetic() || character == '_' || character >= '\u{80}' {
            let mut end = index + 1;
            while end < length
                && (is_ascii_word(sql[end]) || sql[end] == '$' || sql[end] >= '\u{80}')
            {
                end += 1;
            }
            let text: String = sql[index..end].iter().collect();
            tokens.push(Token {
                kind: TokenKind::Word,
                text: text.to_lowercase(),
                depth,
                start: index,
            });
            index = end;
            continue;
        }
        index += 1;
    }
    (tokens, ok)
}

fn has_word(tokens: &[Token], word: &str) -> bool {
    tokens
        .iter()
        .any(|token| token.kind == TokenKind::Word && token.text == word)
}

fn writes_without_where(tokens: &[Token]) -> bool {
    for (index, token) in tokens.iter().enumerate() {
        if token.kind != TokenKind::Word || !matches!(token.text.as_str(), "delete" | "update") {
            continue;
        }
        if index > 0
            && tokens[index - 1].kind == TokenKind::Word
            && NOT_A_WRITE_BEFORE.contains(&tokens[index - 1].text.as_str())
        {
            continue;
        }
        let mut has_where = false;
        for candidate in &tokens[index + 1..] {
            if candidate.depth < token.depth {
                break;
            }
            if candidate.kind == TokenKind::Word
                && candidate.depth == token.depth
                && candidate.text == "where"
            {
                has_where = true;
                break;
            }
        }
        if !has_where {
            return true;
        }
    }
    false
}

/// Whether `word` occurs in `text` as a whole word, case-insensitively.
fn contains_word(text: &str, word: &str) -> bool {
    let characters: Vec<char> = text.chars().collect();
    let needle: Vec<char> = word.chars().collect();
    let mut search = 0;
    while let Some(found) = find_ascii_case_insensitive(&characters, search, &needle) {
        if is_word_boundary(&characters, found)
            && is_word_boundary(&characters, found + needle.len())
        {
            return true;
        }
        search = found + 1;
    }
    false
}

/// What the reference's `classifySql` reports about a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlSafety {
    /// At least one statement may change data or structure.
    pub changes: bool,
    /// At least one statement drops, truncates, or deletes/updates every row.
    pub destructive: bool,
    /// Leading command of each statement, upper case (`UNKNOWN` when unclear).
    pub commands: Vec<String>,
}

fn unknown_safety() -> SqlSafety {
    SqlSafety {
        changes: true,
        destructive: false,
        commands: vec!["UNKNOWN".to_owned()],
    }
}

fn change_safety(command: String, destructive: bool) -> SqlSafety {
    SqlSafety {
        changes: true,
        destructive,
        commands: vec![command],
    }
}

fn read_only_safety(command: String) -> SqlSafety {
    SqlSafety {
        changes: false,
        destructive: false,
        commands: vec![command],
    }
}

fn classify_statement(text: &str, nesting: i32) -> SqlSafety {
    if nesting > MAX_NESTING {
        return unknown_safety();
    }
    let characters: Vec<char> = text.chars().collect();
    let (tokens, ok) = lex(&characters);
    if !ok {
        return unknown_safety();
    }

    let mut head_index = 0;
    while tokens
        .get(head_index)
        .is_some_and(|token| token.kind == TokenKind::Open)
    {
        head_index += 1;
    }
    let Some(head) = tokens.get(head_index) else {
        return unknown_safety();
    };
    if head.kind != TokenKind::Word {
        return unknown_safety();
    }
    let command = head.text.clone();
    let name = command.to_uppercase();

    if command == "with" {
        let writes = ["insert", "update", "delete", "merge"]
            .iter()
            .any(|word| has_word(&tokens, word));
        if !writes && !has_word(&tokens, "into") {
            return read_only_safety(name);
        }
        return change_safety(name, writes_without_where(&tokens));
    }

    match command.as_str() {
        "explain" => classify_explain(&characters, &tokens, head_index + 1, nesting),
        "do" => change_safety(
            name,
            contains_word(text, "drop") || contains_word(text, "truncate"),
        ),
        "drop" | "truncate" => change_safety(name, true),
        "alter" => change_safety(name, has_word(&tokens, "drop")),
        "insert" => change_safety(name, false),
        "merge" => change_safety(name, has_word(&tokens, "delete")),
        "delete" | "update" => change_safety(name, writes_without_where(&tokens)),
        "select" => {
            if has_word(&tokens, "into") {
                change_safety(name, false)
            } else {
                read_only_safety(name)
            }
        }
        _ => {
            if READ_ONLY_COMMANDS.contains(&command.as_str()) {
                read_only_safety(name)
            } else {
                change_safety(name, false)
            }
        }
    }
}

fn classify_explain(
    characters: &[char],
    tokens: &[Token],
    start: usize,
    nesting: i32,
) -> SqlSafety {
    let mut index = start;
    let mut analyze = false;
    if tokens
        .get(index)
        .is_some_and(|token| token.kind == TokenKind::Open)
    {
        let open_depth = tokens[index].depth;
        let mut cursor = index + 1;
        while cursor < tokens.len() {
            let candidate = &tokens[cursor];
            if candidate.kind == TokenKind::Word
                && matches!(candidate.text.as_str(), "analyze" | "analyse")
            {
                analyze = true;
            }
            if candidate.kind == TokenKind::Close && candidate.depth == open_depth {
                break;
            }
            cursor += 1;
        }
        index = cursor + 1;
    }
    while let Some(token) = tokens.get(index) {
        if token.kind != TokenKind::Word || !EXPLAIN_OPTIONS.contains(&token.text.as_str()) {
            break;
        }
        if matches!(token.text.as_str(), "analyze" | "analyse") {
            analyze = true;
        }
        index += 1;
    }
    if !analyze {
        return read_only_safety("EXPLAIN".to_owned());
    }

    let rest = tokens
        .get(index)
        .map(|token| characters[token.start..].iter().collect::<String>())
        .unwrap_or_default();
    if crate::text::javascript_trim(&rest).is_empty() {
        return unknown_safety();
    }
    let inner = classify_statement(&rest, nesting + 1);
    let mut commands = vec!["EXPLAIN".to_owned()];
    commands.extend(inner.commands);
    SqlSafety {
        changes: inner.changes,
        destructive: inner.destructive,
        commands,
    }
}

/// Classifies a script like `classifySql`: whether it changes data or
/// structure, whether it is destructive, and the leading commands.
pub fn classify_sql(sql: &str) -> SqlSafety {
    let characters: Vec<char> = sql.chars().collect();
    if !lex(&characters).1 {
        return unknown_safety();
    }
    let mut result = SqlSafety {
        changes: false,
        destructive: false,
        commands: Vec::new(),
    };
    for statement in split_statements(sql) {
        let safety = classify_statement(&statement.text, 0);
        result.changes |= safety.changes;
        result.destructive |= safety.destructive;
        result.commands.extend(safety.commands);
    }
    result
}

/// The leading command of a statement, for the command-tag fallback. For a
/// `WITH` script it is the main statement's command.
/// The main statement of a `WITH ...` query: the first data keyword after the
/// `with` token at its own level. When the main statement is wrapped in
/// parentheses (`WITH x AS (...) (SELECT ...)`, which is valid SQL), the code
/// descends into the wrapping pair: the pair that closes last. Each descent
/// consumes at least one parenthesis, so the loop always terminates.
/// Whether a word starts a statement that can follow `WITH`.
fn is_data_verb(word: &str) -> bool {
    matches!(
        word,
        "select" | "values" | "table" | "insert" | "update" | "delete" | "merge"
    )
}

/// The prepared-statement name of an `EXECUTE`: the identifier after the head
/// keyword, lowercased unless double-quoted (PostgreSQL's folding rules).
/// Returns `None` when there is no name (invalid SQL, which fails later).
pub(crate) fn execute_prepared_name(text: &str) -> Option<String> {
    let characters: Vec<char> = text.chars().collect();
    let (tokens, ok) = lex(&characters);
    if !ok {
        return None;
    }
    let mut index = 0;
    while tokens
        .get(index)
        .is_some_and(|token| token.kind == TokenKind::Open)
    {
        index += 1;
    }
    let head = tokens.get(index)?;
    if head.kind != TokenKind::Word || head.text != "execute" {
        return None;
    }
    let mut at = head.start + head.text.chars().count();
    while characters
        .get(at)
        .is_some_and(|character| is_javascript_space(*character))
    {
        at += 1;
    }
    if characters.get(at) == Some(&'"') {
        let mut name = String::new();
        let mut cursor = at + 1;
        loop {
            match characters.get(cursor) {
                Some('"') if characters.get(cursor + 1) == Some(&'"') => {
                    name.push('"');
                    cursor += 2;
                }
                Some('"') => return Some(name),
                Some(character) => {
                    name.push(*character);
                    cursor += 1;
                }
                None => return None,
            }
        }
    }
    tokens[index + 1..]
        .iter()
        .find(|token| token.kind == TokenKind::Word)
        .map(|token| token.text.to_lowercase())
}

/// The query inside a stored `PREPARE name [types] AS ...` command: the text
/// after the `AS` at the head level. Returns the whole text unchanged when it
/// is not shaped like one (extended-protocol prepares store the bare query).
pub(crate) fn prepared_inner_text(stored: &str) -> &str {
    let characters: Vec<char> = stored.chars().collect();
    let (tokens, ok) = lex(&characters);
    if !ok {
        return stored;
    }
    let mut index = 0;
    while tokens
        .get(index)
        .is_some_and(|token| token.kind == TokenKind::Open)
    {
        index += 1;
    }
    let Some(head) = tokens.get(index) else {
        return stored;
    };
    if head.kind != TokenKind::Word || head.text != "prepare" {
        return stored;
    }
    let inner = tokens[index + 1..].iter().find(|token| {
        token.kind == TokenKind::Word && token.depth == head.depth && token.text == "as"
    });
    let Some(as_token) = inner else {
        return stored;
    };
    let start = as_token.start + "as".len();
    match stored.char_indices().nth(start).map(|(byte, _)| byte) {
        Some(byte) => &stored[byte..],
        None => "",
    }
}

fn main_command_after_with(tokens: &[Token], index: usize) -> Option<&str> {
    let mut level = tokens.get(index)?.depth;
    let mut cursor = index + 1;
    loop {
        if let Some(main) = tokens[cursor..].iter().find_map(|token| {
            (token.kind == TokenKind::Word && token.depth == level && is_data_verb(&token.text))
                .then_some(token.text.as_str())
        }) {
            return Some(main);
        }
        let close = tokens[cursor..]
            .iter()
            .rposition(|token| token.kind == TokenKind::Close && token.depth == level)?
            + cursor;
        let mut balance = 0;
        let mut open = None;
        for (offset, token) in tokens[cursor..=close].iter().enumerate().rev() {
            match token.kind {
                TokenKind::Close if token.depth == level => balance += 1,
                TokenKind::Open if token.depth == level => {
                    balance -= 1;
                    if balance == 0 {
                        open = Some(cursor + offset);
                        break;
                    }
                }
                _ => {}
            }
        }
        cursor = open? + 1;
        level += 1;
    }
}

pub(crate) fn command_tag(text: &str) -> Option<String> {
    let characters: Vec<char> = text.chars().collect();
    let (tokens, ok) = lex(&characters);
    if !ok {
        return first_keyword(text).map(|keyword| keyword.to_uppercase());
    }
    let mut index = 0;
    while tokens
        .get(index)
        .is_some_and(|token| token.kind == TokenKind::Open)
    {
        index += 1;
    }
    let head = tokens.get(index)?;
    if head.kind != TokenKind::Word {
        return None;
    }
    if head.text == "with" {
        return main_command_after_with(&tokens, index)
            .map(str::to_uppercase)
            .or_else(|| Some("WITH".to_owned()));
    }
    Some(ddl_command_tag(&tokens, index, &head.text))
}

/// PostgreSQL command tag for a statement whose head word is known. Most tags
/// are the leading keyword, but DDL uses multi-word tags (`CREATE TABLE`),
/// aliases resolve (`END` is `COMMIT`), and `CREATE TABLE AS` reports the
/// `SELECT n` tag of its query. The tag drives the results header and the
/// frontend's schema-refresh check, so it matches `pg` exactly.
fn ddl_command_tag(tokens: &[Token], index: usize, head: &str) -> String {
    match head {
        "end" => return "COMMIT".to_owned(),
        "abort" => return "ROLLBACK".to_owned(),
        "start" => return "START TRANSACTION".to_owned(),
        "declare" => return "DECLARE CURSOR".to_owned(),
        "close" => return "CLOSE CURSOR".to_owned(),
        "lock" => return "LOCK TABLE".to_owned(),
        "truncate" => return "TRUNCATE TABLE".to_owned(),
        "security" => return "SECURITY LABEL".to_owned(),
        _ => {}
    }
    let head_depth = tokens.get(index).map_or(0, |token| token.depth);
    let rest: Vec<&str> = tokens[index + 1..]
        .iter()
        .filter(|token| token.kind == TokenKind::Word && token.depth == head_depth)
        .map(|token| token.text.as_str())
        .collect();
    match head {
        "set" if rest.first() == Some(&"constraints") => "SET CONSTRAINTS".to_owned(),
        "prepare" if rest.first() == Some(&"transaction") => "PREPARE TRANSACTION".to_owned(),
        "commit" | "rollback" if rest.first() == Some(&"prepared") => {
            format!("{} PREPARED", head.to_uppercase())
        }
        "create" => create_command_tag(&rest),
        "drop" | "alter" => match rest.first() {
            Some(kind) if head == "alter" && *kind == "default" => {
                "ALTER DEFAULT PRIVILEGES".to_owned()
            }
            Some(kind) => format!("{} {}", head.to_uppercase(), kind.to_uppercase()),
            None => head.to_uppercase(),
        },
        _ => head.to_uppercase(),
    }
}

/// Command tag for `CREATE`: `SELECT` for `CREATE TABLE AS` and
/// `CREATE MATERIALIZED VIEW AS` (which execute their query), else
/// `CREATE <KIND>` with modifiers (`OR REPLACE`, `TEMP`, `UNIQUE`, ...)
/// skipped. `rest` holds the head-level words after `create`.
fn create_command_tag(rest: &[&str]) -> String {
    const MODIFIERS: &[&str] = &[
        "or",
        "replace",
        "global",
        "local",
        "temp",
        "temporary",
        "unlogged",
        "unique",
    ];
    let significant: Vec<&str> = rest
        .iter()
        .copied()
        .filter(|word| !MODIFIERS.contains(word))
        .collect();
    if significant.first() == Some(&"foreign") && significant.get(1) == Some(&"table") {
        return "CREATE FOREIGN TABLE".to_owned();
    }
    let is_table_as = significant.first() == Some(&"table") && significant.contains(&"as");
    let is_matview_as = significant.first() == Some(&"materialized")
        && significant.get(1) == Some(&"view")
        && significant.contains(&"as");
    if is_table_as || is_matview_as {
        return "SELECT".to_owned();
    }
    match significant.first() {
        Some(kind) => format!("CREATE {}", kind.to_uppercase()),
        None => "CREATE".to_owned(),
    }
}

/// The command and affected-row count node-postgres derives from a command tag.
pub(crate) fn noncursor_command_and_count(
    text: &str,
    rows_affected: u64,
) -> (Option<String>, Option<i64>) {
    let command = command_tag(text);
    let count = command.as_deref().and_then(|command| {
        matches!(
            command,
            "SELECT"
                | "VALUES"
                | "TABLE"
                | "FETCH"
                | "MOVE"
                | "COPY"
                | "INSERT"
                | "UPDATE"
                | "DELETE"
                | "MERGE"
        )
        .then(|| i64::try_from(rows_affected).unwrap_or(i64::MAX))
    });
    (command, count)
}

/// Whether the statement returns rows to the client in the simple protocol.
///
/// Used to choose between `fetch_all` and `execute`: the simple-protocol
/// stream API would need a `futures` dependency to drive a `BoxStream`, and a
/// statement that is known not to return rows does not need it.
pub(crate) fn returns_rows(text: &str) -> bool {
    let characters: Vec<char> = text.chars().collect();
    let (tokens, ok) = lex(&characters);
    if !ok {
        return false;
    }
    let mut index = 0;
    while tokens
        .get(index)
        .is_some_and(|token| token.kind == TokenKind::Open)
    {
        index += 1;
    }
    let Some(head) = tokens.get(index) else {
        return false;
    };
    if head.kind != TokenKind::Word {
        return false;
    }
    // When the main statement cannot be found (only possible for invalid
    // SQL), assume rows: fetching a rowless statement is harmless, while
    // executing a row-returning one through the execute path would drop rows.
    let command = if head.text == "with" {
        main_command_after_with(&tokens, index)
            .unwrap_or("select")
            .to_owned()
    } else {
        head.text.clone()
    };
    match command.as_str() {
        "select" | "values" | "table" | "fetch" | "show" | "explain" | "call" | "execute" => true,
        "insert" | "update" | "delete" | "merge" => tokens.iter().any(|token| {
            token.kind == TokenKind::Word && token.depth == 0 && token.text == "returning"
        }),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
struct UnknownType {
    oid: u32,
    typname: String,
    typcategory: String,
    typtype: String,
}

/// Resolves type names and kinds for result columns, like `describeFields`.
///
/// The reference caches this per connection and database. The port queries
/// `pg_type` for unknown OIDs each time; results are identical.
pub(crate) async fn describe_fields(
    connection: &mut sqlx::PgConnection,
    fields: &[RowColumn],
) -> Vec<ResultField> {
    let mut unknown = Vec::new();
    for field in fields {
        let Some(oid) = field.oid else {
            continue;
        };
        if builtin_type(oid).is_none() && !unknown.contains(&oid) {
            unknown.push(oid);
        }
    }

    let mut resolved: Vec<UnknownType> = Vec::new();
    if !unknown.is_empty() {
        let oids: Vec<sqlx::postgres::types::Oid> = unknown
            .iter()
            .map(|oid| sqlx::postgres::types::Oid(*oid))
            .collect();
        // The reference swallows catalog errors here and falls back to "other".
        if let Ok(rows) = sqlx::query(
            "SELECT oid::int AS oid, typname::text AS typname,
                    typcategory::text AS typcategory, typtype::text AS typtype
               FROM pg_type WHERE oid = ANY($1::oid[])",
        )
        .bind(&oids)
        .fetch_all(&mut *connection)
        .await
        {
            use sqlx::Row as _;
            for row in rows {
                if let (Ok(oid), Ok(typname), Ok(typcategory), Ok(typtype)) = (
                    row.try_get::<i32, _>("oid"),
                    row.try_get::<String, _>("typname"),
                    row.try_get::<String, _>("typcategory"),
                    row.try_get::<String, _>("typtype"),
                ) {
                    resolved.push(UnknownType {
                        oid: u32::try_from(oid).unwrap_or(0),
                        typname,
                        typcategory,
                        typtype,
                    });
                }
            }
        }
    }

    fields
        .iter()
        .map(|field| {
            let oid = field.oid.unwrap_or(0);
            let (type_name, kind) = if let Some((name, kind)) = builtin_type(oid) {
                (name.to_owned(), kind)
            } else if let Some(unknown) = resolved.iter().find(|candidate| candidate.oid == oid) {
                let name = unknown
                    .typname
                    .strip_prefix('_')
                    .map_or_else(|| unknown.typname.clone(), |base| format!("{base}[]"));
                (
                    name,
                    kind_from_pg_type(&unknown.typname, &unknown.typcategory, &unknown.typtype),
                )
            } else {
                (oid.to_string(), ValueKind::Other)
            };
            ResultField {
                name: field.name.clone(),
                type_oid: oid,
                type_name,
                kind,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// One statement
// ---------------------------------------------------------------------------

pub(crate) struct StatementOutput {
    pub(crate) rows: Vec<Vec<Cell>>,
    pub(crate) fields: Vec<ResultField>,
    pub(crate) command: Option<String>,
    pub(crate) row_count: Option<i64>,
    pub(crate) truncated: bool,
}

pub(crate) async fn read_statement(
    connection: &mut sqlx::PgConnection,
    text: &str,
    max_rows: i64,
    in_transaction: bool,
) -> Result<StatementOutput, QueryError> {
    let limit = max_rows.saturating_add(1);
    let statement = cursor::read_statement_rows(connection, text, limit, in_transaction).await?;
    let truncated = i64::try_from(statement.rows.len()).unwrap_or(i64::MAX) > max_rows;
    let keep = usize::try_from(max_rows.max(0)).unwrap_or(usize::MAX);
    let mut rows = statement.rows;
    if truncated {
        rows.truncate(keep);
    }
    let fields = if statement.fields.is_empty() {
        Vec::new()
    } else {
        describe_fields(connection, &statement.fields).await
    };
    let command = statement
        .command
        .or_else(|| first_keyword(text).map(|keyword| keyword.to_uppercase()));
    let row_count = if truncated {
        None
    } else {
        statement
            .row_count
            .map(|count| i64::try_from(count).unwrap_or(i64::MAX))
            .or_else(|| (!fields.is_empty()).then(|| i64::try_from(rows.len()).unwrap_or(i64::MAX)))
    };
    Ok(StatementOutput {
        rows,
        fields,
        command,
        row_count,
        truncated,
    })
}

// ---------------------------------------------------------------------------
// Transaction state
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxStatus {
    Idle,
    Transaction,
    Failed,
}

fn status_after_success(current: TxStatus, sql: &str) -> TxStatus {
    let Some(keyword) = first_keyword(sql) else {
        return current;
    };
    match keyword.as_str() {
        "begin" | "start" => TxStatus::Transaction,
        "commit" | "end" | "rollback" | "abort" => {
            if keyword == "rollback" && is_rollback_to_savepoint(sql) {
                current
            } else if ends_with_chain(sql) {
                TxStatus::Transaction
            } else {
                TxStatus::Idle
            }
        }
        "prepare" if is_prepare_transaction(sql) => TxStatus::Idle,
        _ => current,
    }
}

fn status_after_error(current: TxStatus) -> TxStatus {
    match current {
        TxStatus::Idle => TxStatus::Idle,
        TxStatus::Transaction | TxStatus::Failed => TxStatus::Failed,
    }
}

/// Reads the real transaction state after a statement that can run transaction
/// control itself (`CALL`).
///
/// `readyForQuery` carries this state, but sqlx does not expose it. SAVEPOINT
/// succeeds only inside a healthy transaction (25P01 = none, 25P02 = aborted),
/// so the probe observes the same state without changing it.
async fn probe_status(connection: &mut sqlx::PgConnection) -> Result<TxStatus, sqlx::Error> {
    match raw_sql("SAVEPOINT powview_probe")
        .execute(&mut *connection)
        .await
    {
        Ok(_) => {
            raw_sql("RELEASE SAVEPOINT powview_probe")
                .execute(&mut *connection)
                .await?;
            Ok(TxStatus::Transaction)
        }
        Err(error) => match sqlstate(&error) {
            Some("25P01") => Ok(TxStatus::Idle),
            Some("25P02") => Ok(TxStatus::Failed),
            _ => Err(error),
        },
    }
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

pub(crate) fn elapsed_milliseconds(started: Instant) -> u64 {
    started.elapsed().as_secs_f64().mul_add(1000.0, 0.5) as u64
}

fn outer_error(error: &sqlx::Error) -> ExecuteError {
    ExecuteError {
        info: pg_error_info(error),
        position: None,
        statement_index: -1,
        from: 0,
        to: 0,
    }
}

/// Runs a SQL script, like `executeSql`.
///
/// Every statement is run on one pooled connection; a script that leaves a
/// transaction open has it rolled back at the end, with the reference's
/// warning. `read_only` is the connection setting (the caller owns the pool
/// configuration and therefore knows it). Connection acquisition failures are
/// returned as `Err`; script failures are returned in `ExecuteResult.error`.
pub async fn execute_sql(
    pool: &PgPool,
    read_only: bool,
    sql: &str,
    max_rows: i64,
    cancel: &CancelToken,
) -> Result<ExecuteResult, sqlx::Error> {
    let statements = split_statements(sql);
    let mut out = ExecuteResult::default();
    if statements.is_empty() {
        return Ok(out);
    }

    // COPY over the wire needs the copy sub-protocol, which this editor does not speak.
    if let Some(index) = statements
        .iter()
        .position(|statement| copy_needs_protocol(&statement.text))
    {
        let statement = &statements[index];
        out.error = Some(ExecuteError {
            info: PgErrorInfo {
                message: "COPY … FROM STDIN / TO STDOUT is not supported here. Use COPY with a server-side file, or the export button on results.".to_owned(),
                ..PgErrorInfo::default()
            },
            position: None,
            statement_index: i32::try_from(index).unwrap_or(i32::MAX),
            from: statement.from,
            to: statement.to,
        });
        return Ok(out);
    }

    if read_only && let Some(index) = read_only_violation(&statements) {
        let statement = &statements[index];
        out.error = Some(ExecuteError {
            info: PgErrorInfo {
                message: "This connection is read-only, so transaction statements (BEGIN, COMMIT, ROLLBACK, SET TRANSACTION, ...) are not allowed.".to_owned(),
                ..PgErrorInfo::default()
            },
            position: None,
            statement_index: i32::try_from(index).unwrap_or(i32::MAX),
            from: statement.from,
            to: statement.to,
        });
        return Ok(out);
    }

    let mut connection = pool.acquire().await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid() AS pid")
        .fetch_one(&mut *connection)
        .await?;
    cancel.set_backend_pid(pid);

    let started = Instant::now();
    let mut status = TxStatus::Idle;
    let mut broken = false;
    let mut failed_outside_loop = false;

    if read_only {
        // The SELECT takes the snapshot, so the script cannot switch the transaction back to read-write.
        match raw_sql("BEGIN READ ONLY").execute(&mut *connection).await {
            Ok(_) => {
                status = TxStatus::Transaction;
                if let Err(error) = raw_sql("SELECT 1").execute(&mut *connection).await {
                    out.error = Some(outer_error(&error));
                    broken = true;
                    failed_outside_loop = true;
                }
            }
            Err(error) => {
                out.error = Some(outer_error(&error));
                broken = true;
                failed_outside_loop = true;
            }
        }
    }

    if !failed_outside_loop {
        for (index, statement) in statements.iter().enumerate() {
            let statement_started = Instant::now();
            let result = read_statement(
                &mut connection,
                &statement.text,
                max_rows,
                status != TxStatus::Idle,
            )
            .await;
            match result {
                Ok(output) => {
                    out.results.push(StatementResult {
                        statement: shortened_statement(&statement.text),
                        from: statement.from,
                        to: statement.to,
                        command: output.command,
                        row_count: output.row_count,
                        fields: output.fields,
                        rows: output.rows,
                        truncated: output.truncated,
                        duration_ms: elapsed_milliseconds(statement_started),
                    });
                    status = status_after_success(status, &statement.text);
                    if first_keyword(&statement.text).as_deref() == Some("call") {
                        // A procedure can commit, roll back or leave a transaction open.
                        match probe_status(&mut connection).await {
                            Ok(observed) => status = observed,
                            Err(error) => {
                                out.error = Some(ExecuteError {
                                    info: pg_error_info(&error),
                                    position: None,
                                    statement_index: i32::try_from(index).unwrap_or(i32::MAX),
                                    from: statement.from,
                                    to: statement.to,
                                });
                                broken = !is_pg_error(&error);
                                break;
                            }
                        }
                    }
                }
                Err(error) => {
                    let mut info = error.info();
                    if info.code.as_deref() == Some("57014") && cancel.is_cancelled() {
                        out.cancelled = true;
                    }
                    if out.cancelled {
                        info.message = "Query cancelled".to_owned();
                    }
                    let position = info.position.map(|position| statement.from + position);
                    out.error = Some(ExecuteError {
                        info,
                        position,
                        statement_index: i32::try_from(index).unwrap_or(i32::MAX),
                        from: statement.from,
                        to: statement.to,
                    });
                    if !error.is_pg() {
                        broken = true;
                    }
                    status = status_after_error(status);
                    break;
                }
            }
        }
    }

    if !broken {
        if read_only {
            // Our own wrapper transaction holds nothing to keep, so it is dropped without a warning.
            if let Err(error) = raw_sql("ROLLBACK").execute(&mut *connection).await {
                if out.error.is_none() {
                    out.error = Some(outer_error(&error));
                }
                broken = true;
            }
        } else if matches!(status, TxStatus::Transaction | TxStatus::Failed) {
            match raw_sql("ROLLBACK").execute(&mut *connection).await {
                Ok(_) => {
                    out.rolled_back = out.error.is_none() || status == TxStatus::Transaction;
                    if status == TxStatus::Transaction {
                        out.notices.push(Notice {
                            severity: "WARNING".to_owned(),
                            message: "The script left a transaction open, so it was rolled back. Include COMMIT in the same run to keep the changes.".to_owned(),
                        });
                    }
                }
                Err(error) => {
                    if out.error.is_none() {
                        out.error = Some(outer_error(&error));
                    }
                    broken = true;
                }
            }
        }
        if !broken && let Err(error) = raw_sql("DISCARD ALL").execute(&mut *connection).await {
            if out.error.is_none() {
                out.error = Some(outer_error(&error));
            }
            broken = true;
        }
    }

    out.duration_ms = elapsed_milliseconds(started);
    if broken {
        connection.close_on_drop();
    }
    Ok(out)
}

/// What to do to a PostgreSQL backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendAction {
    /// Cancel the running query (`pg_cancel_backend`).
    Cancel,
    /// Terminate the session (`pg_terminate_backend`).
    Terminate,
}

/// Signalling a backend failed.
#[derive(Debug)]
pub enum SignalBackendError {
    /// The connection is configured read-only.
    ReadOnly,
    /// PostgreSQL returned false: the query had already finished, or the role
    /// may not stop it.
    NotAllowed,
    /// The separate connection or the function call failed.
    Sql(sqlx::Error),
    /// Connecting for the cancel/terminate call timed out.
    Timeout,
}

impl std::fmt::Display for SignalBackendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadOnly => formatter.write_str("This connection is read-only."),
            Self::NotAllowed => formatter
                .write_str("The query had already finished, or you are not allowed to stop it."),
            Self::Sql(error) => error.fmt(formatter),
            Self::Timeout => formatter.write_str("timeout expired"),
        }
    }
}

impl std::error::Error for SignalBackendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sql(error) => Some(error),
            Self::ReadOnly | Self::NotAllowed | Self::Timeout => None,
        }
    }
}

impl From<sqlx::Error> for SignalBackendError {
    fn from(error: sqlx::Error) -> Self {
        Self::Sql(error)
    }
}

/// Cancels or terminates another session, like `signalBackend` in
/// `src/server/activity.server.ts`.
///
/// The call runs on its own fresh connection instead of a pooled one, so it
/// works while every pooled session is busy (a pooled call could wait behind
/// the very queries it is meant to stop). Connecting gives up after the pool
/// connect timeout.
pub async fn signal_backend(
    options: &sqlx::postgres::PgConnectOptions,
    read_only: bool,
    pid: i32,
    action: BackendAction,
) -> Result<(), SignalBackendError> {
    if read_only {
        return Err(SignalBackendError::ReadOnly);
    }
    let mut connection = match tokio::time::timeout(
        crate::pool::CONNECT_TIMEOUT,
        sqlx::PgConnection::connect_with(options),
    )
    .await
    {
        Ok(Ok(connection)) => connection,
        Ok(Err(error)) => return Err(SignalBackendError::Sql(error)),
        Err(_) => return Err(SignalBackendError::Timeout),
    };
    let sql = match action {
        BackendAction::Cancel => "SELECT pg_cancel_backend($1) AS ok",
        BackendAction::Terminate => "SELECT pg_terminate_backend($1) AS ok",
    };
    let ok: bool = sqlx::query_scalar(sql)
        .bind(pid)
        .fetch_one(&mut connection)
        .await?;
    if !ok {
        return Err(SignalBackendError::NotAllowed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(sql: &str) -> Vec<String> {
        split_statements(sql)
            .into_iter()
            .map(|statement| statement.text)
            .collect()
    }

    #[test]
    fn splits_statements_and_drops_comments() {
        assert_eq!(texts("select 1; select 2"), ["select 1", "select 2"]);
        assert_eq!(texts("  select 1 ;  "), ["select 1"]);
        assert_eq!(texts("-- only a comment"), Vec::<String>::new());
        assert_eq!(texts("/* note */; select 1"), ["select 1"]);
        assert_eq!(texts("select ';' as x"), ["select ';' as x"]);
        assert_eq!(texts("select \"a;b\""), ["select \"a;b\""]);
        assert_eq!(texts("select $$a;b$$"), ["select $$a;b$$"]);
        assert_eq!(texts("select $tag$a;b$tag$"), ["select $tag$a;b$tag$"]);
        assert_eq!(texts("select E'a\\';b'"), ["select E'a\\';b'"]);
        assert_eq!(texts("/* a /* b */ c */ select 1"), ["select 1"]);
        assert_eq!(
            texts("select 1 -- ;\n; select 2"),
            ["select 1 -- ;", "select 2"]
        );
        assert_eq!(texts("select 'it''s; ok'"), ["select 'it''s; ok'"]);
        assert_eq!(texts("select $1"), ["select $1"]);
    }

    #[test]
    fn statements_keep_their_offsets() {
        let statements = split_statements("  select 1;\n\nselect 2");
        assert_eq!(statements[0].from, 2);
        assert_eq!(statements[0].to, 10);
        assert_eq!(statements[1].from, 13);
        assert_eq!(statements[1].to, 21);
    }

    #[test]
    fn offsets_count_utf16_units_like_the_reference() {
        let statements = split_statements("select '😀'; select 2");
        assert_eq!(statements[0].text, "select '😀'");
        assert_eq!(statements[0].to, 11);
        assert_eq!(statements[1].from, 13);
    }

    #[test]
    fn first_keyword_skips_comments_and_parentheses() {
        assert_eq!(first_keyword("  SELECT 1").as_deref(), Some("select"));
        assert_eq!(
            first_keyword("-- note\nselect 1").as_deref(),
            Some("select")
        );
        assert_eq!(
            first_keyword("/* n */ (select 1)").as_deref(),
            Some("select")
        );
        assert_eq!(first_keyword("   "), None);
        assert_eq!(first_keyword("(1 + 2)"), None);
        assert_eq!(first_keyword("123 select"), None);
    }

    #[test]
    fn classifies_transaction_statements() {
        for sql in [
            "begin",
            "BEGIN READ WRITE",
            "start transaction",
            "commit",
            "end",
            "rollback",
            "abort",
            "savepoint x",
            "release x",
            "prepare transaction 'x'",
            "set transaction read write",
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
            "-- note\n  Commit",
            "SET LOCAL TRANSACTION ISOLATION LEVEL SERIALIZABLE",
        ] {
            assert!(is_transaction_statement(sql), "{sql}");
        }
        for sql in [
            "select 1",
            "set search_path = public",
            "prepare p as select 1",
            "set session authorization bob",
            "values (1)",
        ] {
            assert!(!is_transaction_statement(sql), "{sql}");
        }
    }

    #[test]
    fn read_only_violation_reports_the_first_bad_statement() {
        let statements = split_statements("select 1; rollback; select 2");
        assert_eq!(read_only_violation(&statements), Some(1));
        let statements = split_statements("select 1; with x as (select 1) select * from x");
        assert_eq!(read_only_violation(&statements), None);
    }

    #[test]
    fn detects_copy_stdin_and_stdout() {
        assert!(copy_needs_protocol("copy t from stdin"));
        assert!(copy_needs_protocol("  COPY t TO STDOUT;"));
        assert!(copy_needs_protocol(
            "copy t (a) from stdin with (format csv)"
        ));
        assert!(!copy_needs_protocol("copy t from '/tmp/x.csv'"));
        assert!(!copy_needs_protocol("copy_with_stdin"));
        assert!(!copy_needs_protocol("select 'copy t from stdin'"));
    }

    #[test]
    fn shortens_long_statements() {
        let text = "x".repeat(4001);
        let shortened = shortened_statement(&text);
        assert_eq!(javascript_length(&shortened), 4001);
        assert!(shortened.ends_with('…'));
        assert_eq!(shortened_statement("short"), "short");
    }

    #[test]
    fn classifies_sql_like_the_reference() {
        assert!(!classify_sql("select 1").changes);
        assert!(!classify_sql("with x as (select 1) select * from x").changes);
        assert!(classify_sql("with d as (delete from t returning *) select * from d").changes);
        assert!(classify_sql("select * into copy_t from t").changes);
        assert!(classify_sql("update t set a = 1").changes);
        assert!(!classify_sql("select * from t where note like '%into%'").changes);
        assert!(!classify_sql("select updated_at, inserted_by from t").changes);
        assert!(!classify_sql("-- update later\nselect 1").changes);
        assert!(classify_sql("create table x (a int)").changes);
        assert!(
            !classify_sql("begin").changes,
            "BEGIN is classified read-only"
        );
        assert!(!classify_sql("show search_path").changes);
        assert!(classify_sql("explain analyze delete from t").changes);
        assert!(!classify_sql("explain select 1").changes);
        assert!(classify_sql("select 'unterminated").changes);
    }

    #[test]
    fn command_tags_match_the_reference_fallback() {
        assert_eq!(command_tag("update t set a = 1").as_deref(), Some("UPDATE"));
        assert_eq!(
            command_tag("with d as (delete from t returning *) select * from d").as_deref(),
            Some("SELECT")
        );
        assert_eq!(
            command_tag("(select 1) union (select 2)").as_deref(),
            Some("SELECT")
        );
        assert_eq!(
            command_tag("create table x (a int)").as_deref(),
            Some("CREATE TABLE")
        );
        assert_eq!(
            noncursor_command_and_count("update t set a = 1", 3),
            (Some("UPDATE".to_owned()), Some(3))
        );
        assert_eq!(
            noncursor_command_and_count("create table x (a int)", 0),
            (Some("CREATE TABLE".to_owned()), None)
        );
    }

    #[test]
    fn command_tags_match_postgres_multi_word_tags() {
        let cases = [
            ("end", "COMMIT"),
            ("abort", "ROLLBACK"),
            ("start transaction", "START TRANSACTION"),
            ("declare c cursor for select 1", "DECLARE CURSOR"),
            ("close c", "CLOSE CURSOR"),
            ("lock table t", "LOCK TABLE"),
            ("lock t", "LOCK TABLE"),
            ("security label on table t is 'x'", "SECURITY LABEL"),
            ("set constraints all immediate", "SET CONSTRAINTS"),
            ("set search_path to public", "SET"),
            ("prepare transaction 'x'", "PREPARE TRANSACTION"),
            ("prepare foo as select 1", "PREPARE"),
            ("commit prepared 'x'", "COMMIT PREPARED"),
            ("rollback prepared 'x'", "ROLLBACK PREPARED"),
            ("create table t (a int)", "CREATE TABLE"),
            ("create unique index i on t (a)", "CREATE INDEX"),
            ("create or replace view v as select 1", "CREATE VIEW"),
            ("create temp table t (a int)", "CREATE TABLE"),
            (
                "create foreign table t (a int) server s",
                "CREATE FOREIGN TABLE",
            ),
            ("drop table t", "DROP TABLE"),
            ("drop index if exists i", "DROP INDEX"),
            ("alter table t add column b int", "ALTER TABLE"),
            (
                "alter default privileges grant select on tables to r",
                "ALTER DEFAULT PRIVILEGES",
            ),
            // `CREATE TABLE AS` executes its query: the tag is `SELECT n`.
            ("create table t as select 42", "SELECT"),
            ("create temp table t as select 1", "SELECT"),
            ("create materialized view m as select 1", "SELECT"),
            ("create table t (a int)", "CREATE TABLE"),
            ("create view v as select 1", "CREATE VIEW"),
        ];
        for (sql, tag) in cases {
            assert_eq!(command_tag(sql).as_deref(), Some(tag), "{sql}");
        }
        assert_eq!(
            noncursor_command_and_count("create table t as select 42", 1),
            (Some("SELECT".to_owned()), Some(1))
        );
        assert_eq!(
            noncursor_command_and_count("create table t (a int)", 0),
            (Some("CREATE TABLE".to_owned()), None)
        );
    }

    #[test]
    fn with_main_command_skips_wrapping_parentheses() {
        assert!(returns_rows("WITH x AS (SELECT 1 AS a) (SELECT * FROM x)"));
        assert_eq!(
            command_tag("WITH x AS (SELECT 1 AS a) (SELECT * FROM x)").as_deref(),
            Some("SELECT")
        );
        assert!(returns_rows("(WITH x AS (SELECT 1) SELECT * FROM x)"));
        assert_eq!(
            command_tag("WITH x AS (SELECT 1) TABLE x").as_deref(),
            Some("TABLE")
        );
        assert!(returns_rows(
            "WITH moved AS (DELETE FROM t RETURNING *) SELECT count(*) FROM moved"
        ));
        assert!(!returns_rows(
            "WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x"
        ));
    }

    #[test]
    fn execute_prepared_names_follow_postgres_folding() {
        assert_eq!(execute_prepared_name("EXECUTE foo").as_deref(), Some("foo"));
        assert_eq!(execute_prepared_name("EXECUTE Foo").as_deref(), Some("foo"));
        assert_eq!(
            execute_prepared_name("EXECUTE \"Foo\"").as_deref(),
            Some("Foo")
        );
        assert_eq!(
            execute_prepared_name("EXECUTE \"a\"\"b\"").as_deref(),
            Some("a\"b")
        );
        assert_eq!(
            execute_prepared_name("EXECUTE foo(1, 'a')").as_deref(),
            Some("foo")
        );
        assert_eq!(
            execute_prepared_name("/* leading */ EXECUTE foo").as_deref(),
            Some("foo")
        );
        assert_eq!(execute_prepared_name("EXECUTE"), None);
        assert_eq!(execute_prepared_name("SELECT 1"), None);
    }

    #[test]
    fn prepared_inner_text_unwraps_sql_prepare() {
        assert_eq!(
            prepared_inner_text("PREPARE p2c_del AS DELETE FROM t;"),
            " DELETE FROM t;"
        );
        assert_eq!(
            prepared_inner_text("PREPARE \"Foo\" (int) AS SELECT $1;"),
            " SELECT $1;"
        );
        // Extended-protocol prepares store the bare query already.
        assert_eq!(prepared_inner_text("DELETE FROM t"), "DELETE FROM t");
        assert_eq!(prepared_inner_text("garbage"), "garbage");
    }

    #[test]
    fn status_tracking_handles_chain_and_savepoints() {
        assert_eq!(
            status_after_success(TxStatus::Idle, "begin"),
            TxStatus::Transaction
        );
        assert_eq!(
            status_after_success(TxStatus::Transaction, "commit"),
            TxStatus::Idle
        );
        assert_eq!(
            status_after_success(TxStatus::Transaction, "commit and chain"),
            TxStatus::Transaction
        );
        assert_eq!(
            status_after_success(TxStatus::Transaction, "rollback and no chain"),
            TxStatus::Idle
        );
        assert_eq!(
            status_after_success(TxStatus::Transaction, "rollback to savepoint s"),
            TxStatus::Transaction
        );
        assert_eq!(
            status_after_success(TxStatus::Transaction, "rollback work to s"),
            TxStatus::Transaction
        );
        assert_eq!(
            status_after_success(TxStatus::Transaction, "prepare transaction 'x'"),
            TxStatus::Idle
        );
        assert_eq!(
            status_after_success(TxStatus::Transaction, "prepare p as select 1"),
            TxStatus::Transaction
        );
        assert_eq!(status_after_error(TxStatus::Idle), TxStatus::Idle);
        assert_eq!(status_after_error(TxStatus::Transaction), TxStatus::Failed);
    }

    #[test]
    fn resolves_builtin_and_custom_field_kinds() {
        assert_eq!(builtin_type(25), Some(("text", ValueKind::Text)));
        assert_eq!(builtin_type(23), Some(("int4", ValueKind::Number)));
        assert_eq!(builtin_type(999_999), None);
        assert_eq!(kind_from_pg_type("myenum", "E", "e"), ValueKind::Enum);
        assert_eq!(kind_from_pg_type("_int4", "A", "b"), ValueKind::Array);
        assert_eq!(kind_from_pg_type("regclass", "N", "b"), ValueKind::Text);
        assert_eq!(kind_from_pg_type("jsonb", "U", "b"), ValueKind::Json);
        assert_eq!(
            kind_from_pg_type("unknownthing", "X", "b"),
            ValueKind::Other
        );
    }
}
