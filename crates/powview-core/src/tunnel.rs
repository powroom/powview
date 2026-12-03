//! SSH tunnels for database connections.
//!
//! Port of `src/server/tunnel.server.ts`. A tunnel listens on an ephemeral
//! `127.0.0.1` port and forwards each accepted socket to the configured
//! database through an SSH `direct-tcpip` channel. One tunnel is kept per
//! connection and identified by [`crate::ssh_settings::tunnel_key`], so changed
//! settings start a new one.
//!
//! The SSH session closes after [`TunnelTiming::idle`] without an active
//! socket. The local port and the cache entry stay, and the next socket opens a
//! new SSH session. A pinned host key is checked during key exchange; on first
//! use the observed key is returned by [`TunnelManager::test_tunnel`] and saved
//! for saved (non-managed) connections.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use indexmap::IndexMap;
use russh::client::{self, Handle};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, decode_secret_key};
use russh::{Disconnect, Error as RusshError};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::pg_error::io_code;
use crate::ssh_settings::{self, ResolvedSsh};
use crate::store;
use crate::text::non_empty;
use crate::types::{ConnectionConfig, SshAuth, SshSettings};

/// The SSH keepalive interval, matching `KEEPALIVE_MS`.
pub const KEEPALIVE: Duration = Duration::from_secs(15);
/// How long the SSH client may take to connect and authenticate.
pub const READY_TIMEOUT: Duration = Duration::from_secs(15);
/// How long an idle SSH session stays open, matching `TUNNEL_IDLE_MS`.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The local end of a tunnel. The reference fixes the host to loopback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TunnelEndpoint {
    /// Always `127.0.0.1`.
    pub host: &'static str,
    /// The ephemeral local port.
    pub port: u16,
}

impl TunnelEndpoint {
    /// The loopback address the local forwarding server listens on.
    pub const HOST: &'static str = "127.0.0.1";

    /// The loopback address as an [`Ipv4Addr`].
    pub fn ipv4(&self) -> Ipv4Addr {
        Ipv4Addr::LOCALHOST
    }
}

/// Timeouts used by a [`TunnelManager`]. Production uses the reference values;
/// tests can shorten them without changing behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TunnelTiming {
    /// Interval between SSH keepalive messages.
    pub keepalive: Duration,
    /// Time allowed for the SSH handshake and authentication.
    pub ready_timeout: Duration,
    /// How long a tunnel may stay without sockets before its SSH session closes.
    pub idle: Duration,
}

impl Default for TunnelTiming {
    fn default() -> Self {
        Self {
            keepalive: KEEPALIVE,
            ready_timeout: READY_TIMEOUT,
            idle: IDLE_TIMEOUT,
        }
    }
}

/// A tunnel operation failed. The message is the text the reference shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelError {
    message: String,
}

impl TunnelError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The user-facing message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for TunnelError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TunnelError {}

/// A temporary tunnel for "Test connection", closed when dropped.
#[derive(Debug)]
pub struct TestTunnel {
    /// The local endpoint to connect the test client to.
    pub endpoint: TunnelEndpoint,
    /// The host key seen during the test, or the pinned one.
    pub host_key: String,
    tunnel: Arc<Tunnel>,
}

impl TestTunnel {
    /// Closes the tunnel now. Dropping the value does the same.
    pub fn close(self) {
        drop(self);
    }
}

impl Drop for TestTunnel {
    fn drop(&mut self) {
        self.tunnel.close_entry(false);
    }
}

/// The shared SSH tunnel cache, keyed by connection id.
#[derive(Debug)]
pub struct TunnelManager {
    slots: Mutex<IndexMap<String, Arc<Slot>>>,
    timing: TunnelTiming,
}

