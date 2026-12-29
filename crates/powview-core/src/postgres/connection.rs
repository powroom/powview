//! One connection to PostgreSQL and the messages that go over it.

use std::fmt;
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use bytes::{Buf, BytesMut};
use fallible_iterator::FallibleIterator;
use futures_util::FutureExt;
use postgres_protocol::authentication::md5_hash;
use postgres_protocol::authentication::sasl::{self, ChannelBinding, ScramSha256};
use postgres_protocol::message::backend::{AuthenticationSaslBody, DataRowBody, Message};
use postgres_protocol::message::frontend;
use postgres_types::{Format, IsNull, ToSql, Type};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio_util::io::poll_read_buf;
use tokio_util::task::TaskTracker;

use super::connect::{ConnectOptions, Connector, Socket};
use super::error::{ConnectError, PgError, ServerMessage};
use super::row::{Cell, Column, Row};

/// The `application_name` of every connection of pow/view. Sessions that carry it are pow/view's own.
pub const APPLICATION_NAME: &str = "powview";

/// How much one read from the socket may bring.
const READ_SIZE: usize = 64 * 1024;

/// How many notices are kept. A function can raise one for every row of a large table.
const MAX_NOTICES: usize = 1000;

/// Whether a transaction is open, as PostgreSQL reports it after every request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionStatus {
    /// No transaction is open.
    Idle,
    /// A transaction is open.
    Open,
    /// A statement in the open transaction failed: only a rollback works now.
    Failed,
}

/// A statement with the values of its parameters. Each value has the type that the statement
/// expects for it.
#[derive(Clone, Copy)]
pub struct Query<'a> {
    /// The statement. PostgreSQL refuses more than one.
    pub sql: &'a str,
    /// The values of `$1`, `$2`, ...
    pub params: &'a [(&'a (dyn ToSql + Sync), Type)],
}

impl<'a> From<&'a str> for Query<'a> {
    fn from(sql: &'a str) -> Self {
        Self { sql, params: &[] }
    }
}

impl<'a> From<&'a String> for Query<'a> {
    fn from(sql: &'a String) -> Self {
        Self::from(sql.as_str())
    }
}

/// The answer to a statement, with its values as text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Answer {
    /// The columns. `None` when the statement returns no rows.
    pub columns: Option<Vec<Column>>,
    /// The rows, up to the limit.
    pub rows: Vec<Vec<Cell>>,
    /// Whether there are more rows than the limit.
    pub truncated: bool,
    /// PostgreSQL's command tag, for example `INSERT 0 3`. `None` for an empty statement, and when
    /// the rows were cut off.
    pub tag: Option<String>,
}

/// What PostgreSQL said besides the answers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Notices {
    /// The first notices, in order.
    pub messages: Vec<ServerMessage>,
    /// How many more there were.
    pub left_out: usize,
}

/// A signed-in connection.
///
/// Dropping a request before its end, for example with a timeout, leaves the rest of its answer
/// unread. [`super::PooledConnection`] closes such a connection and stops the statement.
pub struct Connection {
    socket: Box<dyn Socket>,
    connector: Connector,
    process_id: i32,
    secret_key: i32,
    server_version: u32,
    /// The version text that the server sent at sign-in, such as `17.2 (Debian 17.2-1)`.
    server_version_text: String,
    /// What arrived and was not read yet.
    input: BytesMut,
    /// What was not sent yet.
    output: BytesMut,
    /// Requests whose answer was not read to its end.
    unanswered: usize,
    transaction: TransactionStatus,
    /// Whether statements of the user ran, which can leave settings, temporary tables, prepared
    /// statements and locks behind.
    used: bool,
    notices: Notices,
}

impl fmt::Debug for Connection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Connection")
            .field("options", self.connector.options())
            .field("process_id", &self.process_id)
            .field("unanswered", &self.unanswered)
            .field("transaction", &self.transaction)
            .finish_non_exhaustive()
    }
}

/// A part of the answer to a request.
enum Part {
    Columns(Vec<Column>),
    Row(DataRowBody),
    /// The rows end here because of the limit.
    Suspended,
    /// The command tag.
    Complete(String),
}

