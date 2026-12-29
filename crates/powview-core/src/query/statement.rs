//! Rules about the words of one statement. Each rule reads the tokens of [`crate::query::sql`] and
//! never the characters of the text.

use crate::query::sql::{Token, TokenKind, Tokens};

/// A token with the depth of parentheses it stands at. A word sits at the depth of its group; an
/// opening parenthesis has the depth outside it, and a closing one the depth after it.
#[derive(Debug, Clone, Copy)]
struct Item<'a> {
    kind: TokenKind,
    text: &'a str,
    depth: usize,
}

/// The tokens of one statement, with their depths. Build it with [`StatementWords::of`].
#[derive(Debug)]
pub(crate) struct StatementWords<'a> {
    items: Vec<Item<'a>>,
}

impl<'a> StatementWords<'a> {
    /// The tokens of `text`, the text of one statement as [`crate::query::sql::split_statements`]
    /// gives it.
    pub(crate) fn of(text: &'a str) -> Self {
        let mut depth = 0;
        let mut items = Vec::new();
        for token in Tokens::new(text) {
            let Token {
                kind,
                text: token_text,
                ..
            } = token;
            match kind {
                TokenKind::OpenParen => {
                    items.push(Item {
                        kind,
                        text: token_text,
                        depth,
                    });
                    depth += 1;
                }
                TokenKind::CloseParen => {
                    depth = depth.saturating_sub(1);
                    items.push(Item {
                        kind,
                        text: token_text,
                        depth,
                    });
                }
                _ => items.push(Item {
                    kind,
                    text: token_text,
                    depth,
                }),
            }
        }
        Self { items }
    }

    /// The command: the first token after any opening parentheses, when that token is a word.
    pub(crate) fn command(&self) -> Option<&'a str> {
        self.command_item().map(|item| item.text)
    }

    /// Whether the command is one of `commands`, compared without case. `commands` are lower case.
    pub(crate) fn command_is(&self, commands: &[&str]) -> bool {
        self.command()
            .is_some_and(|command| is_one_of(command, commands))
    }

    /// Whether the statement ends or nests the transaction: BEGIN, START, COMMIT, END, ROLLBACK,
    /// ABORT, SAVEPOINT, RELEASE, or PREPARE TRANSACTION.
    pub(crate) fn controls_transaction(&self) -> bool {
        match self.command() {
            Some(command) if is_one_of(command, &TRANSACTION_COMMANDS) => true,
            Some(command) if command.eq_ignore_ascii_case("prepare") => self
                .after_command()
                .first()
                .is_some_and(|word| word.eq_ignore_ascii_case("transaction")),
            _ => false,
        }
    }

    /// Whether a `SET` changes the mode of the transaction: `SET [LOCAL | SESSION] TRANSACTION`, or
    /// `SET [LOCAL | SESSION] SESSION CHARACTERISTICS`.
    pub(crate) fn sets_transaction_mode(&self) -> bool {
        if !self.command_is(&["set"]) {
            return false;
        }
        let words = self.after_command();
        let without_scope = match words.as_slice() {
            [first, rest @ ..] if is_one_of(first, &["local", "session"]) => rest,
            _ => words.as_slice(),
        };
        is_transaction_mode(&words) || is_transaction_mode(without_scope)
    }

    /// Whether the statement is a `CREATE INDEX` or a `CREATE UNIQUE INDEX`.
    pub(crate) fn creates_index(&self) -> bool {
        if !self.command_is(&["create"]) {
            return false;
        }
        match self.after_command().as_slice() {
            [first, second, ..] if first.eq_ignore_ascii_case("unique") => {
                second.eq_ignore_ascii_case("index")
            }
            [first, ..] => first.eq_ignore_ascii_case("index"),
            [] => false,
        }
    }

    /// Whether a `COPY` talks to the client over the copy protocol: outside parentheses, the word
    /// `FROM` or `TO` is directly followed by the word `STDIN` or `STDOUT`.
    pub(crate) fn uses_copy_protocol(&self) -> bool {
        if !self.command_is(&["copy"]) {
            return false;
        }
        let Some(depth) = self.command_item().map(|item| item.depth) else {
            return false;
        };
        self.items.windows(2).any(|pair| {
            let [first, next] = pair else {
                return false;
            };
            first.kind == TokenKind::Word
                && first.depth == depth
                && is_one_of(first.text, &["from", "to"])
                && next.kind == TokenKind::Word
                && is_one_of(next.text, &["stdin", "stdout"])
        })
    }

    /// The first token after any opening parentheses, when it is a word.
    fn command_item(&self) -> Option<Item<'a>> {
        let first = self
            .items
            .iter()
            .find(|item| item.kind != TokenKind::OpenParen)?;
        (first.kind == TokenKind::Word).then_some(*first)
    }

    /// The words at the command's depth after the command.
    fn after_command(&self) -> Vec<&'a str> {
        match self.command_item() {
            Some(command) => self.words_at(command.depth).into_iter().skip(1).collect(),
            None => Vec::new(),
        }
    }

    /// The words at `depth`, in order.
    fn words_at(&self, depth: usize) -> Vec<&'a str> {
        self.items
            .iter()
            .filter(|item| item.kind == TokenKind::Word && item.depth == depth)
            .map(|item| item.text)
            .collect()
    }
}

