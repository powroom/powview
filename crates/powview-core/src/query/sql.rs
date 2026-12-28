//! The SQL lexer and statement splitter.
//!
//! The client's tokenizer in `src/lib/sql.ts` follows the same rules. Both sides run the cases in
//! `tests/fixtures/sql-statements.json`.
//!
//! At each position the first rule that applies decides the token:
//!
//! 1. White space is skipped: space, tab, LF, CR, form feed and vertical tab. Before the first
//!    token of a statement, every Unicode white space character is skipped too. Anywhere else a
//!    non-ASCII space is a word character, as in PostgreSQL.
//! 2. `--` starts a comment that ends before the next LF or CR. `/*` starts a comment that nests
//!    and ends at its matching `*/`. Comments are skipped.
//! 3. `'` starts a string that ends at the next `'` that is not doubled. A backslash is ordinary.
//! 4. `E'` at the start of a token starts an escape string: a backslash hides the character after
//!    it. The string goes on when white space with a line break and `--` comments are followed by
//!    another `'`, as PostgreSQL joins strings. A block comment stops it.
//! 5. `"` starts a quoted name that ends at the next `"` that is not doubled.
//! 6. `$` followed by a tag and `$` starts a string that ends at the next occurrence of the same
//!    `$tag$`. The tag is empty, or starts with a letter, `_` or non-ASCII character and goes on
//!    with letters, digits, `_` and non-ASCII characters.
//! 7. `$` followed by digits is a parameter. It takes the digits only.
//! 8. A letter, `_` or non-ASCII character starts a word. The word goes on through letters, digits,
//!    `_`, `$` and non-ASCII characters. So a `$` inside a word never starts a dollar quote.
//! 9. `(`, `)` and `;` are tokens of their own.
//! 10. Every other character is a token of its own.
//!
//! A comment, string, quoted name or dollar quote that never ends takes the rest of the text as one
//! token of kind [`TokenKind::Unclosed`].
//!
//! ## Statements
//!
//! A semicolon ends a statement only outside parentheses and outside the body of an SQL routine.
//! The rule is the one of psql (`psqlscan.l`): a statement that starts with `CREATE [OR REPLACE]
//! FUNCTION` or `CREATE [OR REPLACE] PROCEDURE` has a body from `BEGIN ATOMIC` to the `END` that
//! closes it, and a `CASE` takes one more `END`. Only `BEGIN ATOMIC` opens a body, because it is the
//! only form that PostgreSQL knows. A semicolon that does not end its statement is an ordinary
//! [`TokenKind::Other`] token, and white space that follows it is a word character, as it is inside
//! any statement. [`StatementState`] holds this rule; [`Tokens`] and [`split_statements`] both read
//! it.
//!
//! ## Limits
//!
//! The splitter is a lexer with this rule, not a parser. It can return one text that holds more than
//! one command: a semicolon in parentheses, or a body that never closes. That is safe, because every
//! caller sends the text of a statement through the extended query protocol, and PostgreSQL refuses
//! a text with more than one command there (`cannot insert multiple commands into a prepared
//! statement`). The callers are `execute_sql` in `query::execute`, `run_agent_query` in
//! `query::agent` and `explain_sql` in `query::explain`. For a generic plan, `explain_sql` parses the
//! text through the extended protocol before it runs the text as a simple query. A word `case` or
//! `end` outside parentheses inside a body counts like the key word, as in psql, so `SELECT 1 AS end`
//! closes a body.

/// The kind of a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenKind {
    /// A key word or a name without quotes.
    Word,
    /// A double-quoted name.
    QuotedName,
    /// A string, an escape string or a dollar-quoted string.
    String,
    /// A parameter such as `$1`.
    Parameter,
    /// `(`.
    OpenParen,
    /// `)`.
    CloseParen,
    /// A `;` that ends its statement.
    Semicolon,
    /// Any other character, one character per token. A `;` that does not end its statement, because
    /// it is inside parentheses or a routine body, is one of these.
    Other,
    /// A comment, string, quoted name or dollar quote that never ends.
    Unclosed,
}

/// One token of a script, with its text and its byte offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Token<'a> {
    /// What the token is.
    pub kind: TokenKind,
    /// The text of the token, quotes and delimiters included.
    pub text: &'a str,
    /// Byte offset of the token in the script.
    pub start: usize,
}