impl Connection {
    /// Signs in on an open socket.
    pub(super) async fn sign_in(
        socket: Box<dyn Socket>,
        binding: Option<ChannelBinding>,
        connector: &Connector,
    ) -> Result<Self, ConnectError> {
        let options = connector.options();
        let mut connection = Self {
            socket,
            connector: connector.clone(),
            process_id: 0,
            secret_key: 0,
            server_version: 0,
            server_version_text: String::new(),
            input: BytesMut::new(),
            output: BytesMut::new(),
            unanswered: 0,
            transaction: TransactionStatus::Idle,
            used: false,
            notices: Notices::default(),
        };
        let mut parameters = vec![
            ("client_encoding", "UTF8"),
            ("user", options.user.as_str()),
            ("database", options.database.as_str()),
            ("application_name", APPLICATION_NAME),
        ];
        if options.read_only {
            parameters.push(("options", "-c default_transaction_read_only=on"));
        }
        frontend::startup_message(parameters, &mut connection.output)?;
        let mut binding = Some(binding);
        loop {
            match connection.receive().await? {
                Message::AuthenticationOk => {}
                Message::AuthenticationCleartextPassword => {
                    let password = password(options)?;
                    frontend::password_message(password.as_bytes(), &mut connection.output)?;
                }
                Message::AuthenticationMd5Password(body) => {
                    let password = password(options)?;
                    let hash = md5_hash(options.user.as_bytes(), password.as_bytes(), body.salt());
                    frontend::password_message(hash.as_bytes(), &mut connection.output)?;
                }
                Message::AuthenticationSasl(body) => {
                    let binding = binding.take().ok_or_else(unexpected)?;
                    connection
                        .sign_in_with_scram(&body, password(options)?, binding)
                        .await?;
                }
                Message::AuthenticationKerberosV5
                | Message::AuthenticationGss
                | Message::AuthenticationSspi
                | Message::AuthenticationScmCredential => return Err(ConnectError::SignInMethod),
                Message::BackendKeyData(body) => {
                    connection.process_id = body.process_id();
                    connection.secret_key = body.secret_key();
                }
                // The version decides which columns our queries may use.
                Message::ReadyForQuery(_) if connection.server_version == 0 => {
                    return Err(unexpected().into());
                }
                Message::ReadyForQuery(_) => return Ok(connection),
                Message::ErrorResponse(body) => {
                    return Err(ServerMessage::read(body.fields())?.into());
                }
                _ => return Err(unexpected().into()),
            }
        }
    }

    /// Proves the password without sending it (SCRAM-SHA-256), tied to the TLS connection when both
    /// sides can do that.
    async fn sign_in_with_scram(
        &mut self,
        offer: &AuthenticationSaslBody,
        password: &str,
        binding: Option<ChannelBinding>,
    ) -> Result<(), ConnectError> {
        let offered: Vec<&str> = offer.mechanisms().collect()?;
        let (mechanism, binding) = match binding {
            Some(binding) if offered.contains(&sasl::SCRAM_SHA_256_PLUS) => {
                (sasl::SCRAM_SHA_256_PLUS, binding)
            }
            // This tells the server that the client could do it. The server ends the sign-in when
            // it did offer it, because then somebody in between has changed the offer.
            Some(_) => (sasl::SCRAM_SHA_256, ChannelBinding::unrequested()),
            None => (sasl::SCRAM_SHA_256, ChannelBinding::unsupported()),
        };
        if !offered.contains(&mechanism) {
            return Err(ConnectError::SignInMethod);
        }
        let mut scram = ScramSha256::new(password.as_bytes(), binding);
        frontend::sasl_initial_response(mechanism, scram.message(), &mut self.output)?;
        match self.receive().await? {
            Message::AuthenticationSaslContinue(body) => scram.update(body.data())?,
            Message::ErrorResponse(body) => return Err(ServerMessage::read(body.fields())?.into()),
            _ => return Err(unexpected().into()),
        }
        frontend::sasl_response(scram.message(), &mut self.output)?;
        match self.receive().await? {
            // The server proves here that it knows the password too.
            Message::AuthenticationSaslFinal(body) => scram.finish(body.data())?,
            Message::ErrorResponse(body) => return Err(ServerMessage::read(body.fields())?.into()),
            _ => return Err(unexpected().into()),
        }
        Ok(())
    }

