//! The text that the MCP tools answer with.
//!
//! Every tool answers with one plain text of a limited size: a status line, then one line for each
//! object or row. Rows use PostgreSQL's `COPY` text format. [`Budget`] is the size limit, and only
//! this module can build a [`Text`], so no tool can answer with more than its budget.
//!
//! A value from the database goes through [`escape`] before it becomes part of a line. The data can
//! then never look like another line of the answer.

use std::borrow::Cow;
use std::fmt::Write as _;

use powview_core::admin::foreign_keys::DeleteRule;
use powview_core::admin::introspect::RelationKind;
use powview_core::postgres::Cell;
use powview_core::query::literal::{display_ident, display_name};
pub(super) use powview_core::text::with_separators as number;

/// The most characters of an answer when the caller names no other limit. The densest content that
/// was measured, UUIDs and hashes, takes 1.49 tokens a character, so an answer stays below the
/// 10,000 tokens at which Claude Code warns about a large result.
pub(super) const DEFAULT_CHARS: usize = 6_000;
/// The largest limit a caller can ask for. It keeps an answer below the 25,000 tokens that Claude
/// Code accepts from a tool.
pub(super) const MAX_CHARS: usize = 16_000;
/// The smallest limit a caller can ask for. A status line always fits in it.
pub(super) const MIN_CHARS: usize = 500;
/// The shortest length that a long value is cut to. When the rows do not fit at this length, there
/// are fewer rows instead.
const LONG_VALUE: usize = 200;
/// The share of an answer that one long line always gets: a quarter.
const LINE_SHARE: usize = 4;
/// The most characters of a statement inside a list.
const STATEMENT_CHARS: usize = 120;

/// The answer of a tool. It is never longer than the budget it was built with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Text(String);

impl Text {
    /// The text itself.
    pub(super) fn into_inner(self) -> String {
        self.0
    }
}

/// How many characters an answer may have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Budget(usize);

impl Default for Budget {
    fn default() -> Self {
        Self(DEFAULT_CHARS)
    }
}

impl Budget {
    /// A budget of `chars` characters, within [`MIN_CHARS`] and [`MAX_CHARS`].
    pub(super) fn new(chars: usize) -> Self {
        Self(chars.clamp(MIN_CHARS, MAX_CHARS))
    }

    /// How to see what a cut answer leaves out, for its status line: the ways in `others`, or a
    /// larger answer when the caller can ask for one.
    pub(super) fn more(self, others: &[&str]) -> String {
        let mut ways = others.to_vec();
        if self.0 < MAX_CHARS {
            ways.push("raise max_chars");
        }
        if ways.is_empty() {
            "the rest is too long for one answer".to_owned()
        } else {
            either(&ways)
        }
    }

    /// The count of a list, for its status line: `12 databases`, or `first 3 of 12 databases: ` and
    /// how to see the others. `one` and `many` are the words of [`counted`], and `others` are the
    /// ways of [`Self::more`].
    pub(super) fn listed(
        self,
        shown: usize,
        total: usize,
        (one, many): (&str, &str),
        others: &[&str],
    ) -> String {
        let all = counted(total, one, many);
        if shown == total {
            all
        } else {
            format!("first {} of {all}: {}", number(shown), self.more(others))
        }
    }

    /// The end of the status line of a report: how many of its lines are shown and how to see the
    /// others, or nothing when all of them are shown.
    pub(super) fn lines_note(self, shown: usize, total: usize) -> String {
        if shown == total {
            String::new()
        } else {
            format!("; {}", self.listed(shown, total, ("line", "lines"), &[]))
        }
    }

    /// Whether a status line and all of these lines fit.
    pub(super) fn holds(self, lines: &[String], status: &str) -> bool {
        let lines: usize = lines.iter().map(|line| width(line) + 1).sum();
        width(status) + lines <= self.0
    }