/// Reads the tokens of a script from left to right. Comments and white space are not tokens.
pub(crate) struct Tokens<'a> {
    sql: &'a str,
    position: usize,
    /// Where the script stands between its tokens. It decides which semicolons end a statement.
    state: StatementState,
}

impl<'a> Tokens<'a> {
    /// Starts reading `sql` at its first character.
    pub(crate) fn new(sql: &'a str) -> Self {
        Self {
            sql,
            position: 0,
            state: StatementState::default(),
        }
    }
}

impl<'a> Iterator for Tokens<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Token<'a>> {
        let (kind, length) = loop {
            let rest = &self.sql[self.position..];
            let first = rest.chars().next()?;
            if is_ascii_space(first) || (!self.state.started && first.is_whitespace()) {
                self.position += first.len_utf8();
            } else if rest.starts_with("--") {
                self.position += line_comment_length(rest);
            } else if rest.starts_with("/*") {
                match block_comment_length(rest) {
                    Some(length) => self.position += length,
                    None => break (TokenKind::Unclosed, rest.len()),
                }
            } else {
                break scan(rest, first);
            }
        };
        let start = self.position;
        self.position += length;
        let text = &self.sql[start..self.position];
        Some(Token {
            kind: self.state.read(kind, text),
            text,
            start,
        })
    }
}

/// Where a script stands between its tokens. It is fed with every token in order, by [`Tokens`].
///
/// A statement starts with its first token and ends at a semicolon outside parentheses and outside
/// a routine body. A statement that starts with `CREATE [OR REPLACE] FUNCTION` or `PROCEDURE` has a
/// body: `BEGIN ATOMIC` opens it, and `CASE` and `END` count inside it. psql counts the same words
/// the same way, and it ignores words inside parentheses. A word that is quoted or part of a string
/// or comment never counts, because the tokens do not hold it as a word.
#[derive(Debug, Default)]
struct StatementState {
    /// Whether the statement being read has a token. It is false between statements.
    started: bool,
    /// The words that the statement starts with, while they can still make it a routine.
    head: Head,
    /// Open parentheses. A closing parenthesis without an open one is ignored.
    parens: usize,
    /// Whether the last token was the word `BEGIN` outside parentheses. Then `ATOMIC` opens a body.
    after_begin: bool,
    /// Open levels of a routine body: one for `BEGIN ATOMIC`, and one more for each `CASE`. Zero
    /// outside a body.
    body_depth: usize,
}

impl StatementState {
    /// Reads the next token, of `kind` and with `text`, and returns the kind to report for it. A
    /// semicolon that ends its statement stays `Semicolon`. Any other semicolon is `Other`.
    fn read(&mut self, kind: TokenKind, text: &str) -> TokenKind {
        if kind == TokenKind::Semicolon && self.parens == 0 && self.body_depth == 0 {
            *self = Self::default();
            return TokenKind::Semicolon;
        }
        let begin_seen = std::mem::take(&mut self.after_begin);
        self.started = true;
        self.head = self.head.advance(kind, text);
        match kind {
            TokenKind::OpenParen => self.parens += 1,
            TokenKind::CloseParen => self.parens = self.parens.saturating_sub(1),
            _ => {}
        }
        if kind == TokenKind::Word && self.head == Head::Routine && self.parens == 0 {
            self.read_word(text, begin_seen);
        }
        if kind == TokenKind::Semicolon {
            TokenKind::Other
        } else {
            kind
        }
    }

    /// Counts the words that open and close a routine body. `begin_seen` says that the word before
    /// was `BEGIN` outside parentheses.
    fn read_word(&mut self, text: &str, begin_seen: bool) {
        if begin_seen && text.eq_ignore_ascii_case("atomic") {
            self.body_depth += 1;
        } else if text.eq_ignore_ascii_case("begin") {
            self.after_begin = true;
        } else if self.body_depth > 0 && text.eq_ignore_ascii_case("case") {
            self.body_depth += 1;
        } else if self.body_depth > 0 && text.eq_ignore_ascii_case("end") {
            self.body_depth -= 1;
        }
    }
}

/// The words at the start of a statement, as far as they say whether it is a routine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Head {
    /// No token yet.
    #[default]
    Start,
    /// The word `CREATE`.
    Create,
    /// `CREATE OR`.
    CreateOr,
    /// `CREATE OR REPLACE`.
    CreateOrReplace,
    /// `CREATE [OR REPLACE] FUNCTION` or `CREATE [OR REPLACE] PROCEDURE`.
    Routine,
    /// Anything else. The statement is not a routine.
    Other,
}