impl Default for TunnelManager {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Tunnel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Tunnel")
            .field("name", &self.name)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl TunnelManager {
    /// Creates a manager with the reference timeouts.
    pub fn new() -> Self {
        Self::with_timing(TunnelTiming::default())
    }

    /// Creates a manager with explicit timeouts (tests use this).
    pub fn with_timing(timing: TunnelTiming) -> Self {
        Self {
            slots: Mutex::new(IndexMap::new()),
            timing,
        }
    }

    /// The local endpoint for a saved connection, starting its tunnel first.
    ///
    /// Concurrent callers share one start. A changed [`ssh_settings::tunnel_key`]
    /// replaces the tunnel and closes the old one once it is ready.
    pub async fn ensure_tunnel(
        &self,
        connection: &ConnectionConfig,
    ) -> Result<TunnelEndpoint, TunnelError> {
        let ssh = connection
            .ssh
            .as_ref()
            .ok_or_else(|| TunnelError::new("This connection does not use an SSH tunnel."))?;
        let resolved = resolve_ssh(ssh).await?;
        let key = ssh_settings::tunnel_key(&resolved, &connection.host, connection.port)
            .map_err(|error| TunnelError::new(error.to_string()))?;

        let (slot, previous) = self.slot_for(connection.id.clone(), key);
        if let Some(previous) = previous {
            close_slot(previous);
        }

        let value = self.start_or_join(slot, connection, resolved).await?;
        let client = value.live_client().await?;
        // A session opened here may get no socket, so it closes again when idle.
        if value.socket_count() == 0 {
            value.schedule_idle();
        }
        drop(client);
        Ok(value.endpoint())
    }

    /// True when the connection's tunnel has an open SSH session.
    pub fn tunnel_open(&self, connection_id: &str) -> bool {
        let slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slots
            .get(connection_id)
            .and_then(|slot| slot.current())
            .is_some_and(|tunnel| tunnel.is_open())
    }

    /// Stops the tunnel of a connection. Does not wait for a tunnel that is
    /// still connecting; it is closed as soon as it is ready.
    pub async fn close_tunnel(&self, connection_id: &str) {
        let slot = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .shift_remove(connection_id);
        if let Some(slot) = slot {
            close_slot(slot);
        }
    }

    /// A temporary tunnel for "Test connection" before saving.
    ///
    /// Checks that the SSH server can reach the database and returns the host
    /// key so the user can see it.
    pub async fn test_tunnel(
        &self,
        ssh: &SshSettings,
        db_host: &str,
        db_port: u16,
        name: &str,
    ) -> Result<TestTunnel, TunnelError> {
        let resolved = resolve_ssh(ssh).await?;
        let tunnel = start_tunnel(
            self.timing,
            name.to_owned(),
            resolved,
            db_host.to_owned(),
            db_port,
            None,
            true,
        )
        .await?;
        let host_key = tunnel.host_key();
        Ok(TestTunnel {
            endpoint: tunnel.endpoint(),
            host_key,
            tunnel,
        })
    }

    /// Closes every tunnel. Used at shutdown and by tests.
    pub async fn close_all(&self) {
        let slots: Vec<_> = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .map(|(_, slot)| slot)
            .collect();
        for slot in slots {
            close_slot(slot);
        }
    }

    /// Finds the slot for a connection, or inserts a new one. Returns the
    /// previous slot when settings changed.
    fn slot_for(&self, id: String, key: String) -> (Arc<Slot>, Option<Arc<Slot>>) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = slots.get(&id)
            && existing.key == key
        {
            return (Arc::clone(existing), None);
        }
        let next = Arc::new(Slot::new(key));
        let previous = slots.insert(id, Arc::clone(&next));
        (next, previous)
    }

    async fn start_or_join(
        &self,
        slot: Arc<Slot>,
        connection: &ConnectionConfig,
        resolved: ResolvedSsh,
    ) -> Result<Arc<Tunnel>, TunnelError> {
        let _starting = slot.starting.lock().await;
        if let Some(result) = slot.current_result() {
            return result;
        }
        let result = start_tunnel(
            self.timing,
            connection.name.clone(),
            resolved,
            connection.host.clone(),
            connection.port,
            if connection.managed == Some(true) {
                None
            } else {
                Some(connection.id.clone())
            },
            true,
        )
        .await;
        let value = match &result {
            Ok(tunnel) => Ok(Arc::clone(tunnel)),
            Err(error) => Err(error.clone()),
        };
        slot.publish(value.clone());
        if result.is_err() {
            self.remove_slot_if_current(&connection.id, &slot);
        }
        value
    }