    /// A long text that shares the answer with other lines: cut to one part of `parts`.
    pub(super) fn part(self, text: &str, parts: usize) -> Cow<'_, str> {
        shorten(text, self.0 / parts)
    }

    /// One text, such as a message or a definition. A text that does not fit ends with the number
    /// of characters that were left out.
    pub(super) fn text(self, text: &str) -> Text {
        Text(shorten(text, self.0).into_owned())
    }

    /// A status line and the lines after it.
    ///
    /// When the lines do not fit, the long ones are cut to the same length, which is as large as the
    /// budget allows and at least a quarter of it. When that is not enough, the last lines are left
    /// out. `status` writes the status line for the number of lines that are shown, so it has to say
    /// how many there are and how to see them.
    pub(super) fn lines(self, lines: &[String], status: impl Fn(usize) -> String) -> Text {
        self.block(&[], lines, status)
    }

    /// Like [`Self::lines`], with lines that are always shown between the status and the others,
    /// such as the column names of a table.
    pub(super) fn block(
        self,
        head: &[String],
        lines: &[String],
        status: impl Fn(usize) -> String,
    ) -> Text {
        let widths: Vec<usize> = lines.iter().map(|line| width(line)).collect();
        let above =
            width(&status(lines.len())) + head.iter().map(|line| width(line) + 1).sum::<usize>();
        let longest = widths.iter().copied().max().unwrap_or(0);
        let least = (self.0 / LINE_SHARE).max(LONG_VALUE);
        let limit = self.longest_limit(longest, least, |limit| {
            let lines: usize = widths.iter().map(|width| *width.min(&limit) + 1).sum();
            above + lines <= self.0
        });
        let lines: Vec<Cow<'_, str>> = lines.iter().map(|line| shorten(line, limit)).collect();
        self.fill(head, &lines, status)
    }

    /// The largest length that `fits` when everything longer is cut to it: `longest` when nothing has
    /// to be cut, and never less than `least`, also when that does not fit.
    fn longest_limit(self, longest: usize, least: usize, fits: impl Fn(usize) -> bool) -> usize {
        if fits(longest) {
            return longest;
        }
        // `low` is the largest length that is known to fit, or the shortest one there is.
        let (mut low, mut high) = (least, longest.min(self.0).max(least + 1));
        while high - low > 1 {
            let middle = low + (high - low) / 2;
            if fits(middle) {
                low = middle;
            } else {
                high = middle;
            }
        }
        low
    }

    /// The status, the head, and as many of the lines as fit.
    fn fill(
        self,
        head: &[String],
        lines: &[impl AsRef<str>],
        status: impl Fn(usize) -> String,
    ) -> Text {
        // The characters of the first `n` lines, each with the line break before it.
        let mut used = Vec::with_capacity(lines.len() + 1);
        let mut total: usize = head.iter().map(|line| width(line) + 1).sum();
        used.push(total);
        for line in lines {
            total += width(line.as_ref()) + 1;
            used.push(total);
        }
        let most = used.partition_point(|used| *used <= self.0).max(1) - 1;
        // The status can be longer for another number of lines, so it is measured each time.
        let (shown, first) = (0..=most)
            .rev()
            .map(|shown| (shown, status(shown)))
            .find(|(shown, first)| used[*shown] + width(first) <= self.0)
            .unwrap_or_else(|| (0, status(0)));
        let mut text = first;
        let head = head.iter().map(String::as_str);
        for line in head.chain(lines[..shown].iter().map(AsRef::as_ref)) {
            text.push('\n');
            text.push_str(line);
        }
        self.text(&text)
    }

    /// The rows of a query, as `COPY` writes them, below their column names.
    ///
    /// Rows that fit are written completely. When they do not fit, the long values are cut to the
    /// same length, which is as large as the budget allows and at least [`LONG_VALUE`]. When that
    /// is not enough, the last rows are left out. `status` writes the status line.
    pub(super) fn table<'a>(
        self,
        columns: impl IntoIterator<Item = &'a str>,
        rows: &[Vec<Cell>],
        status: impl Fn(&Shown) -> String,
    ) -> Text {
        let names: Vec<String> = columns
            .into_iter()
            .map(|name| escape(name).into_owned())
            .collect();
        let head = [names.join("\t")];
        let lengths: Vec<Vec<usize>> = rows
            .iter()
            .map(|row| row.iter().map(length).collect())
            .collect();
        let cut_values = |rows: usize, limit: usize| {
            let lengths = lengths[..rows].iter().flatten();
            lengths.filter(|length| **length > limit).count()
        };
        // Whether every row fits when its values are cut to `limit` characters.
        let fits = |limit: usize| {
            let first = status(&Shown {
                rows: rows.len(),
                cut: cut_values(rows.len(), limit),
                limit,
            });
            let mut used = width(&first) + 1 + width(&head[0]);
            rows.iter().zip(&lengths).all(|(row, lengths)| {
                // A line break before the row, and a tab between two values.
                used += row.len().max(1);
                row.iter().zip(lengths).all(|(cell, length)| {
                    used += width(&copy_value(cell, *length, limit));
                    used <= self.0
                })
            })
        };
        let longest = lengths.iter().flatten().copied().max().unwrap_or(0);
        let limit = self.longest_limit(longest, LONG_VALUE, fits);
        let lines: Vec<String> = rows
            .iter()
            .zip(&lengths)
            .map(|(row, lengths)| {
                let values = row.iter().zip(lengths);
                values
                    .map(|(cell, length)| copy_value(cell, *length, limit))
                    .collect::<Vec<_>>()
                    .join("\t")
            })
            .collect();
        self.fill(&head, &lines, |shown| {
            status(&Shown {
                rows: shown,
                cut: cut_values(shown, limit),
                limit,
            })
        })
    }
}