    /// The version of the server, as `server_version_num` writes it: 170002 for PostgreSQL 17.2
    /// and 90603 for 9.6.3.
    pub fn server_version(&self) -> u32 {
        self.server_version
    }

    /// The version text that the server sent at sign-in, such as `17.2 (Debian 17.2-1)`.
    pub fn server_version_text(&self) -> &str {
        &self.server_version_text
    }

    /// Whether a transaction is open.
    pub fn transaction(&self) -> TransactionStatus {
        self.transaction
    }

    /// The notices since the last call.
    pub fn take_notices(&mut self) -> Notices {
        std::mem::take(&mut self.notices)
    }

    /// The tasks of the connection's pool, for the work that goes on after a request is done with
    /// the connection.
    pub(super) fn tasks(&self) -> &TaskTracker {
        self.connector.tasks()
    }

    /// Stops what this connection runs, from another task.
    pub fn cancel_token(&self) -> CancelToken {
        CancelToken {
            connector: self.connector.clone(),
            process_id: self.process_id,
            secret_key: self.secret_key,
        }
    }

    /// Runs one of our own queries and returns its rows.
    ///
    /// # Errors
    /// [`PgError`] when PostgreSQL refuses the query or the connection breaks.
    pub async fn query(
        &mut self,
        sql: &str,
        params: &[(&(dyn ToSql + Sync), Type)],
    ) -> Result<Vec<Row>, PgError> {
        let [rows] = self.query_all([Query { sql, params }]).await?;
        Ok(rows)
    }

    /// Runs one of our own queries that always returns one row.
    ///
    /// # Errors
    /// [`PgError::NoRow`] when it returns none, and the errors of [`Self::query`].
    pub async fn query_one(
        &mut self,
        sql: &str,
        params: &[(&(dyn ToSql + Sync), Type)],
    ) -> Result<Row, PgError> {
        let rows = self.query(sql, params).await?;
        rows.into_iter().next().ok_or(PgError::NoRow)
    }

    /// Runs several of our own queries in one round trip.
    ///
    /// # Errors
    /// [`PgError`] of the first query that failed. The queries after it ran too, unless a
    /// transaction is open.
    pub async fn query_all<const N: usize>(
        &mut self,
        queries: [Query<'_>; N],
    ) -> Result<[Vec<Row>; N], PgError> {
        let mut requests = BytesMut::new();
        for query in &queries {
            write_request(query, Format::Binary, 0, &mut requests)?;
        }
        self.send(&requests, N);
        let mut results = [const { Vec::new() }; N];
        let mut failure = None;
        for rows in &mut results {
            match self.read_rows().await {
                Ok(answer) => *rows = answer,
                // PostgreSQL answers the other queries as well, so their answers must be read.
                Err(error @ PgError::Server(_)) => {
                    failure.get_or_insert(error);
                }
                Err(error) => return Err(failure.unwrap_or(error)),
            }
        }
        failure.map_or(Ok(results), Err)
    }

    /// Reads the answer to one of our own queries.
    async fn read_rows(&mut self) -> Result<Vec<Row>, PgError> {
        let mut columns = Arc::from([]);
        let mut rows = Vec::new();
        while let Some(part) = self.next_part().await? {
            match part {
                Part::Columns(described) => columns = Arc::from(described),
                Part::Row(row) => rows.push(Row::new(Arc::clone(&columns), row)?),
                Part::Suspended | Part::Complete(_) => {}
            }
        }
        Ok(rows)
    }

    /// Runs one of our own commands and returns the number of rows it changed.
    ///
    /// # Errors
    /// [`PgError`] when PostgreSQL refuses the command or the connection breaks.
    pub async fn execute<'a>(&mut self, command: impl Into<Query<'a>>) -> Result<u64, PgError> {
        let answer = self.read(command, usize::MAX).await?;
        Ok(answer.count().unwrap_or(0))
    }

    /// Runs a statement of the user after fixed commands, and reads at most `limit` of its rows as
    /// text, like [`Self::read_after`]. The connection counts as used from now on, until [`Self::reset`].
    ///
    /// # Errors
    /// [`PgError`] when PostgreSQL refuses a command or the statement, or the connection breaks.
    pub async fn run_after<'a>(
        &mut self,
        commands: &[&'static str],
        statement: impl Into<Query<'a>>,
        limit: usize,
    ) -> Result<Answer, PgError> {
        self.used = true;
        self.read_after(commands, statement, limit).await
    }