    fn remove_slot_if_current(&self, id: &str, slot: &Arc<Slot>) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slots
            .get(id)
            .is_some_and(|current| Arc::ptr_eq(current, slot))
        {
            slots.shift_remove(id);
        }
    }
}

/// A cached slot. The watch channel lets `tunnel_open` read the state without
/// awaiting, while concurrent callers wait for a single start.
#[derive(Debug)]
struct Slot {
    key: String,
    state: watch::Sender<Option<Result<Arc<Tunnel>, TunnelError>>>,
    starting: AsyncMutex<()>,
}

impl Slot {
    fn new(key: String) -> Self {
        let (state, _) = watch::channel(None);
        Self {
            key,
            state,
            starting: AsyncMutex::new(()),
        }
    }

    fn current_result(&self) -> Option<Result<Arc<Tunnel>, TunnelError>> {
        self.state.borrow().clone()
    }

    fn current(&self) -> Option<Arc<Tunnel>> {
        match self.current_result() {
            Some(Ok(tunnel)) => Some(tunnel),
            Some(Err(_)) | None => None,
        }
    }

    fn publish(&self, value: Result<Arc<Tunnel>, TunnelError>) {
        // No receiver is kept in the slot: reads use `borrow`, and a plain
        // `send` would discard the value when all receivers are gone.
        self.state.send_replace(Some(value));
    }
}