impl Head {
    /// The state after `kind` and `text`, the next token of the statement.
    fn advance(self, kind: TokenKind, text: &str) -> Self {
        let word = if kind == TokenKind::Word { text } else { "" };
        let routine =
            word.eq_ignore_ascii_case("function") || word.eq_ignore_ascii_case("procedure");
        match self {
            Head::Start if word.eq_ignore_ascii_case("create") => Head::Create,
            Head::Create if word.eq_ignore_ascii_case("or") => Head::CreateOr,
            Head::Create if routine => Head::Routine,
            Head::CreateOr if word.eq_ignore_ascii_case("replace") => Head::CreateOrReplace,
            Head::CreateOrReplace if routine => Head::Routine,
            Head::Start | Head::Create | Head::CreateOr | Head::CreateOrReplace => Head::Other,
            Head::Routine | Head::Other => self,
        }
    }
}

/// One statement of a script: its text and its offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Statement<'a> {
    /// The statement text, from its first token to its semicolon. Trailing white space is cut off;
    /// comments inside the text are kept.
    pub text: &'a str,
    /// 0-based start offset in the script, in UTF-16 code units, the unit the browser editor uses.
    pub from: usize,
    /// 0-based end offset in the script, in UTF-16 code units.
    pub to: usize,
}

/// Splits a script into statements. A statement runs from its first token to the semicolon that ends
/// it, which is outside parentheses and outside a routine body (see the module docs). Statements
/// with no token, such as comment-only text, are not returned.
pub fn split_statements(sql: &str) -> Vec<Statement<'_>> {
    let mut statements = Vec::new();
    let mut offsets = Utf16Offsets::default();
    let mut first = None;
    for token in Tokens::new(sql) {
        if token.kind == TokenKind::Semicolon {
            if let Some(start) = first.take() {
                push_statement(sql, start, token.start, &mut offsets, &mut statements);
            }
        } else if first.is_none() {
            first = Some(token.start);
        }
    }
    if let Some(start) = first {
        push_statement(sql, start, sql.len(), &mut offsets, &mut statements);
    }
    statements
}

/// Adds the statement that runs from `start` to `end`, with trailing white space cut off.
///
/// The first token of a statement is never white space (see rule 1), so the text is not empty.
fn push_statement<'a>(
    sql: &'a str,
    start: usize,
    end: usize,
    offsets: &mut Utf16Offsets,
    statements: &mut Vec<Statement<'a>>,
) {
    let text = sql[start..end].trim_end_matches(char::is_whitespace);
    let from = offsets.at(sql, start);
    statements.push(Statement {
        text,
        from,
        to: from + text.encode_utf16().count(),
    });
}

/// Converts byte offsets into UTF-16 offsets. Each part of the script is counted once, so a long
/// script stays linear. The offsets asked for must not decrease.
#[derive(Debug, Default)]
struct Utf16Offsets {
    byte: usize,
    units: usize,
}

impl Utf16Offsets {
    /// The UTF-16 offset of `byte` in `sql`.
    fn at(&mut self, sql: &str, byte: usize) -> usize {
        self.units += sql[self.byte..byte].encode_utf16().count();
        self.byte = byte;
        self.units
    }
}

/// Whether the script has a parameter such as `$1` outside strings, quoted names and comments.
pub(crate) fn has_parameters(sql: &str) -> bool {
    Tokens::new(sql).any(|token| token.kind == TokenKind::Parameter)
}

/// The kind and byte length of the token at the start of `rest`. `first` is the first character of
/// `rest`, which is neither white space nor a comment.
fn scan(rest: &str, first: char) -> (TokenKind, usize) {
    match first {
        ';' => (TokenKind::Semicolon, 1),
        '(' => (TokenKind::OpenParen, 1),
        ')' => (TokenKind::CloseParen, 1),
        '\'' => closed_or_unclosed(quoted_length(rest, '\'', false), TokenKind::String, rest),
        'e' | 'E' if rest[1..].starts_with('\'') => match escape_string_length(&rest[1..]) {
            Some(length) => (TokenKind::String, 1 + length),
            None => (TokenKind::Unclosed, rest.len()),
        },
        '"' => closed_or_unclosed(quoted_length(rest, '"', false), TokenKind::QuotedName, rest),
        '$' => dollar_token(rest),
        character if is_word_start(character) => (TokenKind::Word, word_length(rest)),
        _ => (TokenKind::Other, first.len_utf8()),
    }
}