    /// Runs fixed commands and then one of our own statements, and reads at most `limit` of its rows
    /// as text, in one round trip. Use it for a read that must run inside a transaction that the
    /// commands open, such as `BEGIN READ ONLY`.
    ///
    /// Each command is one statement with a fixed text. They and the statement are sent as extended
    /// protocol messages with one sync at the end. PostgreSQL skips every message after the first
    /// error until that sync, so when a command fails the statement does not run at all. It never
    /// runs outside the transaction that the commands open. The error of the command comes back as
    /// the error of the call, with the position of the statement when it has one.
    ///
    /// # Errors
    /// [`PgError`] when PostgreSQL refuses a command or the statement, or the connection breaks.
    pub async fn read_after<'a>(
        &mut self,
        commands: &[&'static str],
        statement: impl Into<Query<'a>>,
        limit: usize,
    ) -> Result<Answer, PgError> {
        let mut request = BytesMut::new();
        for command in commands {
            write_statement(&(*command).into(), Format::Text, 0, &mut request)?;
        }
        write_statement(
            &statement.into(),
            Format::Text,
            row_request(limit),
            &mut request,
        )?;
        frontend::sync(&mut request);
        self.send(&request, 1);
        for _ in commands {
            // A command that succeeds ends with its command tag and sends no rows. An error is
            // returned by `next_part`, after the sync.
            match self.next_part().await? {
                Some(Part::Complete(_)) => {}
                _ => return Err(unexpected().into()),
            }
        }
        self.read_answer(limit).await
    }

    /// Runs fixed commands that return nothing, such as `BEGIN` or `COMMIT`, in one message. Several
    /// commands are separated by semicolons; the type makes sure that no other text gets here. A
    /// read that needs a transaction uses [`Self::read_after`] instead.
    ///
    /// # Errors
    /// [`PgError`] when PostgreSQL refuses a command or the connection breaks.
    pub async fn batch(&mut self, commands: &'static str) -> Result<(), PgError> {
        let mut request = BytesMut::new();
        frontend::query(commands, &mut request)?;
        self.send(&request, 1);
        while self.next_part().await?.is_some() {}
        Ok(())
    }