fn close_slot(slot: Arc<Slot>) {
    match slot.current_result() {
        Some(Ok(tunnel)) => tunnel.close_entry(true),
        Some(Err(_)) => {}
        None => {
            let mut receiver = slot.state.subscribe();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    loop {
                        let current = receiver.borrow().clone();
                        if let Some(value) = current {
                            if let Ok(tunnel) = value {
                                tunnel.close_entry(true);
                            }
                            break;
                        }
                        if receiver.changed().await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
    }
}

struct ClientHandler {
    host_key: Arc<Mutex<HostKeyState>>,
}

impl client::Handler for ClientHandler {
    type Error = RusshError;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // Always SHA-256, like ssh2's `hostHash: 'sha256'`; the hash is not
        // taken from the negotiated key algorithm.
        let seen = server_public_key
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();
        let mut state = self
            .host_key
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.observed = Some(seen.clone());
        if let Some(pinned) = state.pinned.as_deref() {
            if pinned != seen {
                state.error = Some(format!(
                    "The SSH server's host key changed (expected {pinned}, got {seen}). If this is expected, remove and add the SSH settings again."
                ));
                return Ok(false);
            }
        } else {
            state.pending = Some(seen);
        }
        Ok(true)
    }
}

#[derive(Debug, Default)]
struct HostKeyState {
    pinned: Option<String>,
    observed: Option<String>,
    pending: Option<String>,
    error: Option<String>,
}

struct TunnelState {
    client: Option<Arc<Handle<ClientHandler>>>,
    sockets: HashMap<u64, watch::Sender<bool>>,
    idle_task: Option<JoinHandle<()>>,
}

struct Tunnel {
    name: String,
    ssh: ResolvedSsh,
    db_host: String,
    db_port: u16,
    connection_id: Option<String>,
    port: u16,
    timing: TunnelTiming,
    state: Mutex<TunnelState>,
    connect_lock: AsyncMutex<()>,
    host_key: Arc<Mutex<HostKeyState>>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
    next_socket_id: AtomicU64,
    closed: AtomicBool,
}

impl Tunnel {
    fn endpoint(&self) -> TunnelEndpoint {
        TunnelEndpoint {
            host: TunnelEndpoint::HOST,
            port: self.port,
        }
    }

    fn is_open(&self) -> bool {
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .client
            .as_ref()
            .is_some_and(|client| !client.is_closed())
    }

    fn socket_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sockets
            .len()
    }

    fn host_key(&self) -> String {
        let state = self
            .host_key
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .observed
            .clone()
            .or_else(|| state.pinned.clone())
            .unwrap_or_default()
    }

    fn cancel_idle(&self) {
        let task = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .idle_task
            .take();
        if let Some(task) = task {
            task.abort();
        }
    }

    fn schedule_idle(self: &Arc<Self>) {
        self.cancel_idle();
        let interval = self.timing.idle;
        let weak = Arc::downgrade(self);
        let Some(handle) = runtime_handle() else {
            return;
        };
        let task = handle.spawn(async move {
            tokio::time::sleep(interval).await;
            if let Some(tunnel) = weak.upgrade() {
                tunnel.close_idle_ssh();
            }
        });
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .idle_task = Some(task);
    }

    /// Ends the SSH session of a tunnel nobody uses. The local server keeps
    /// listening for the next socket.
    fn close_idle_ssh(&self) {
        let client = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // This task is running, so dropping its handle only detaches it.
            state.idle_task = None;
            if self.closed.load(Ordering::SeqCst) || !state.sockets.is_empty() {
                return;
            }
            match state.client.take() {
                Some(client) if !client.is_closed() => Some(client),
                _ => None,
            }
        };
        if let Some(client) = client {
            disconnect_client(client);
            info!(
                "[powview] ssh tunnel for {}: closed after {} idle minutes; it reconnects when needed",
                self.name,
                self.timing.idle.as_secs() / 60
            );
        }
    }

    async fn live_client(&self) -> Result<Arc<Handle<ClientHandler>>, TunnelError> {
        if let Some(client) = self.current_client() {
            if !client.is_closed() {
                return Ok(client);
            }
            self.lost(&client, "connection ended");
        }
        let _connecting = self.connect_lock.lock().await;
        if let Some(client) = self.current_client() {
            if !client.is_closed() {
                return Ok(client);
            }
            self.lost(&client, "connection ended");
        }
        let client = connect_ssh(self).await?;
        {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .client = Some(Arc::clone(&client));
        }
        self.remember_observed_host_key();
        Ok(client)
    }

    fn current_client(&self) -> Option<Arc<Handle<ClientHandler>>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .client
            .clone()
    }

    fn remember_observed_host_key(&self) {
        let pending = {
            let mut state = self
                .host_key
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let pending = state.pending.take();
            if state.pinned.is_none() {
                if let Some(pending) = pending {
                    state.pinned = Some(pending.clone());
                    Some(pending)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let (Some(host_key), Some(connection_id)) = (pending, self.connection_id.clone()) {
            let name = self.name.clone();
            let handle = runtime_handle();
            let save = move || {
                if let Err(error) = store::remember_host_key(&connection_id, &host_key) {
                    warn!("[powview] could not remember the SSH host key for {name}: {error}");
                }
            };
            match handle {
                Some(handle) => {
                    handle.spawn_blocking(save);
                }
                None => save(),
            }
        }
    }

    /// The SSH connection dropped: forget it and cut the local sockets.
    fn lost(&self, client: &Arc<Handle<ClientHandler>>, reason: &str) {
        let was_open = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !state
                .client
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, client))
            {
                return;
            }
            state.client = None;
            let senders: Vec<_> = state.sockets.drain().map(|(_, sender)| sender).collect();
            for sender in senders {
                let _ = sender.send(true);
            }
            true
        };
        if was_open && !self.closed.load(Ordering::SeqCst) {
            warn!("[powview] ssh tunnel for {} closed: {reason}", self.name);
        }
    }

    fn handle_socket(self: &Arc<Self>, socket: TcpStream, remote_port: u16) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        self.cancel_idle();
        let id = self.next_socket_id.fetch_add(1, Ordering::Relaxed);
        let (cancel, receiver) = watch::channel(false);
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sockets
            .insert(id, cancel);
        let tunnel = Arc::clone(self);
        if let Some(handle) = runtime_handle() {
            handle.spawn(async move {
                tunnel.forward_socket(socket, remote_port, receiver).await;
                tunnel.socket_closed(id);
            });
        }
    }

    async fn forward_socket(
        &self,
        mut socket: TcpStream,
        remote_port: u16,
        mut cancel: watch::Receiver<bool>,
    ) {
        if *cancel.borrow() {
            return;
        }
        let client = match self.live_client().await {
            Ok(client) => client,
            Err(error) => {
                warn!("[powview] ssh tunnel for {}: {error}", self.name);
                return;
            }
        };
        if *cancel.borrow() {
            return;
        }
        let channel = match client
            .channel_open_direct_tcpip(
                self.db_host.as_str(),
                u32::from(self.db_port),
                TunnelEndpoint::HOST,
                u32::from(remote_port),
            )
            .await
        {
            Ok(channel) => channel,
            Err(_) => {
                warn!(
                    "[powview] {} ({})",
                    forward_message(&self.db_host, self.db_port),
                    self.name
                );
                return;
            }
        };
        let mut stream = channel.into_stream();
        tokio::select! {
            result = copy_bidirectional(&mut socket, &mut stream) => {
                if let Err(error) = result {
                    debug!("[powview] ssh tunnel for {}: forwarded socket ended: {error}", self.name);
                }
            }
            _ = cancel.wait_for(|closed| *closed) => {}
        }
    }

    fn socket_closed(self: &Arc<Self>, id: u64) {
        let empty = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.sockets.remove(&id);
            state.sockets.is_empty()
        };
        if empty && !self.closed.load(Ordering::SeqCst) {
            self.schedule_idle();
        }
    }

    /// Closes the local server, the sockets and the SSH session.
    fn close_entry(&self, graceful: bool) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.cancel_idle();
        let accept = self
            .accept_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(accept) = accept {
            accept.abort();
        }
        let client = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let senders: Vec<_> = state.sockets.drain().map(|(_, sender)| sender).collect();
            for sender in senders {
                let _ = sender.send(true);
            }
            state.client.take()
        };
        if let Some(client) = client
            && graceful
        {
            disconnect_client(client);
        }
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.close_entry(false);
    }
}