/// What a table shows of its rows, for the status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Shown {
    /// The rows that are shown.
    pub rows: usize,
    /// How many of their values are cut.
    pub cut: usize,
    /// The length that long values are cut to.
    pub limit: usize,
}

impl Shown {
    /// The part of the status line about cut values, or nothing when no value is cut.
    pub(super) fn cut_note(&self) -> String {
        if self.cut == 0 {
            return String::new();
        }
        format!(
            "; {} cut to {} characters, substr() reads more",
            counted(self.cut, "long value", "long values"),
            number(self.limit)
        )
    }
}

/// The number of characters.
fn width(text: &str) -> usize {
    text.chars().count()
}

/// The end of a text of which `count` characters are left out.
fn left_out(count: usize) -> String {
    format!("…[+{} chars]", number(count))
}

/// A text of at most `most` characters, with the number of characters that were left out.
fn shorten(text: &str, most: usize) -> Cow<'_, str> {
    let length = width(text);
    if length <= most {
        return Cow::Borrowed(text);
    }
    // The longest ending that this text can need.
    let kept = most.saturating_sub(width(&left_out(length)));
    let start = first_characters(text, kept);
    Cow::Owned(format!("{start}{}", left_out(length - kept)))
}

/// The first `count` characters of a text, or all of them.
fn first_characters(text: &str, count: usize) -> &str {
    let end = text.char_indices().nth(count);
    end.map_or(text, |(end, _)| &text[..end])
}

/// The number of characters of a value.
fn length(cell: &Cell) -> usize {
    match cell {
        Cell::Null | Cell::Bool(_) => 1,
        Cell::Text(text) => width(text),
    }
}

/// A value of a row, as `COPY` writes it in its text format: `\N` for NULL, and the characters
/// that could end the value or the row escaped. A value of more than `limit` characters is cut
/// there, so that `substr(value, limit + 1)` is the rest of it. `length` is its [`length`].
fn copy_value(cell: &Cell, length: usize, limit: usize) -> Cow<'_, str> {
    match cell {
        Cell::Null => Cow::Borrowed("\\N"),
        Cell::Bool(true) => Cow::Borrowed("t"),
        Cell::Bool(false) => Cow::Borrowed("f"),
        Cell::Text(text) if length <= limit => escape(text),
        Cell::Text(text) => Cow::Owned(format!(
            "{}{}",
            escape(first_characters(text, limit)),
            left_out(length - limit)
        )),
    }
}

/// A text from the database as part of one line.
///
/// Backslashes, tabs and line breaks are written as `COPY` writes them. The other control
/// characters and the line separators of Unicode are written with their number, because a reader
/// can take them for the end of a line too.
pub(super) fn escape(text: &str) -> Cow<'_, str> {
    if !text.chars().any(needs_escape) {
        return Cow::Borrowed(text);
    }
    let mut escaped = String::with_capacity(text.len() + 8);
    for character in text.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            _ if needs_escape(character) => {
                let code = u32::from(character);
                // Writing to a String cannot fail.
                let _ = if code < 0x100 {
                    write!(escaped, "\\x{code:02x}")
                } else {
                    write!(escaped, "\\u{code:04x}")
                };
            }
            _ => escaped.push(character),
        }
    }
    Cow::Owned(escaped)
}

/// Whether a character is written in another way inside a line.
fn needs_escape(character: char) -> bool {
    character == '\\' || character.is_control() || matches!(character, '\u{2028}' | '\u{2029}')
}

/// A row inside a list of other lines, as `COPY` writes it, with each value cut at [`LONG_VALUE`]
/// characters.
pub(super) fn row_line(row: &[Cell]) -> String {
    let values = row
        .iter()
        .map(|cell| copy_value(cell, length(cell), LONG_VALUE));
    values.collect::<Vec<_>>().join("\t")
}