/// The token of `kind` with `length`, or an unclosed token that takes the rest of `rest`.
fn closed_or_unclosed(length: Option<usize>, kind: TokenKind, rest: &str) -> (TokenKind, usize) {
    match length {
        Some(length) => (kind, length),
        None => (TokenKind::Unclosed, rest.len()),
    }
}

/// The token that starts with `$`: a dollar-quoted string, a parameter, or a single `$`.
fn dollar_token(rest: &str) -> (TokenKind, usize) {
    if let Some(tag) = dollar_tag_length(rest) {
        let close = rest[tag..].find(&rest[..tag]);
        return match close {
            Some(close) => (TokenKind::String, tag + close + tag),
            None => (TokenKind::Unclosed, rest.len()),
        };
    }
    let digits = rest[1..].bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        (TokenKind::Parameter, 1 + digits)
    } else {
        (TokenKind::Other, 1)
    }
}

/// The byte length of the dollar-quote tag at the start of `text`, `$` included on both ends.
/// `None` when `text` starts with no tag.
fn dollar_tag_length(text: &str) -> Option<usize> {
    let body = text.strip_prefix('$')?;
    if body.starts_with('$') {
        return Some(2);
    }
    let first = body.chars().next()?;
    if !is_tag_start(first) {
        return None;
    }
    let name: usize = body
        .chars()
        .take_while(|&character| is_tag_char(character))
        .map(char::len_utf8)
        .sum();
    body[name..].starts_with('$').then_some(name + 2)
}

/// The byte length of a quoted segment that starts with `quote` at the start of `text`, up to and
/// including its closing quote. A doubled quote does not close it. With `escapes`, a backslash hides
/// the character after it. `None` when the segment never closes.
fn quoted_length(text: &str, quote: char, escapes: bool) -> Option<usize> {
    let mut index = quote.len_utf8();
    while let Some(character) = text[index..].chars().next() {
        if escapes && character == '\\' {
            index += 1;
            index += text[index..].chars().next()?.len_utf8();
        } else if character == quote {
            if text[index + quote.len_utf8()..].starts_with(quote) {
                index += 2 * quote.len_utf8();
            } else {
                return Some(index + quote.len_utf8());
            }
        } else {
            index += character.len_utf8();
        }
    }
    None
}

/// The byte length of an escape string whose opening quote is at the start of `text`, with every
/// segment that a line break joins to the one before. `None` when the last segment never closes.
fn escape_string_length(text: &str) -> Option<usize> {
    let mut end = quoted_length(text, '\'', true)?;
    while let Some(next) = continuation_quote(text, end) {
        end = next + quoted_length(&text[next..], '\'', true)?;
    }
    Some(end)
}

/// The index of the quote that continues an escape string that ends at `end`. Between the two
/// quotes there is white space and `--` comments, with at least one line break. `None` when there
/// is no such quote.
fn continuation_quote(text: &str, end: usize) -> Option<usize> {
    let mut index = end;
    let mut line_break = false;
    loop {
        let rest = &text[index..];
        if rest.starts_with("--") {
            index += line_comment_length(rest);
        } else {
            match rest.chars().next() {
                Some(character) if is_ascii_space(character) => {
                    line_break |= character == '\n' || character == '\r';
                    index += 1;
                }
                _ => break,
            }
        }
    }
    (line_break && text[index..].starts_with('\'')).then_some(index)
}

/// The byte length of the comment at the start of `text`, which starts with `--`. It ends before
/// the next LF or CR.
fn line_comment_length(text: &str) -> usize {
    text.find(['\n', '\r']).unwrap_or(text.len())
}

/// The byte length of the nested block comment at the start of `text`, which starts with `/*`.
/// `None` when it never ends.
fn block_comment_length(text: &str) -> Option<usize> {
    let mut depth = 1;
    let mut index = 2;
    while depth > 0 {
        let rest = &text[index..];
        if rest.starts_with("/*") {
            depth += 1;
            index += 2;
        } else if rest.starts_with("*/") {
            depth -= 1;
            index += 2;
        } else {
            index += rest.chars().next()?.len_utf8();
        }
    }
    Some(index)
}