async fn start_tunnel(
    timing: TunnelTiming,
    name: String,
    resolved: ResolvedSsh,
    db_host: String,
    db_port: u16,
    connection_id: Option<String>,
    probe: bool,
) -> Result<Arc<Tunnel>, TunnelError> {
    let listener = TcpListener::bind((TunnelEndpoint::HOST, 0))
        .await
        .map_err(|error| TunnelError::new(format!("Could not listen on 127.0.0.1: {error}")))?;
    let port = listener
        .local_addr()
        .map_err(|error| TunnelError::new(format!("Could not read the tunnel port: {error}")))?
        .port();
    let host_key = Arc::new(Mutex::new(HostKeyState {
        pinned: resolved.host_key.clone(),
        ..HostKeyState::default()
    }));
    let tunnel = Arc::new(Tunnel {
        name,
        ssh: resolved,
        db_host,
        db_port,
        connection_id,
        port,
        timing,
        state: Mutex::new(TunnelState {
            client: None,
            sockets: HashMap::new(),
            idle_task: None,
        }),
        connect_lock: AsyncMutex::new(()),
        host_key,
        accept_task: Mutex::new(None),
        next_socket_id: AtomicU64::new(1),
        closed: AtomicBool::new(false),
    });

    // Accept loop: each socket is forwarded through its own SSH channel.
    let weak = Arc::downgrade(&tunnel);
    let accept_task = runtime_handle()
        .ok_or_else(|| TunnelError::new("The SSH tunnel needs a Tokio runtime."))?
        .spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((socket, peer)) => {
                        let Some(tunnel) = weak.upgrade() else {
                            break;
                        };
                        if tunnel.closed.load(Ordering::SeqCst) {
                            drop(socket);
                            break;
                        }
                        tunnel.handle_socket(socket, peer.port());
                    }
                    Err(error) => {
                        if weak.upgrade().is_none() {
                            break;
                        }
                        warn!("[powview] ssh tunnel local listener: {error}");
                    }
                }
            }
        });
    *tunnel
        .accept_task
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(accept_task);

    let result = async {
        let client = connect_ssh(&tunnel).await?;
        {
            tunnel
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .client = Some(Arc::clone(&client));
        }
        tunnel.remember_observed_host_key();
        if probe {
            probe_forward(&client, &tunnel.db_host, tunnel.db_port).await?;
        }
        Ok::<(), TunnelError>(())
    }
    .await;
    if let Err(error) = result {
        tunnel.close_entry(false);
        return Err(error);
    }
    tunnel.schedule_idle();
    Ok(tunnel)
}

