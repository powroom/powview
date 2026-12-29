//! `list_activity`: what the server does right now.

use powview_core::admin::activity::{ACTIVITY_LIMIT, ActivityRow, list_activity};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, MaxChars};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Text, counted, decimal, escape, number, statement};

/// The arguments of `list_activity`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListActivityArgs {
    connection: ConnectionArg,
    max_chars: Option<MaxChars>,
}

/// The state that PostgreSQL reports for a session that is between statements.
const IDLE: &str = "idle";
/// The query text that PostgreSQL reports for a session of another role that the role may not see.
const INSUFFICIENT_PRIVILEGE: &str = "<insufficient privilege>";

#[tool_router(router = list_activity_router, vis = "pub(super)")]
impl McpServer {
    /// Show what the server is doing right now: running queries, open transactions, and which session blocks which.
    #[tool(annotations(
        title = "Show activity",
        read_only_hint = true,
        open_world_hint = false
    ))]
    async fn list_activity(
        &self,
        caller: Caller,
        Parameters(args): Parameters<ListActivityArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let rows = self
                .read(&caller, &args.connection, None, async |connection| {
                    list_activity(connection, None).await
                })
                .await?;
            Ok(activity_text(budget, &rows))
        })
        .await
    }
}

/// The sessions with their blocking, the busy ones first, with a count of the others.
///
/// Idle sessions and sessions that the role may not see are only counted. The lines are ordered: the
/// sessions that block others, then those that wait, then the longest running ones.
fn activity_text(budget: Budget, rows: &[ActivityRow]) -> Text {
    let mut busy = Busy::default();
    let mut shown: Vec<(&ActivityRow, Vec<i32>)> = Vec::new();
    for row in rows {
        if is_invisible(row) {
            busy.invisible += 1;
        } else if row.state.as_deref() == Some(IDLE) {
            busy.idle += 1;
            busy.own_idle += usize::from(row.is_powview);
        } else if row.blocked_by.is_empty() {
            if row
                .state
                .as_deref()
                .is_some_and(|state| state.starts_with("idle in transaction"))
            {
                busy.transactions += 1;
            } else {
                busy.running += 1;
            }
            shown.push((row, blocked_pids(rows, row.pid)));
        } else {
            busy.waiting += 1;
            shown.push((row, blocked_pids(rows, row.pid)));
        }
    }

    // A session that blocks others sorts first (`false` sorts before `true`), then a session
    // that waits, then the longest running one.
    shown.sort_by(|(left, left_blocks), (right, right_blocks)| {
        left_blocks
            .is_empty()
            .cmp(&right_blocks.is_empty())
            .then(left.blocked_by.is_empty().cmp(&right.blocked_by.is_empty()))
            .then(
                right
                    .duration_ms
                    .unwrap_or(f64::MIN)
                    .total_cmp(&left.duration_ms.unwrap_or(f64::MIN)),
            )
    });
    let lines: Vec<String> = shown
        .iter()
        .map(|(row, blocks)| activity_line(row, blocks))
        .collect();

    let truncated = if rows.len() >= ACTIVITY_LIMIT {
        format!("only the first {ACTIVITY_LIMIT} sessions are counted: ")
    } else {
        String::new()
    };
    budget.lines(&lines, |shown| {
        let note = budget.lines_note(shown, lines.len());
        format!("{truncated}{}{note}", busy.summary())
    })
}

/// The counts of the sessions that are not listed one by one.
#[derive(Debug, Default)]
struct Busy {
    /// Sessions that run a statement.
    running: usize,
    /// Sessions that wait for a lock held by another session.
    waiting: usize,
    /// Sessions that are in a transaction and do nothing.
    transactions: usize,
    /// Idle sessions, pow/view's own included.
    idle: usize,
    /// The idle sessions of pow/view.
    own_idle: usize,
    /// Sessions whose state the role may not see.
    invisible: usize,
}