/// A statement inside a list: on one line, and cut at [`STATEMENT_CHARS`] characters.
pub(super) fn statement(sql: &str) -> String {
    let mut words = sql.split_whitespace();
    let mut line = String::new();
    // A statement can be very long, so only the words that can be shown are read.
    while width(&line) <= STATEMENT_CHARS {
        let Some(word) = words.next() else { break };
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    short(&line, STATEMENT_CHARS)
}

/// A value from the database inside a line: cut at `most` characters, then escaped.
pub(super) fn short(text: &str, most: usize) -> String {
    let start = first_characters(text, most);
    let end = if start.len() < text.len() { "…" } else { "" };
    format!("{}{end}", escape(start))
}

/// A table in a line: its name, with its schema only when the schema is not `here`.
pub(super) fn table_ref(schema: &str, name: &str, here: &str) -> String {
    if schema == here {
        escape(&display_ident(name)).into_owned()
    } else {
        escape(&display_name(schema, name)).into_owned()
    }
}

/// Columns of a key in a line: `id`, or `(a, b)` for several columns.
pub(super) fn column_refs(names: &[String]) -> String {
    match names {
        [name] => escape(&display_ident(name)).into_owned(),
        _ => format!("({})", names_list(names)),
    }
}

/// Column names separated by commas, each escaped.
pub(super) fn names_list(names: &[String]) -> String {
    names
        .iter()
        .map(|name| escape(&display_ident(name)).into_owned())
        .collect::<Vec<_>>()
        .join(", ")
}

/// What a delete of the referenced row does. Nothing is written for the default, NO ACTION.
pub(super) fn on_delete(rule: DeleteRule) -> &'static str {
    match rule {
        DeleteRule::NoAction => "",
        DeleteRule::Restrict => " on delete restrict",
        DeleteRule::Cascade => " on delete cascade",
        DeleteRule::SetNull => " on delete set null",
        DeleteRule::SetDefault => " on delete set default",
    }
}

/// The mark of a constraint that PostgreSQL has not checked against the existing rows.
pub(super) fn not_validated(validated: bool) -> &'static str {
    if validated { "" } else { " not validated" }
}

/// A comment behind a line, or nothing when there is none.
pub(super) fn comment(text: Option<&str>) -> String {
    match text {
        None | Some("") => String::new(),
        Some(text) => format!(" -- {}", escape(text)),
    }
}

/// Like [`comment`], for a list of many objects: a long comment is cut at [`LONG_VALUE`] characters,
/// and `describe_object` shows all of it.
pub(super) fn short_comment(text: Option<&str>) -> String {
    match text {
        None | Some("") => String::new(),
        Some(text) => format!(" -- {}", short(text, LONG_VALUE)),
    }
}

/// The word behind the name of a relation that is not an ordinary table.
pub(super) fn kind_word(kind: RelationKind) -> &'static str {
    match kind {
        RelationKind::Table => "",
        RelationKind::PartitionedTable => " partitioned",
        RelationKind::View => " view",
        RelationKind::MaterializedView => " materialized view",
        RelationKind::ForeignTable => " foreign table",
    }
}

/// Several ways to do something: `a`, `a or b`, `a, b or c`.
pub(super) fn either(ways: &[&str]) -> String {
    match ways {
        [] => String::new(),
        [way] => (*way).to_owned(),
        [ways @ .., last] => format!("{} or {last}", ways.join(", ")),
    }
}

/// A number that is not whole, with one digit after the point when it is below 100.
pub(super) fn decimal(value: f64) -> String {
    if value.abs() < 99.95 {
        return format!("{value:.1}");
    }
    // A cast from f64 stops at the largest integer, and no measured number gets near it.
    #[expect(clippy::cast_possible_truncation, reason = "the value is rounded")]
    number(value.round() as i64)
}

/// A share from 0 to 1 as a percentage. A share that is not all is never written as `100%`, and one
/// that is not nothing is never written as `0%`.
pub(super) fn percent(share: f64) -> String {
    let percent = share * 100.0;
    if percent > 0.0 && percent < 1.0 {
        "<1%".to_owned()
    } else if percent < 100.0 && percent > 99.0 {
        ">99%".to_owned()
    } else {
        format!("{percent:.0}%")
    }
}

/// A number of bytes with the largest unit that keeps it above 10, like `pg_size_pretty`.
pub(super) fn size(bytes: i64) -> String {
    let (mut value, mut unit) = (bytes, "bytes");
    for next in ["kB", "MB", "GB", "TB"] {
        if value.abs() < 10 * 1024 {
            break;
        }
        (value, unit) = ((value + 512) / 1024, next);
    }
    format!("{} {unit}", number(value))
}