async fn connect_ssh(tunnel: &Tunnel) -> Result<Arc<Handle<ClientHandler>>, TunnelError> {
    if tunnel.closed.load(Ordering::SeqCst) {
        return Err(TunnelError::new("The SSH tunnel was closed."));
    }
    let handler = ClientHandler {
        host_key: Arc::clone(&tunnel.host_key),
    };
    let config = Arc::new(client::Config {
        keepalive_interval: Some(tunnel.timing.keepalive),
        ..client::Config::default()
    });
    let ssh = &tunnel.ssh;
    let ready = tokio::time::timeout(tunnel.timing.ready_timeout, async {
        let mut session = client::connect(config, (ssh.host.as_str(), ssh.port), handler)
            .await
            .map_err(|error| ssh_error(tunnel, &error))?;

        let auth = match ssh.auth {
            SshAuth::Password => {
                let password = ssh.password.as_deref().ok_or_else(|| {
                    TunnelError::new(
                        "The SSH password is missing. Enter it in the connection settings.",
                    )
                })?;
                session
                    .authenticate_password(&ssh.user, password)
                    .await
                    .map_err(|error| ssh_error(tunnel, &error))?
            }
            SshAuth::Key => {
                let private_key = ssh.private_key.as_deref().ok_or_else(|| {
                    TunnelError::new(
                        "The SSH private key is missing. Add it in the connection settings.",
                    )
                })?;
                let key = decode_secret_key(private_key, ssh.passphrase.as_deref())
                    .map_err(|error| key_error(tunnel, &error))?;
                let hash_alg = session
                    .best_supported_rsa_hash()
                    .await
                    .map_err(|error| ssh_error(tunnel, &error))?
                    .flatten();
                session
                    .authenticate_publickey(
                        &ssh.user,
                        PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg),
                    )
                    .await
                    .map_err(|error| ssh_error(tunnel, &error))?
            }
        };
        if !auth.success() {
            return Err(TunnelError::new(format!(
                "SSH login failed for {}@{}. Check the user, password or key.",
                ssh.user, ssh.host
            )));
        }
        if tunnel.closed.load(Ordering::SeqCst) {
            let _ = session.disconnect(Disconnect::ByApplication, "", "").await;
            return Err(TunnelError::new("The SSH tunnel was closed."));
        }
        Ok(Arc::new(session))
    })
    .await;

    match ready {
        Ok(result) => result,
        Err(_) => Err(TunnelError::new(format!(
            "Could not reach the SSH server {}:{}: ETIMEDOUT",
            ssh.host, ssh.port
        ))),
    }
}

async fn probe_forward(
    client: &Arc<Handle<ClientHandler>>,
    db_host: &str,
    db_port: u16,
) -> Result<(), TunnelError> {
    let channel = client
        .channel_open_direct_tcpip(db_host, u32::from(db_port), TunnelEndpoint::HOST, 0)
        .await
        .map_err(|_| TunnelError::new(forward_message(db_host, db_port)))?;
    let _ = channel.eof().await;
    let _ = channel.close().await;
    Ok(())
}

fn forward_message(db_host: &str, db_port: u16) -> String {
    format!(
        "The SSH server could not reach {db_host}:{db_port}. The database host and port are resolved on the SSH server (often localhost:5432)."
    )
}

fn ssh_error(tunnel: &Tunnel, error: &RusshError) -> TunnelError {
    if let Some(message) = tunnel
        .host_key
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .error
        .clone()
    {
        return TunnelError::new(message);
    }
    TunnelError::new(ssh_message(error, &tunnel.ssh))
}