impl Busy {
    /// The status line about the sessions.
    fn summary(&self) -> String {
        let mut busy = Vec::new();
        if self.running > 0 {
            busy.push(format!("{} running", number(self.running)));
        }
        if self.transactions > 0 {
            busy.push(format!(
                "{} idle in a transaction",
                number(self.transactions)
            ));
        }
        if self.waiting > 0 {
            busy.push(format!("{} waiting for a lock", number(self.waiting)));
        }
        let busy = if busy.is_empty() {
            "no running sessions".to_owned()
        } else {
            busy.join(", ")
        };
        let idle = if self.idle == 0 {
            "no idle sessions".to_owned()
        } else {
            let own = if self.own_idle > 0 {
                format!(" ({} of them pow/view)", number(self.own_idle))
            } else {
                String::new()
            };
            format!(
                "{}{own}",
                counted(self.idle, "idle session", "idle sessions")
            )
        };
        let invisible = if self.invisible > 0 {
            format!(
                "; {} not visible to this role",
                counted(self.invisible, "session", "sessions")
            )
        } else {
            String::new()
        };
        format!("{busy}; {idle}{invisible}")
    }
}

/// Whether the role may not see a session: its state is unknown, or its query is hidden.
fn is_invisible(row: &ActivityRow) -> bool {
    row.state.is_none() || row.query == INSUFFICIENT_PRIVILEGE
}

/// The process ids of the sessions that wait for the session `pid`, in the order of the rows.
fn blocked_pids(rows: &[ActivityRow], pid: i32) -> Vec<i32> {
    rows.iter()
        .filter(|row| row.blocked_by.contains(&pid))
        .map(|row| row.pid)
        .collect()
}

/// One session: its process id, its state and duration, what it waits for and blocks, who runs it,
/// and its statement.
fn activity_line(row: &ActivityRow, blocks: &[i32]) -> String {
    let state = row.state.as_deref().unwrap_or_default();
    let running = state == "active";
    let verb = match state {
        "active" => "running",
        "idle in transaction" => "idle in a transaction",
        other => other,
    };
    let mut head = format!("pid {} {verb}", row.pid);
    if let Some(milliseconds) = row.duration_ms {
        if running {
            head.push_str(&format!(" {}", duration(milliseconds)));
        } else {
            head.push_str(&format!(" for {}", duration(milliseconds)));
        }
    }
    if !row.blocked_by.is_empty() {
        head.push_str(&format!(", waits for {}", pids(&row.blocked_by)));
        if let Some(wait) = wait_event(row) {
            head.push_str(&format!(" ({wait})"));
        }
    }
    if !blocks.is_empty() {
        head.push_str(&format!(", blocks {}", pids(blocks)));
    }

    let session = session(row);
    let sql = statement(&row.query);
    let tail = match (session.is_empty(), sql.is_empty()) {
        (true, true) => String::new(),
        (true, false) => sql,
        (false, true) => session,
        (false, false) if running => format!("{session} {sql}"),
        (false, false) => format!("{session}, last: {sql}"),
    };
    if tail.is_empty() {
        head
    } else {
        format!("{head}: {tail}")
    }
}