    /// Runs a statement of the user, or one that can start code of the user such as a trigger, and
    /// reads at most `limit` of its rows. The connection counts as used from now on, until
    /// [`Self::reset`].
    ///
    /// # Errors
    /// [`PgError`] when PostgreSQL refuses the statement or the connection breaks.
    pub async fn run<'a>(
        &mut self,
        statement: impl Into<Query<'a>>,
        limit: usize,
    ) -> Result<Answer, PgError> {
        self.used = true;
        self.read(statement, limit).await
    }

    /// Runs a statement of the user like [`Self::run`], but to its end: every row is read, the first
    /// `keep` are kept, and the answer has the command tag with the count of all rows.
    ///
    /// # Errors
    /// [`PgError`] when PostgreSQL refuses the statement or the connection breaks.
    pub async fn run_to_end<'a>(
        &mut self,
        statement: impl Into<Query<'a>>,
        keep: usize,
    ) -> Result<Answer, PgError> {
        self.used = true;
        let mut request = BytesMut::new();
        write_request(&statement.into(), Format::Text, 0, &mut request)?;
        self.send(&request, 1);
        self.read_answer(keep).await
    }

    /// Runs one of our own statements and reads at most `limit` of its rows as text.
    ///
    /// # Errors
    /// [`PgError`] when PostgreSQL refuses the statement or the connection breaks.
    pub async fn read<'a>(
        &mut self,
        statement: impl Into<Query<'a>>,
        limit: usize,
    ) -> Result<Answer, PgError> {
        let mut request = BytesMut::new();
        write_request(
            &statement.into(),
            Format::Text,
            row_request(limit),
            &mut request,
        )?;
        self.send(&request, 1);
        self.read_answer(limit).await
    }

    /// Runs a statement of the user whose parameters get no values, such as
    /// `EXPLAIN (GENERIC_PLAN) SELECT $1`, and reads all of its rows. The connection counts as used
    /// from now on, until [`Self::reset`].
    ///
    /// The extended protocol asks for the value of every parameter, so this is a simple query. That
    /// one runs every command in its text, so PostgreSQL first parses the text as one statement.
    ///
    /// # Errors
    /// [`PgError`] when PostgreSQL refuses the statement or the connection breaks.
    pub async fn run_unbound(&mut self, statement: &str) -> Result<Answer, PgError> {
        self.used = true;
        let mut request = BytesMut::new();
        frontend::parse("", statement, [], &mut request)
            .map_err(|error| PgError::Request(error.into()))?;
        frontend::sync(&mut request);
        self.send(&request, 1);
        while self.next_part().await?.is_some() {}

        let mut request = BytesMut::new();
        frontend::query(statement, &mut request).map_err(|error| PgError::Request(error.into()))?;
        self.send(&request, 1);
        self.read_answer(usize::MAX).await
    }

    /// Reads the answer to one statement and keeps at most `limit` of its rows.
    async fn read_answer(&mut self, limit: usize) -> Result<Answer, PgError> {
        let mut answer = Answer::default();
        while let Some(part) = self.next_part().await? {
            match part {
                Part::Columns(columns) => answer.columns = Some(columns),
                Part::Row(row) if answer.rows.len() < limit => {
                    let columns = answer.columns.as_deref().unwrap_or_default();
                    answer.rows.push(Cell::read_row(columns, &row)?);
                }
                Part::Row(_) | Part::Suspended => answer.truncated = true,
                Part::Complete(tag) => answer.tag = Some(tag),
            }
        }
        Ok(answer)
    }

    /// Lets PostgreSQL parse a statement without running it. The connection counts as used from now
    /// on, until [`Self::reset`].
    ///
    /// # Errors
    /// [`PgError`] when PostgreSQL refuses the statement or the connection breaks.
    pub async fn prepare(&mut self, statement: &str) -> Result<Prepared<'_>, PgError> {
        self.used = true;
        let mut request = BytesMut::new();
        frontend::parse("", statement, [], &mut request)
            .map_err(|error| PgError::Request(error.into()))?;
        frontend::describe(b'S', "", &mut request)?;
        frontend::sync(&mut request);
        self.send(&request, 1);
        let mut columns = Vec::new();
        while let Some(part) = self.next_part().await? {
            if let Part::Columns(described) = part {
                columns = described;
            }
        }
        Ok(Prepared {
            connection: self,
            columns,
        })
    }

    /// Starts a statement of the user and returns its columns. [`Self::next_row`] reads the rows.
    pub(super) async fn start(&mut self, statement: &str) -> Result<Vec<Column>, PgError> {
        self.used = true;
        let mut request = BytesMut::new();
        write_request(&statement.into(), Format::Text, 0, &mut request)?;
        self.send(&request, 1);
        Ok(match self.next_part().await? {
            Some(Part::Columns(columns)) => columns,
            _ => Vec::new(),
        })
    }

    /// The next row of the statement that was started, or `None` after the last one.
    pub(super) async fn next_row(
        &mut self,
        columns: &[Column],
    ) -> Result<Option<Vec<Cell>>, PgError> {
        while self.is_running() {
            if let Some(Part::Row(row)) = self.next_part().await? {
                return Ok(Some(Cell::read_row(columns, &row)?));
            }
        }
        Ok(None)
    }

    /// Makes the connection as good as new after statements of the user: rolls back an open
    /// transaction and forgets settings, temporary tables, prepared statements and locks.
    ///
    /// # Errors
    /// [`PgError`] when PostgreSQL refuses or the connection breaks.
    pub async fn reset(&mut self) -> Result<(), PgError> {
        // DISCARD ALL has to be alone in its message. Both messages leave together.
        let mut requests = BytesMut::new();
        let open = self.transaction != TransactionStatus::Idle;
        if open {
            frontend::query("ROLLBACK", &mut requests)?;
        }
        frontend::query("DISCARD ALL", &mut requests)?;
        self.send(&requests, 1 + usize::from(open));
        while self.is_running() {
            self.next_part().await?;
        }
        self.used = false;
        Ok(())
    }

    /// Says goodbye and closes the socket.
    pub async fn close(mut self) {
        frontend::terminate(&mut self.output);
        // The connection is over in any case, so there is nothing to do about a failure.
        let _ = self.socket.write_all(&self.output).await;
        let _ = self.socket.shutdown().await;
    }

    /// Whether the end of an answer was not read yet, so a statement can still be running.
    pub(super) fn is_running(&self) -> bool {
        self.unanswered > 0
    }

    /// Whether the connection is as the pool handed it out.
    pub(super) fn is_reusable(&self) -> bool {
        self.unanswered == 0 && self.transaction == TransactionStatus::Idle && !self.used
    }

    /// Whether the server still holds this idle connection. A server that ends the session sends
    /// an error or closes the socket; otherwise it has nothing to say that ends the wait.
    pub(super) fn is_alive(&mut self) -> bool {
        self.receive().now_or_never().is_none()
    }

    /// Hands over `count` complete requests. They leave when the answer is read.
    fn send(&mut self, requests: &[u8], count: usize) {
        self.output.extend_from_slice(requests);
        self.unanswered += count;
    }

    /// The next part of the oldest unread answer, or `None` at its end.
    async fn next_part(&mut self) -> Result<Option<Part>, PgError> {
        let mut failure: Option<PgError> = None;
        loop {
            let message = match self.receive().await {
                Ok(message) => message,
                // A fatal error says more than the end of the connection that follows it.
                Err(error) => return Err(failure.unwrap_or(error.into())),
            };
            match message {
                Message::RowDescription(body) => {
                    return Ok(Some(Part::Columns(Column::read_all(&body)?)));
                }
                Message::DataRow(body) => return Ok(Some(Part::Row(body))),
                Message::PortalSuspended => return Ok(Some(Part::Suspended)),
                Message::CommandComplete(body) => {
                    return Ok(Some(Part::Complete(body.tag()?.to_owned())));
                }
                Message::ErrorResponse(body) => {
                    failure.get_or_insert(ServerMessage::read(body.fields())?.into());
                }
                Message::ReadyForQuery(body) => {
                    self.unanswered -= 1;
                    self.transaction = match body.status() {
                        b'I' => TransactionStatus::Idle,
                        b'T' => TransactionStatus::Open,
                        _ => TransactionStatus::Failed,
                    };
                    return failure.map_or(Ok(None), Err);
                }
                // The rest of the answer stays unread, so the pool closes this connection.
                Message::CopyInResponse(_) | Message::CopyOutResponse(_) => {
                    return Err(PgError::CopyTransfer);
                }
                Message::ParseComplete
                | Message::BindComplete
                | Message::ParameterDescription(_)
                | Message::NoData
                | Message::EmptyQueryResponse
                | Message::CloseComplete => {}
                _ => return Err(unexpected().into()),
            }
        }
    }

    /// The next message. Notices are kept for [`Self::take_notices`].
    async fn receive(&mut self) -> io::Result<Message> {
        loop {
            match Message::parse(&mut self.input)? {
                Some(Message::NoticeResponse(body)) => {
                    if self.notices.messages.len() < MAX_NOTICES {
                        let notice = ServerMessage::read(body.fields())?;
                        self.notices.messages.push(notice);
                    } else {
                        self.notices.left_out += 1;
                    }
                }
                Some(Message::ParameterStatus(body)) => {
                    if body.name()? == "server_version" {
                        let text = body.value()?;
                        self.server_version = version_number(text)?;
                        self.server_version_text = text.to_owned();
                    }
                }
                Some(Message::NotificationResponse(_)) => {}
                Some(message) => return Ok(message),
                None => poll_fn(|context| self.poll_socket(context)).await?,
            }
        }
    }

    /// Sends what is waiting and reads what has arrived; ready when something was read. Both
    /// happen together, so the two sides never wait for each other with full buffers.
    fn poll_socket(&mut self, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut socket = Pin::new(&mut *self.socket);
        while !self.output.is_empty() {
            match AsyncWrite::poll_write(socket.as_mut(), context, &self.output)? {
                Poll::Ready(0) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                Poll::Ready(written) => self.output.advance(written),
                Poll::Pending => break,
            }
        }
        // A flush that is not finished wakes this task again, and the read below decides.
        let _ = AsyncWrite::poll_flush(socket.as_mut(), context)?;
        self.input.reserve(READ_SIZE);
        match ready!(poll_read_buf(socket, context, &mut self.input))? {
            0 => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the server closed the connection",
            ))),
            _ => Poll::Ready(Ok(())),
        }
    }
}