fn key_error(tunnel: &Tunnel, error: &russh::keys::Error) -> TunnelError {
    TunnelError::new(format!(
        "SSH connection to {}:{} failed: {error}",
        tunnel.ssh.host, tunnel.ssh.port
    ))
}

fn ssh_message(error: &RusshError, ssh: &ResolvedSsh) -> String {
    match error {
        RusshError::IO(error) => network_message(ssh, io_code(error), &error.to_string()),
        RusshError::ConnectionTimeout | RusshError::KeepaliveTimeout => {
            network_message(ssh, Some("ETIMEDOUT"), "ETIMEDOUT")
        }
        RusshError::HUP | RusshError::Disconnect => {
            "The SSH server closed the connection.".to_owned()
        }
        other => format!(
            "SSH connection to {}:{} failed: {other}",
            ssh.host, ssh.port
        ),
    }
}

fn network_message(ssh: &ResolvedSsh, code: Option<&str>, message: &str) -> String {
    let reason = code.unwrap_or(message);
    format!(
        "Could not reach the SSH server {}:{}: {reason}",
        ssh.host, ssh.port
    )
}

async fn resolve_ssh(ssh: &SshSettings) -> Result<ResolvedSsh, TunnelError> {
    let base = ResolvedSsh {
        host: ssh.host.clone(),
        port: ssh.port,
        user: ssh.user.clone(),
        auth: ssh.auth,
        password: None,
        private_key: None,
        passphrase: None,
        // An empty pin counts as no pin, like the reference's truthiness check:
        // the observed key is accepted and remembered instead of mismatching.
        host_key: ssh
            .host_key
            .as_deref()
            .filter(|key| !key.is_empty())
            .map(str::to_owned),
    };
    if ssh.auth == SshAuth::Password {
        let password = if let Some(name) = non_empty(ssh.password_env.as_deref()) {
            Some(from_env(name, "password")?)
        } else if let Some(stored) = non_empty(ssh.password.as_deref()) {
            Some(
                crate::secret::decrypt_secret(stored)
                    .map_err(|error| TunnelError::new(error.to_string()))?,
            )
        } else {
            None
        };
        let Some(password) = password else {
            return Err(TunnelError::new(
                "The SSH password is missing. Enter it in the connection settings.",
            ));
        };
        return Ok(ResolvedSsh {
            password: Some(password),
            ..base
        });
    }

    let private_key = if let Some(file) = non_empty(ssh.private_key_file.as_deref()) {
        Some(key_from_file(file).await?)
    } else if let Some(name) = non_empty(ssh.private_key_env.as_deref()) {
        Some(from_env(name, "private key")?)
    } else if let Some(stored) = non_empty(ssh.private_key.as_deref()) {
        Some(
            crate::secret::decrypt_secret(stored)
                .map_err(|error| TunnelError::new(error.to_string()))?,
        )
    } else {
        None
    };
    let Some(private_key) = private_key else {
        return Err(TunnelError::new(
            "The SSH private key is missing. Add it in the connection settings.",
        ));
    };
    let passphrase = if let Some(name) = non_empty(ssh.passphrase_env.as_deref()) {
        std::env::var(name).ok().filter(|value| !value.is_empty())
    } else if let Some(stored) = non_empty(ssh.passphrase.as_deref()) {
        Some(
            crate::secret::decrypt_secret(stored)
                .map_err(|error| TunnelError::new(error.to_string()))?,
        )
    } else {
        None
    };
    Ok(ResolvedSsh {
        private_key: Some(private_key),
        passphrase,
        ..base
    })
}

fn from_env(name: &str, what: &str) -> Result<String, TunnelError> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            TunnelError::new(format!(
                "The SSH {what} is not set. Set the environment variable {name}."
            ))
        })
}

async fn key_from_file(file: &str) -> Result<String, TunnelError> {
    tokio::fs::read_to_string(file).await.map_err(|error| {
        TunnelError::new(format!(
            "Could not read the SSH private key file {file}: {}",
            file_error_message(file, &error)
        ))
    })
}