/// The byte length of the word at the start of `text`.
fn word_length(text: &str) -> usize {
    text.chars()
        .take_while(|&character| is_word_char(character))
        .map(char::len_utf8)
        .sum()
}

/// Whether `character` is white space in the SQL sense of rule 1: space, tab, LF, CR, form feed or
/// vertical tab.
fn is_ascii_space(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | '\r' | '\u{0c}' | '\u{0b}')
}

/// Whether a word starts with `character`.
fn is_word_start(character: char) -> bool {
    character.is_ascii_alphabetic() || character == '_' || !character.is_ascii()
}

/// Whether a word goes on with `character`.
fn is_word_char(character: char) -> bool {
    character.is_ascii_alphanumeric()
        || character == '_'
        || character == '$'
        || !character.is_ascii()
}

/// Whether a dollar-quote tag starts with `character`.
fn is_tag_start(character: char) -> bool {
    character.is_ascii_alphabetic() || character == '_' || !character.is_ascii()
}

/// Whether a dollar-quote tag goes on with `character`.
fn is_tag_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_' || !character.is_ascii()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::statement::StatementWords;

    #[test]
    fn shared_cases_split_and_read_the_same_way_on_both_sides() {
        let fixture = include_str!("../../tests/fixtures/sql-statements.json");
        let cases: serde_json::Value = serde_json::from_str(fixture).expect("the fixture is JSON");
        let cases = cases.as_array().expect("the fixture is an array");
        assert!(cases.len() >= 60, "the fixture has its cases");
        for case in cases {
            let name = case["name"].as_str().expect("every case has a name");
            let sql = case["sql"].as_str().expect("every case has sql");
            let actual: Vec<serde_json::Value> = split_statements(sql)
                .iter()
                .map(|statement| {
                    let command = StatementWords::of(statement.text)
                        .command()
                        .map(|command| command.to_ascii_lowercase());
                    serde_json::json!({
                        "text": statement.text,
                        "from": statement.from,
                        "to": statement.to,
                        "command": command,
                    })
                })
                .collect();
            assert_eq!(
                serde_json::Value::Array(actual),
                case["statements"],
                "shared case: {name}"
            );
        }
    }

    #[test]
    fn dollar_tags_have_no_length_limit() {
        // A 200-character tag with non-BMP characters is still a dollar quote,
        // so the semicolon inside it does not split.
        let tag = format!("${}$", "😀".repeat(198));
        let sql = format!("select {tag} a; {tag}; select 2");
        let texts: Vec<&str> = split_statements(&sql)
            .iter()
            .map(|statement| statement.text)
            .collect();
        assert_eq!(
            texts,
            [format!("select {tag} a; {tag}"), "select 2".to_owned()]
        );
    }

    #[test]
    fn parameters_outside_quotes_and_comments() {
        assert!(has_parameters("select * from t where id = $1"));
        assert!(has_parameters("select generate_series($3, $4)"));
        assert!(!has_parameters("select '$1' as price"));
        assert!(!has_parameters("select 1 as \"$2\""));
        assert!(!has_parameters("select $$costs $5$$"));
        assert!(!has_parameters("select $tag$ $1 $tag$"));
        assert!(!has_parameters("select * from orders where id = 1"));
        assert!(!has_parameters("select 1 /* $1 */"));
        assert!(has_parameters("select $1, '$2'"));
    }

    #[test]
    fn an_unclosed_string_has_no_parameter_after_it() {
        assert!(!has_parameters("select 'abc $1"));
    }

    #[test]
    fn only_a_semicolon_that_ends_a_statement_is_a_semicolon_token() {
        let kinds: Vec<TokenKind> = Tokens::new("(;) ; x").map(|token| token.kind).collect();
        assert_eq!(
            kinds,
            [
                TokenKind::OpenParen,
                TokenKind::Other,
                TokenKind::CloseParen,
                TokenKind::Semicolon,
                TokenKind::Word,
            ]
        );
    }

    #[test]
    fn a_long_script_is_read_in_one_pass() {
        let sql = "select 1; ".repeat(100_000);
        let statements = split_statements(&sql);
        assert_eq!(statements.len(), 100_000);
        let last = statements.last().expect("the script has statements");
        assert_eq!(
            (last.text, last.from, last.to),
            ("select 1", 999_990, 999_998)
        );
    }
}