/// A number and the word for it: `1 row`, `2 rows`.
pub(super) fn counted<N: TryInto<i128> + Copy>(value: N, one: &str, many: &str) -> String {
    let word = if value.try_into().is_ok_and(|value: i128| value == 1) {
        one
    } else {
        many
    };
    format!("{} {word}", number(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str) -> Cell {
        Cell::Text(value.to_owned())
    }

    fn rows_status(shown: &Shown) -> String {
        format!("{} rows{}", shown.rows, shown.cut_note())
    }

    #[test]
    fn rows_that_fit_are_written_as_copy_writes_them() {
        let rows = vec![
            vec![text("1"), Cell::Null, Cell::Bool(true)],
            vec![text("a\tb\nc\\d"), text(""), Cell::Bool(false)],
        ];
        let answer = Budget::default().table(["id", "note", "ok"], &rows, rows_status);
        assert_eq!(
            answer.into_inner(),
            "2 rows\nid\tnote\tok\n1\t\\N\tt\na\\tb\\nc\\\\d\t\tf"
        );
    }

    #[test]
    fn data_cannot_look_like_another_line() {
        let fake = "x\n9 rows\r\u{85}y\u{2028}z\u{2029}\u{1b}[0m";
        let escaped = escape(fake);
        assert_eq!(escaped, "x\\n9 rows\\r\\x85y\\u2028z\\u2029\\x1b[0m");
        let answer = Budget::default()
            .table([fake], &[vec![text(fake)]], rows_status)
            .into_inner();
        assert_eq!(answer.lines().count(), 3);
    }

    #[test]
    fn one_long_value_gets_all_the_room_there_is() {
        let long = "y".repeat(200_000);
        let answer = Budget::default()
            .table(["v"], &[vec![text(&long)]], rows_status)
            .into_inner();
        let length = answer.chars().count();
        assert!((5_900..=6_000).contains(&length), "{length}");
        assert!(answer.starts_with("1 rows; 1 long value cut to 5,"));
        assert!(answer.ends_with(" chars]"), "{}", &answer[5_800..]);
    }

    #[test]
    fn long_values_are_cut_before_rows_are_left_out() {
        let rows: Vec<Vec<Cell>> = (0..10)
            .map(|id| vec![text(&id.to_string()), text(&"z".repeat(5_000))])
            .collect();
        let answer = Budget::default()
            .table(["id", "v"], &rows, rows_status)
            .into_inner();
        assert!(answer.starts_with("10 rows; 10 long values cut to "));
        assert!(answer.chars().count() > 5_900);

        let rows: Vec<Vec<Cell>> = (0..100)
            .map(|id| vec![text(&id.to_string()), text(&"z".repeat(5_000))])
            .collect();
        let answer = Budget::default()
            .table(["id", "v"], &rows, rows_status)
            .into_inner();
        let shown = answer.lines().count() - 2;
        assert!(shown > 20 && shown < 100, "{shown}");
        assert!(
            answer.starts_with(&format!(
                "{shown} rows; {shown} long values cut to 200 characters"
            )),
            "{}",
            &answer[..80]
        );
        assert!(answer.chars().count() <= 6_000);
    }

    #[test]
    fn no_answer_is_longer_than_its_budget() {
        let wide: Vec<String> = (0..300).map(|index| format!("column_{index}")).collect();
        let rows = vec![vec![text(&"w".repeat(900)); 300]; 50];
        for chars in [MIN_CHARS, 777, 6_000, MAX_CHARS] {
            let budget = Budget::new(chars);
            let table = budget.table(wide.iter().map(String::as_str), &rows, rows_status);
            assert!(table.into_inner().chars().count() <= chars);
            let lines: Vec<String> = (0..5_000).map(|index| format!("line {index}")).collect();
            let answer = budget.lines(&lines, |shown| {
                format!(
                    "first {shown} of {}: {}",
                    lines.len(),
                    "n".repeat(shown % 7)
                )
            });
            let answer = answer.into_inner();
            assert!(answer.chars().count() <= chars);
            assert!(answer.lines().count() > 10);
            assert!(
                budget
                    .text(&"é".repeat(50_000))
                    .into_inner()
                    .chars()
                    .count()
                    <= chars
            );
        }
        assert_eq!(Budget::new(0), Budget(MIN_CHARS));
        assert_eq!(Budget::new(1_000_000), Budget(MAX_CHARS));
    }

    #[test]
    fn all_lines_are_shown_when_they_fit_exactly() {
        let lines = vec!["a".repeat(100); 5];
        // 5 lines with their line breaks are 505 characters, and the status is 4 more.
        let answer = Budget::new(509).lines(&lines, |shown| format!("ok {shown}"));
        assert_eq!(answer.into_inner().lines().count(), 6);
        let answer = Budget::new(508).lines(&lines, |shown| format!("ok {shown}"));
        assert_eq!(answer.into_inner().lines().count(), 5);
    }

    #[test]
    fn one_long_line_does_not_hide_the_lines_after_it() {
        let mut lines = vec!["short".to_owned(); 20];
        lines[1] = "c".repeat(50_000);
        let budget = Budget::default();
        let status = |shown: usize| format!("report{}", budget.lines_note(shown, 20));
        let answer = budget.lines(&lines, status).into_inner();
        // Everything else fits, so the long line gets the rest of the answer.
        assert!(answer.starts_with("report\nshort\nccc"), "{answer}");
        assert_eq!(answer.lines().count(), 21);
        let length = answer.chars().count();
        assert!((5_900..=6_000).contains(&length), "{length}");

        // Many lines that do not fit in any case: the long one gets a quarter.
        let mut lines = vec!["short".to_owned(); 5_000];
        lines[1] = "c".repeat(50_000);
        let answer = budget
            .lines(&lines, |shown| {
                budget.listed(shown, 5_000, ("line", "lines"), &[])
            })
            .into_inner();
        assert!(answer.starts_with("first "), "{answer}");
        assert!(answer.lines().count() > 700, "{}", answer.lines().count());
        let long = answer.lines().nth(2).expect("the long line");
        assert_eq!(long.chars().count(), 1_500);
        assert!(long.ends_with(" chars]"), "{long}");
    }

    #[test]
    fn a_cut_list_says_how_to_see_the_rest() {
        let words = ("table", "tables");
        let budget = Budget::default();
        assert_eq!(budget.listed(3, 3, words, &["name a schema"]), "3 tables");
        assert_eq!(
            budget.listed(1_000, 2_000, words, &[]),
            "first 1,000 of 2,000 tables: raise max_chars"
        );
        assert_eq!(
            budget.listed(1, 2, words, &["name a schema", "use search_objects"]),
            "first 1 of 2 tables: name a schema, use search_objects or raise max_chars"
        );
        // A caller that already has the largest answer is not told to raise it.
        let largest = Budget::new(MAX_CHARS);
        assert_eq!(
            largest.listed(1, 2, words, &["name a schema"]),
            "first 1 of 2 tables: name a schema"
        );
        assert_eq!(
            largest.lines_note(1, 2),
            "; first 1 of 2 lines: the rest is too long for one answer"
        );
        assert_eq!(largest.lines_note(2, 2), "");
    }

    #[test]
    fn a_short_value_is_cut_before_it_is_escaped() {
        assert_eq!(short("a\nb", 3), "a\\nb");
        assert_eq!(short("ab\ncd", 3), "ab\\n…");
        assert_eq!(short("abc", 3), "abc");
    }

    #[test]
    fn a_statement_is_one_short_line() {
        assert_eq!(statement("SELECT 1\n  FROM\tt"), "SELECT 1 FROM t");
        let long = statement(&format!("SELECT {}", "column_name, ".repeat(100_000)));
        assert_eq!(long.chars().count(), STATEMENT_CHARS + 1);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn a_share_is_never_rounded_to_all_or_nothing() {
        let written = [0.0, 0.004, 0.13, 0.996, 1.0].map(percent);
        assert_eq!(written, ["0%", "<1%", "13%", ">99%", "100%"]);
    }

    #[test]
    fn measured_numbers_are_short() {
        let written = [0.04, 12.34, 99.94, 99.96, 1234.5].map(decimal);
        assert_eq!(written, ["0.0", "12.3", "99.9", "100", "1,235"]);
        let sizes = [0, 10_239, 10_240, 8_675_309, 20_000_000_000].map(size);
        assert_eq!(
            sizes,
            ["0 bytes", "10,239 bytes", "10 kB", "8,472 kB", "19 GB"]
        );
    }

    #[test]
    fn a_count_has_its_word_in_one_or_many() {
        assert_eq!(counted(1_u64, "row", "rows"), "1 row");
        assert_eq!(counted(20_000_i64, "row", "rows"), "20,000 rows");
    }
}