impl Answer {
    /// The name of the command, from its tag: `INSERT` for `INSERT 0 3`. `None` without a tag.
    pub fn command(&self) -> Option<&str> {
        let tag = self.tag.as_deref()?;
        Some(tag.trim_end_matches(|character: char| character == ' ' || character.is_ascii_digit()))
    }

    /// The number of rows the command returned or changed, from its tag. `None` when the tag has
    /// no count, as for `CREATE TABLE`.
    pub fn count(&self) -> Option<u64> {
        self.tag.as_ref()?.rsplit(' ').next()?.parse().ok()
    }
}

/// A statement that PostgreSQL has parsed. It can run many times, each time with other values.
///
/// It holds on to its connection, because the next statement there takes its place.
#[derive(Debug)]
pub struct Prepared<'a> {
    connection: &'a mut Connection,
    columns: Vec<Column>,
}

impl Prepared<'_> {
    /// The columns, empty when the statement returns no rows.
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    /// Runs the statement and returns the number of rows it changed. PostgreSQL reads every value
    /// like a quoted literal of the type that the statement expects; `None` is NULL.
    ///
    /// # Errors
    /// [`PgError`] when PostgreSQL refuses the values or the connection breaks.
    pub async fn execute<'v>(
        &mut self,
        values: impl IntoIterator<Item = Option<&'v str>>,
    ) -> Result<u64, PgError> {
        let mut request = BytesMut::new();
        // Without format codes everything is text.
        frontend::bind(
            "",
            "",
            [],
            values,
            |value, buffer| {
                let Some(value) = value else {
                    return Ok(postgres_protocol::IsNull::Yes);
                };
                buffer.extend_from_slice(value.as_bytes());
                Ok(postgres_protocol::IsNull::No)
            },
            [],
            &mut request,
        )
        .map_err(bind_error)?;
        frontend::execute("", 0, &mut request)?;
        frontend::sync(&mut request);
        self.connection.send(&request, 1);
        let answer = self.connection.read_answer(0).await?;
        Ok(answer.count().unwrap_or(0))
    }
}