/// Commands that control the transaction.
const TRANSACTION_COMMANDS: [&str; 8] = [
    "begin",
    "start",
    "commit",
    "end",
    "rollback",
    "abort",
    "savepoint",
    "release",
];

/// Whether `word` is one of `list`, compared without case.
fn is_one_of(word: &str, list: &[&str]) -> bool {
    list.iter().any(|item| word.eq_ignore_ascii_case(item))
}

/// Whether `words` start with `TRANSACTION`, or with `SESSION CHARACTERISTICS`.
fn is_transaction_mode(words: &[&str]) -> bool {
    match words {
        [first, ..] if first.eq_ignore_ascii_case("transaction") => true,
        [first, second, ..] => {
            first.eq_ignore_ascii_case("session") && second.eq_ignore_ascii_case("characteristics")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(sql: &str) -> StatementWords<'_> {
        StatementWords::of(sql)
    }

    #[test]
    fn command_skips_parentheses_and_is_a_word() {
        assert_eq!(
            words("(select 1) union (select 2)").command(),
            Some("select")
        );
        assert_eq!(words("((SELECT 1))").command(), Some("SELECT"));
        assert_eq!(words("1 + 2").command(), None);
        assert_eq!(words("'a' ; x").command(), None);
        assert_eq!(words("\"t\"").command(), None);
        assert_eq!(words("").command(), None);
        assert_eq!(words("-- note\nCOPY t FROM STDIN").command(), Some("COPY"));
        assert_eq!(words("/* a */ SeLeCt 1").command(), Some("SeLeCt"));
    }

    #[test]
    fn command_is_compared_without_case() {
        assert!(words("Explain select 1").command_is(&["explain"]));
        assert!(!words("explain_x select 1").command_is(&["explain"]));
        assert!(!words("select explain").command_is(&["explain"]));
    }

    #[test]
    fn transaction_control_commands() {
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
            "-- note\n  Commit",
            "(commit)",
            "/* c */ commit",
        ] {
            assert!(words(sql).controls_transaction(), "{sql}");
        }
        for sql in [
            "select 1",
            "prepare p as select 1",
            "set transaction read write",
            "set search_path = public",
            "values (1)",
            "commit_log select 1",
            "",
        ] {
            assert!(!words(sql).controls_transaction(), "{sql}");
        }
    }

    #[test]
    fn transaction_mode_settings() {
        for sql in [
            "set transaction read write",
            "SET LOCAL TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            "SET SESSION TRANSACTION READ ONLY",
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
            "SET /* x */ TRANSACTION READ ONLY",
        ] {
            assert!(words(sql).sets_transaction_mode(), "{sql}");
        }
        for sql in [
            "set search_path = public",
            "set session authorization bob",
            "set transaction_read_only = off",
            "set local",
            "select 1",
            "set transaction_read_only to on",
        ] {
            assert!(!words(sql).sets_transaction_mode(), "{sql}");
        }
    }

    #[test]
    fn an_index_is_created_with_or_without_unique() {
        for sql in [
            "create index on t (a)",
            "CREATE UNIQUE INDEX i ON t (a)",
            "-- faster orders\nCREATE /* new */ INDEX ON orders (customer_id)",
        ] {
            assert!(words(sql).creates_index(), "{sql}");
        }
        for sql in [
            "create table index_of_things (a int)",
            "create unique",
            "create",
            "drop index i",
            "select 'create index'",
        ] {
            assert!(!words(sql).creates_index(), "{sql}");
        }
    }

    #[test]
    fn copy_protocol_is_stdin_or_stdout_after_from_or_to_outside_parentheses() {
        for sql in [
            "copy t from stdin",
            "COPY t TO STDOUT;",
            "copy t (a) from stdin with (format csv)",
            "copy (select 1) to stdout",
            "/* c */ copy t from stdin",
            "copy t to /* c */ stdout",
            "COPY t FROM STDIN",
            "-- note\nCOPY t FROM STDIN",
            "copy t to stdout with (format csv)",
        ] {
            assert!(words(sql).uses_copy_protocol(), "{sql}");
        }
        for sql in [
            "copy t from '/tmp/x.csv'",
            "COPY t FROM '/tmp/stdin'",
            "copy t to '/tmp/stdout.csv'",
            "COPY stdin FROM '/x'",
            "COPY (SELECT * FROM stdin) TO '/x'",
            "copy_with_stdin",
            "select 'copy t from stdin'",
            "copy t from stdin_file",
            "copy t from program 'cat' stdin",
            "select 1 from stdin",
        ] {
            assert!(!words(sql).uses_copy_protocol(), "{sql}");
        }
    }
}