/// The user, the database and the application name of a session.
fn session(row: &ActivityRow) -> String {
    let who = match (&row.usename, &row.datname) {
        (Some(user), Some(database)) => format!("{user}@{database}"),
        (Some(user), None) => user.clone(),
        (None, Some(database)) => database.clone(),
        (None, None) => String::new(),
    };
    let application = row
        .application_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .map(|name| format!("\"{}\"", escape(name)));
    [Some(escape(&who).into_owned()), application]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// What a session waits for, such as `Lock: transactionid`.
fn wait_event(row: &ActivityRow) -> Option<String> {
    match (&row.wait_event_type, &row.wait_event) {
        (Some(kind), Some(event)) => Some(format!("{}: {}", escape(kind), escape(event))),
        (Some(kind), None) => Some(escape(kind).into_owned()),
        (None, Some(event)) => Some(escape(event).into_owned()),
        (None, None) => None,
    }
}

/// Process ids: `pid 4650`, or `pids 4650, 4651` when there are more.
fn pids(ids: &[i32]) -> String {
    let list: Vec<String> = ids.iter().map(i32::to_string).collect();
    let word = if ids.len() == 1 { "pid" } else { "pids" };
    format!("{word} {}", list.join(", "))
}

/// A duration as a short phrase: `120 ms`, `4.2 s`, `5 min`, `3 h`. Minutes and hours are rounded
/// down.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a duration of a session is far below the range of i64"
)]
fn duration(milliseconds: f64) -> String {
    if milliseconds < 1_000.0 {
        format!("{} ms", number(milliseconds.round() as i64))
    } else if milliseconds < 60_000.0 {
        format!("{} s", decimal(milliseconds / 1_000.0))
    } else if milliseconds < 3_600_000.0 {
        format!("{} min", number((milliseconds / 60_000.0) as i64))
    } else {
        format!("{} h", number((milliseconds / 3_600_000.0) as i64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session_row(pid: i32, state: &str) -> ActivityRow {
        ActivityRow {
            pid,
            datname: Some("shop".to_owned()),
            usename: Some("app".to_owned()),
            application_name: Some("web".to_owned()),
            client_addr: None,
            state: Some(state.to_owned()),
            wait_event_type: None,
            wait_event: None,
            backend_start: None,
            xact_start: None,
            query_start: None,
            state_change: None,
            query: String::new(),
            duration_ms: None,
            blocked_by: Vec::new(),
            is_powview: false,
        }
    }

    #[test]
    fn durations_are_short_and_rounded_down_for_minutes_and_hours() {
        let written = [120.0, 4_249.0, 45_000.0, 300_000.0, 10_800_000.0].map(duration);
        assert_eq!(written, ["120 ms", "4.2 s", "45.0 s", "5 min", "3 h"]);
        assert_eq!(duration(5_400_000.0), "1 h");
    }

    #[test]
    fn blockers_come_first_and_sessions_that_are_idle_or_hidden_are_only_counted() {
        let mut blocker = session_row(10, "idle in transaction");
        blocker.duration_ms = Some(300_000.0);
        blocker.query = "SELECT * FROM orders".to_owned();
        blocker.application_name = Some("psql".to_owned());

        let mut waiter = session_row(11, "active");
        waiter.blocked_by = vec![10];
        waiter.wait_event_type = Some("Lock".to_owned());
        waiter.wait_event = Some("transactionid".to_owned());
        waiter.duration_ms = Some(4_200.0);
        waiter.query = "UPDATE orders SET status = 'paid' WHERE id = 1".to_owned();

        let mut long = session_row(15, "active");
        long.duration_ms = Some(10_800_000.0);
        long.query = "SELECT pg_sleep(10000)".to_owned();

        let idle = session_row(12, "idle");

        let mut own = session_row(13, "idle");
        own.is_powview = true;

        let mut own_running = session_row(14, "active");
        own_running.is_powview = true;
        own_running.application_name = Some("pow/view".to_owned());
        own_running.duration_ms = Some(12.0);
        own_running.query = "SELECT 1".to_owned();

        let mut hidden = session_row(16, "active");
        hidden.state = None;

        let mut hidden_query = session_row(17, "idle");
        hidden_query.query = INSUFFICIENT_PRIVILEGE.to_owned();

        let rows = [
            waiter,
            long,
            idle,
            blocker,
            own,
            own_running,
            hidden,
            hidden_query,
        ];
        let text = activity_text(Budget::default(), &rows).into_inner();
        assert_eq!(
            text,
            "2 running, 1 idle in a transaction, 1 waiting for a lock; \
             2 idle sessions (1 of them pow/view); 2 sessions not visible to this role\n\
             pid 10 idle in a transaction for 5 min, blocks pid 11: app@shop \"psql\", last: SELECT * FROM orders\n\
             pid 11 running 4.2 s, waits for pid 10 (Lock: transactionid): app@shop \"web\" UPDATE orders SET status = 'paid' WHERE id = 1\n\
             pid 15 running 3 h: app@shop \"web\" SELECT pg_sleep(10000)\n\
             pid 14 running 12 ms: app@shop \"pow/view\" SELECT 1"
        );
    }

    #[test]
    fn a_value_with_a_line_break_stays_on_one_line() {
        let mut row = session_row(20, "active");
        row.application_name = Some("odd\napp".to_owned());
        row.query = "SELECT 'a\nb'".to_owned();
        row.duration_ms = Some(5.0);
        let text = activity_text(Budget::default(), &[row]).into_inner();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.contains("\"odd\\napp\" SELECT 'a b'"), "{text}");
    }

    #[test]
    fn a_session_with_nothing_to_show_is_a_running_pid() {
        let mut row = session_row(21, "active");
        row.application_name = None;
        row.usename = None;
        row.datname = None;
        row.duration_ms = Some(1.0);
        let text = activity_text(Budget::default(), &[row]).into_inner();
        assert_eq!(text, "1 running; no idle sessions\npid 21 running 1 ms");
    }
}