fn file_error_message(file: &str, error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::NotFound => {
            format!("ENOENT: no such file or directory, open '{file}'")
        }
        std::io::ErrorKind::PermissionDenied => {
            format!("EACCES: permission denied, open '{file}'")
        }
        _ => error.to_string(),
    }
}

fn runtime_handle() -> Option<tokio::runtime::Handle> {
    tokio::runtime::Handle::try_current().ok()
}

fn disconnect_client(client: Arc<Handle<ClientHandler>>) {
    if let Some(handle) = runtime_handle() {
        handle.spawn(async move {
            let _ = client.disconnect(Disconnect::ByApplication, "", "").await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ssh() -> SshSettings {
        SshSettings {
            host: "bastion.example.com".to_owned(),
            port: 22,
            user: "deploy".to_owned(),
            auth: SshAuth::Password,
            password: None,
            private_key: None,
            passphrase: None,
            host_key: None,
            password_env: None,
            private_key_env: None,
            private_key_file: None,
            passphrase_env: None,
        }
    }

    #[tokio::test]
    async fn missing_secrets_use_the_reference_messages() {
        let error = resolve_ssh(&ssh()).await.expect_err("no password");
        assert_eq!(
            error.to_string(),
            "The SSH password is missing. Enter it in the connection settings."
        );

        let key = SshSettings {
            auth: SshAuth::Key,
            ..ssh()
        };
        let error = resolve_ssh(&key).await.expect_err("no key");
        assert_eq!(
            error.to_string(),
            "The SSH private key is missing. Add it in the connection settings."
        );
    }

    #[tokio::test]
    async fn environment_secrets_win_and_are_required() {
        let name = "POWVIEW_TEST_SSH_PASSWORD_MISSING_FOR_SURE";
        // SAFETY: tests run in one process; this variable is unique to this test.
        unsafe { std::env::remove_var(name) };
        let configured = SshSettings {
            password_env: Some(name.to_owned()),
            ..ssh()
        };
        let error = resolve_ssh(&configured).await.expect_err("env missing");
        assert_eq!(
            error.to_string(),
            format!("The SSH password is not set. Set the environment variable {name}.")
        );

        // SAFETY: unique variable, restored by the test.
        unsafe { std::env::set_var(name, "from-env") };
        let resolved = resolve_ssh(&configured).await.expect("env password");
        assert_eq!(resolved.password.as_deref(), Some("from-env"));
        // SAFETY: same variable.
        unsafe { std::env::remove_var(name) };
    }

    #[tokio::test]
    async fn missing_key_file_uses_the_node_error_shape() {
        let configured = SshSettings {
            auth: SshAuth::Key,
            private_key_file: Some("/definitely/not/here".to_owned()),
            ..ssh()
        };
        let error = resolve_ssh(&configured).await.expect_err("missing file");
        assert_eq!(
            error.to_string(),
            "Could not read the SSH private key file /definitely/not/here: ENOENT: no such file or directory, open '/definitely/not/here'"
        );
    }

    #[test]
    fn forward_message_matches_the_reference() {
        assert_eq!(
            forward_message("db.internal", 5432),
            "The SSH server could not reach db.internal:5432. The database host and port are resolved on the SSH server (often localhost:5432)."
        );
    }

    #[test]
    fn network_errors_map_to_the_reference_codes() {
        let ssh = ResolvedSsh {
            host: "bastion".to_owned(),
            port: 22,
            user: "u".to_owned(),
            auth: SshAuth::Password,
            password: Some("p".to_owned()),
            private_key: None,
            passphrase: None,
            host_key: None,
        };
        assert_eq!(
            ssh_message(
                &RusshError::IO(std::io::Error::from(std::io::ErrorKind::ConnectionRefused)),
                &ssh
            ),
            "Could not reach the SSH server bastion:22: ECONNREFUSED"
        );
        assert_eq!(
            ssh_message(&RusshError::HUP, &ssh),
            "The SSH server closed the connection."
        );
        assert_eq!(
            ssh_message(&RusshError::UnknownKey, &ssh),
            "SSH connection to bastion:22 failed: Unknown server key"
        );
    }
}