/// Stops what a connection runs, from another task.
#[derive(Debug, Clone)]
pub struct CancelToken {
    connector: Connector,
    process_id: i32,
    secret_key: i32,
}

impl CancelToken {
    /// Asks PostgreSQL to stop the running statement, which then fails with SQLSTATE 57014. Does
    /// nothing when no statement runs.
    ///
    /// # Errors
    /// [`PgError::Cancel`] when the request could not be sent.
    pub async fn cancel(&self) -> Result<(), PgError> {
        self.connector
            .cancel(self.process_id, self.secret_key)
            .await
    }
}

/// The `max_rows` of an execute message for a limit: one row more than the limit, so that the
/// answer tells whether there are more. 0 asks for all rows, which is what an unlimited read gets.
fn row_request(limit: usize) -> i32 {
    i32::try_from(limit)
        .ok()
        .and_then(|limit| limit.checked_add(1))
        .unwrap_or(0)
}

/// Writes the messages that run one statement and then sync: the request of one answer.
fn write_request(
    query: &Query<'_>,
    result: Format,
    max_rows: i32,
    buffer: &mut BytesMut,
) -> Result<(), PgError> {
    write_statement(query, result, max_rows, buffer)?;
    frontend::sync(buffer);
    Ok(())
}

/// Writes the messages that run one statement: parse, bind, describe, execute and close. Nothing
/// stays behind on the server. The caller ends the group with a sync. `max_rows` 0 asks for all
/// rows.
fn write_statement(
    query: &Query<'_>,
    result: Format,
    max_rows: i32,
    buffer: &mut BytesMut,
) -> Result<(), PgError> {
    let types = query.params.iter().map(|(_, r#type)| r#type.oid());
    frontend::parse("", query.sql, types, buffer)
        .map_err(|error| PgError::Request(error.into()))?;
    let formats = query
        .params
        .iter()
        .map(|(value, r#type)| format_code(value.encode_format(r#type)));
    frontend::bind(
        "",
        "",
        formats,
        query.params,
        |(value, r#type), buffer| match value.to_sql_checked(r#type, buffer)? {
            IsNull::Yes => Ok(postgres_protocol::IsNull::Yes),
            IsNull::No => Ok(postgres_protocol::IsNull::No),
        },
        [format_code(result)],
        buffer,
    )
    .map_err(bind_error)?;
    frontend::describe(b'P', "", buffer)?;
    frontend::execute("", max_rows, buffer)?;
    // Inside a transaction a portal that stopped at the limit would live on, with its locks.
    frontend::close(b'P', "", buffer)?;
    Ok(())
}

fn bind_error(error: frontend::BindError) -> PgError {
    PgError::Request(match error {
        frontend::BindError::Conversion(error) => error,
        frontend::BindError::Serialization(error) => error.into(),
    })
}

fn format_code(format: Format) -> i16 {
    match format {
        Format::Text => 0,
        Format::Binary => 1,
    }
}

fn password(options: &ConnectOptions) -> Result<&str, ConnectError> {
    options
        .password
        .as_deref()
        .ok_or(ConnectError::PasswordMissing)
}

/// Reads a version such as `17.2 (Debian 17.2-1)`, `9.6.3` or `18beta1`, as `server_version_num`
/// writes it. From PostgreSQL 10 on, the number is the major version times 10000 plus the minor
/// version. Before 10 it is the major version times 10000, plus the minor version times 100, plus
/// the patch level.
fn version_number(text: &str) -> io::Result<u32> {
    let mut numbers = text.split('.').map(|part| {
        let end = part.find(|c: char| !c.is_ascii_digit());
        part[..end.unwrap_or(part.len())].parse::<u32>().ok()
    });
    let major = numbers.next().flatten();
    let minor = numbers.next().flatten().unwrap_or(0);
    major
        .and_then(|major| {
            if major < 10 {
                let patch = numbers.next().flatten().unwrap_or(0);
                major
                    .checked_mul(10_000)?
                    .checked_add(minor.checked_mul(100)?)?
                    .checked_add(patch)
            } else {
                major.checked_mul(10_000)?.checked_add(minor)
            }
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the server has the unknown version {text}"),
            )
        })
}

fn unexpected() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the server sent an unexpected message",
    )
}

#[cfg(test)]
mod tests {
    use super::{Answer, row_request, version_number};

    #[test]
    fn a_limit_asks_for_one_row_more_and_no_limit_asks_for_all_rows() {
        assert_eq!(row_request(0), 1);
        assert_eq!(row_request(1), 2);
        assert_eq!(row_request(200), 201);
        // One more does not fit in the type, so all rows are asked for. The answer still keeps only
        // the limit.
        assert_eq!(row_request(i32::MAX as usize), 0);
        assert_eq!(row_request(usize::MAX), 0);
    }

    #[test]
    fn a_tag_has_the_name_of_the_command_and_a_count() {
        for (tag, name, count) in [
            ("INSERT 0 3", "INSERT", Some(3)),
            ("SELECT 17", "SELECT", Some(17)),
            ("CREATE TABLE", "CREATE TABLE", None),
            (
                "REFRESH MATERIALIZED VIEW",
                "REFRESH MATERIALIZED VIEW",
                None,
            ),
        ] {
            let answer = Answer {
                tag: Some(tag.to_owned()),
                ..Answer::default()
            };
            assert_eq!((answer.command(), answer.count()), (Some(name), count));
        }
        assert_eq!(Answer::default().command(), None);
    }

    #[test]
    fn versions_become_the_number_that_postgresql_uses() {
        for (text, number) in [
            ("17.2", 170_002),
            ("16.10 (Debian 16.10-1.pgdg13+1)", 160_010),
            ("18beta1", 180_000),
            ("19devel", 190_000),
            ("10.4", 100_004),
            ("9.6.3", 90_603),
            ("9.6.3 (Debian 9.6.3-1)", 90_603),
            ("9.6", 90_600),
        ] {
            assert_eq!(version_number(text).expect(text), number);
        }
        for text in ["", "devel", "99999999999.1", "4294967295.1"] {
            assert!(version_number(text).is_err(), "{text}");
        }
    }
}
