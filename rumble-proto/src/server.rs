//! The session server: a relay that forwards each participant's Opus frames to
//! every other participant.
//!
//! The server is a *forwarder*, not a mixer — it never decodes. It stamps the
//! authoritative source id onto each datagram and passes the payload through
//! untouched, which keeps latency and CPU independent of how many people are in
//! the session and leaves per-speaker volume, muting, and loss detection to the
//! receivers.
//!
//! The host is a full participant, not a bystander: it gets a session id like
//! everyone else, its microphone is relayed to the clients via
//! [`SessionServer::broadcast_local_audio`], and everyone else's audio is decoded
//! into the [`Mixer`] it was constructed with. That is what lets the GUI host a
//! session and take part in it at the same time.
//!
//! Two planes, one port:
//!
//! * A TCP listener accepts control connections. Each gets a thread that runs
//!   the join handshake and then blocks reading, so a dropped connection is
//!   noticed immediately and becomes a `LEFT` broadcast.
//! * A UDP socket receives audio. `BIND` datagrams teach the server which
//!   endpoint belongs to which session id; `AUDIO` datagrams are fanned out.

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rumble_core::crypto::{
    self, AudioCipher, ControlCipher, Keypair, DIR_CLIENT_TO_SERVER, DIR_SERVER_TO_CLIENT, KEY_LEN,
    TOKEN_LEN,
};
use rumble_core::mixer::Mixer;
use rumble_core::session::{self, AudioParams, Control, Datagram, Participant, SESSION_VERSION};

use crate::event::SessionEvent;

/// Session id the host itself always takes; clients are numbered from there up.
pub const HOST_ID: u32 = 1;

/// How long a fresh connection has to send its `JOIN` before we hang up. Stops a
/// peer that connects and says nothing from holding a thread indefinitely.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a control-channel write may block before we consider the peer dead.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the UDP receive blocks before looping, so shutdown is prompt.
const UDP_READ_TIMEOUT: Duration = Duration::from_millis(200);
/// How often the accept loop polls when no connection is pending.
const ACCEPT_POLL: Duration = Duration::from_millis(100);
/// Largest datagram we will read.
const MAX_DATAGRAM: usize = 4096;
/// Refuse further joins past this many clients, so a runaway cannot exhaust
/// threads and file descriptors.
const MAX_CLIENTS: usize = 64;
/// Extra connection slots allowed for in-flight handshakes so an unauthenticated
/// TCP flood cannot spawn unbounded OS threads.
const MAX_PENDING_HANDSHAKES: usize = 16;
/// How often to probe each client on the control channel.
///
/// The point is as much to keep the connection *busy* as to prove anyone is
/// alive. A control channel only carries joins and departures, so between them it
/// would sit perfectly silent — and a silent TCP connection is what lets a stray
/// socket timeout, a firewall's idle-connection reaping, or a NAT dropping its
/// mapping tear down a session that is working fine. Well under any such timeout.
const PING_INTERVAL: Duration = Duration::from_secs(2);
/// Drop a client that has not answered a probe for this long. Catches a machine
/// that vanished without closing its connection — powered off, or unplugged —
/// which would otherwise sit in everyone's roster forever.
const PEER_TIMEOUT: Duration = Duration::from_secs(15);
/// How often the keepalive thread wakes to check its schedule.
const KEEPALIVE_POLL: Duration = Duration::from_millis(250);
/// Close a source's talk spurt if nothing arrives for this long, in case its
/// end-of-talkburst datagram was the one that got lost.
const SOURCE_IDLE: Duration = Duration::from_millis(400);
/// Forget a source entirely after this long without audio.
const SOURCE_FORGET: Duration = Duration::from_secs(30);

/// Tuning knobs for [`SessionServer::start_with_config`].
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub ping_interval: Duration,
    pub peer_timeout: Duration,
    pub max_clients: usize,
    /// Optional room password; when set and non-empty, clients must prove
    /// knowledge of it during the X25519 handshake.
    pub password: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            ping_interval: PING_INTERVAL,
            peer_timeout: PEER_TIMEOUT,
            max_clients: MAX_CLIENTS,
            password: None,
        }
    }
}

/// Encrypted write half of one peer's TCP control connection.
struct ControlTx {
    stream: TcpStream,
    cipher: ControlCipher,
}

impl ControlTx {
    fn write_body(&mut self, plain_body: &[u8]) -> io::Result<()> {
        session::write_encrypted_body(&mut self.stream, plain_body, &mut self.cipher)
    }

    fn write_message(&mut self, message: &Control) -> io::Result<()> {
        message.write_encrypted(&mut self.stream, &mut self.cipher)
    }

    fn shutdown(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

/// One connected client.
struct Peer {
    name: String,
    /// Encrypted control channel. Behind a mutex because several threads
    /// broadcast on it and nonces must stay strictly ordered with TCP writes.
    control: Arc<Mutex<ControlTx>>,
    /// Kept so shutdown can unblock this peer's blocked reader.
    shutdown: TcpStream,
    /// Where to send this peer's audio, once it has told us via `BIND`.
    endpoint: Option<SocketAddr>,
    /// Address its control connection came from.
    control_ip: IpAddr,
    /// Random 128-bit secret token required in `BIND` datagrams.
    bind_token: [u8; TOKEN_LEN],
    /// When we last received anything on its control channel — a `PONG`, today.
    last_heard: Instant,
}

/// Peers indexed both ways: by session id for the roster and control plane, and
/// by UDP endpoint so an arriving datagram can be attributed in one lookup.
#[derive(Default)]
struct Registry {
    peers: HashMap<u32, Peer>,
    by_endpoint: HashMap<SocketAddr, u32>,
}

impl Registry {
    /// Point a session's audio at `endpoint`, replacing any previous one (a NAT
    /// rebinding, or a client that restarted).
    fn bind_endpoint(&mut self, id: u32, endpoint: SocketAddr) {
        if !self.peers.contains_key(&id) {
            return;
        }
        if self
            .peers
            .get(&id)
            .is_some_and(|p| p.endpoint == Some(endpoint))
        {
            return;
        }
        // If another peer previously owned this endpoint, clear its stale pointer
        // so `peers` and `by_endpoint` stay consistent.
        if let Some(prev_owner) = self.by_endpoint.insert(endpoint, id) {
            if prev_owner != id {
                if let Some(other) = self.peers.get_mut(&prev_owner) {
                    if other.endpoint == Some(endpoint) {
                        other.endpoint = None;
                    }
                }
            }
        }
        if let Some(peer) = self.peers.get_mut(&id) {
            if let Some(previous) = peer.endpoint.replace(endpoint) {
                if self.by_endpoint.get(&previous) == Some(&id) {
                    self.by_endpoint.remove(&previous);
                }
            }
        }
    }

    fn remove(&mut self, id: u32) -> Option<Peer> {
        let peer = self.peers.remove(&id)?;
        if let Some(endpoint) = peer.endpoint {
            self.by_endpoint.remove(&endpoint);
        }
        Some(peer)
    }
}

/// State shared between the accept thread, the per-peer threads, and the UDP
/// relay thread.
struct Shared {
    running: AtomicBool,
    next_id: AtomicU32,
    active_conns: AtomicUsize,
    registry: Mutex<Registry>,
    udp: UdpSocket,
    params: AudioParams,
    /// `None` in headless dedicated-relay mode (no local audio decoding).
    mixer: Option<Arc<Mixer>>,
    events: Mutex<Sender<SessionEvent>>,
    /// `None` in headless dedicated-relay mode (host is not a participant).
    host: Option<Participant>,
    config: ServerConfig,
    audio_key: [u8; KEY_LEN],
    audio_cipher: AudioCipher,
}

/// Releases one connection slot from `Shared::active_conns` on drop.
struct ConnSlotGuard {
    shared: Arc<Shared>,
}

impl Drop for ConnSlotGuard {
    fn drop(&mut self) {
        self.shared.active_conns.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Shared {
    fn try_acquire_conn_slot(self: &Arc<Self>) -> Option<ConnSlotGuard> {
        let limit = self
            .config
            .max_clients
            .saturating_add(MAX_PENDING_HANDSHAKES);
        let mut current = self.active_conns.load(Ordering::Relaxed);
        loop {
            if current >= limit {
                return None;
            }
            match self.active_conns.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Some(ConnSlotGuard {
                        shared: self.clone(),
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }

    fn emit(&self, event: SessionEvent) {
        // A dropped receiver just means nobody is listening any more.
        let _ = self.events.lock().unwrap().send(event);
    }

    /// Everyone in the session (host included if participating), ordered by id.
    fn roster_from_registry(&self, registry: &Registry) -> Vec<Participant> {
        let mut roster =
            Vec::with_capacity(registry.peers.len() + usize::from(self.host.is_some()));
        if let Some(host) = &self.host {
            roster.push(host.clone());
        }
        roster.extend(registry.peers.iter().map(|(&id, peer)| Participant {
            id,
            name: peer.name.clone(),
        }));
        roster.sort_by_key(|participant| participant.id);
        roster
    }

    /// Everyone in the session, host included, ordered by session id.
    fn roster(&self) -> Vec<Participant> {
        let registry = self.registry.lock().unwrap();
        self.roster_from_registry(&registry)
    }

    /// Send one encrypted control message to every peer except `skip`.
    ///
    /// Never holds the `registry` lock across TCP writes, so a single stalled
    /// client cannot freeze audio relaying, joins, or keepalive reaping.
    fn broadcast(&self, message: &Control, skip: Option<u32>) {
        let mut plain = Vec::with_capacity(64);
        message.encode_body(&mut plain);

        let targets: Vec<Arc<Mutex<ControlTx>>> = {
            let registry = self.registry.lock().unwrap();
            registry
                .peers
                .iter()
                .filter(|(&id, _)| Some(id) != skip)
                .map(|(_, peer)| peer.control.clone())
                .collect()
        };

        for control in targets {
            let mut tx = control.lock().unwrap();
            if tx.write_body(&plain).is_err() {
                // Force the peer's reader thread to notice and run `depart`.
                tx.shutdown();
            }
        }
    }

    /// Relay one serialized AUDIO datagram to every peer except `from`.
    fn relay(&self, datagram: &[u8], from: Option<u32>, endpoints: &mut Vec<SocketAddr>) {
        endpoints.clear();
        {
            let registry = self.registry.lock().unwrap();
            for (&id, peer) in registry.peers.iter() {
                if Some(id) == from {
                    continue;
                }
                if let Some(endpoint) = peer.endpoint {
                    endpoints.push(endpoint);
                }
            }
        }
        for &endpoint in endpoints.iter() {
            let _ = self.udp.send_to(datagram, endpoint);
        }
    }
}

/// A running session server.
pub struct SessionServer {
    shared: Arc<Shared>,
    /// Serialized audio scratch, so relaying the host's own frames does not
    /// allocate per frame.
    scratch: Mutex<Vec<u8>>,
    accept: Option<JoinHandle<()>>,
    relay: Option<JoinHandle<()>>,
    keepalive: Option<JoinHandle<()>>,
    local_addr: SocketAddr,
}

impl SessionServer {
    /// Bind `addr` for both TCP control and UDP audio, and start serving.
    ///
    /// `host_name` is the display name of the participant hosting the session.
    /// Audio the clients send is decoded into `mixer`, whose parameters become
    /// the parameters every client is told to use.
    pub fn start(
        addr: &str,
        host_name: &str,
        mixer: Arc<Mixer>,
    ) -> io::Result<(Self, Receiver<SessionEvent>)> {
        Self::start_with_config(addr, host_name, mixer, ServerConfig::default())
    }

    /// Like [`SessionServer::start`], with custom keepalive and client-limit settings.
    pub fn start_with_config(
        addr: &str,
        host_name: &str,
        mixer: Arc<Mixer>,
        config: ServerConfig,
    ) -> io::Result<(Self, Receiver<SessionEvent>)> {
        let params = mixer.params();
        let host = Participant {
            id: HOST_ID,
            name: session::normalize_name(host_name, "host"),
        };
        Self::start_inner(addr, params, Some(host), Some(mixer), config)
    }

    /// Start a headless dedicated relay server that does not participate in
    /// audio and requires no audio hardware or [`Mixer`].
    pub fn start_headless(
        addr: &str,
        params: AudioParams,
        config: ServerConfig,
    ) -> io::Result<(Self, Receiver<SessionEvent>)> {
        params.validate()?;
        Self::start_inner(addr, params, None, None, config)
    }

    fn start_inner(
        addr: &str,
        params: AudioParams,
        host: Option<Participant>,
        mixer: Option<Arc<Mixer>>,
        config: ServerConfig,
    ) -> io::Result<(Self, Receiver<SessionEvent>)> {
        let listener = TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;

        // Take the UDP port the TCP listener actually got, so binding port 0
        // still lands both planes on the same port.
        let udp = UdpSocket::bind(local_addr)?;
        udp.set_read_timeout(Some(UDP_READ_TIMEOUT))?;

        let audio_key = crypto::random_bytes::<KEY_LEN>()?;
        let audio_cipher = AudioCipher::new(&audio_key);

        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            running: AtomicBool::new(true),
            next_id: AtomicU32::new(HOST_ID + 1),
            active_conns: AtomicUsize::new(0),
            registry: Mutex::new(Registry::default()),
            udp,
            params,
            mixer,
            events: Mutex::new(tx),
            host,
            config,
            audio_key,
            audio_cipher,
        });

        let accept = {
            let shared = shared.clone();
            thread::spawn(move || accept_loop(shared, listener))
        };
        let relay = {
            let shared = shared.clone();
            thread::spawn(move || relay_loop(shared))
        };
        let keepalive = {
            let shared = shared.clone();
            thread::spawn(move || keepalive_loop(shared))
        };

        Ok((
            Self {
                shared,
                scratch: Mutex::new(Vec::with_capacity(4096)),
                accept: Some(accept),
                relay: Some(relay),
                keepalive: Some(keepalive),
                local_addr,
            },
            rx,
        ))
    }

    /// The host's own session id.
    pub fn local_id(&self) -> u32 {
        HOST_ID
    }

    /// The address actually bound, useful when the caller asked for port 0.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The audio parameters every participant in this session uses.
    pub fn params(&self) -> AudioParams {
        self.shared.params
    }

    /// Everyone in the session, host included, ordered by session id.
    pub fn roster(&self) -> Vec<Participant> {
        self.shared.roster()
    }

    /// Number of connected clients, not counting the host.
    pub fn client_count(&self) -> usize {
        self.shared.registry.lock().unwrap().peers.len()
    }

    /// Relay one locally-captured Opus frame to every connected client.
    ///
    /// `flags` carries [`session::FLAG_END_OF_TALKBURST`] on the last frame of a
    /// talk spurt, exactly as a client's frames do.
    pub fn broadcast_local_audio(&self, seq: u32, flags: u8, opus: &[u8]) {
        let mut scratch = self.scratch.lock().unwrap();
        if self
            .shared
            .audio_cipher
            .seal_audio(HOST_ID, seq, flags, opus, &mut scratch)
            .is_ok()
        {
            let mut endpoints = Vec::new();
            self.shared.relay(&scratch, None, &mut endpoints);
        }
    }

    /// Stop serving: refuse the listener, hang up on every client, and wait for
    /// the accept and relay threads to finish.
    pub fn shutdown(&mut self) {
        self.shared.running.store(false, Ordering::Relaxed);

        // Unblock every peer thread by shutting its socket down. Their own
        // cleanup removes them from the registry.
        {
            let registry = self.shared.registry.lock().unwrap();
            for peer in registry.peers.values() {
                let _ = peer.shutdown.shutdown(Shutdown::Both);
            }
        }

        for handle in [self.accept.take(), self.relay.take(), self.keepalive.take()]
            .into_iter()
            .flatten()
        {
            let _ = handle.join();
        }
        if let Some(mixer) = &self.shared.mixer {
            mixer.clear();
        }
    }
}

impl Drop for SessionServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------
// Control plane
// ---------------------------------------------------------------------------

/// Poll for control connections, handing each to its own thread.
fn accept_loop(shared: Arc<Shared>, listener: TcpListener) {
    while shared.running.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, peer_addr)) => {
                // Bound concurrent pre-handshake + active peer threads so an
                // unauthenticated connection flood cannot exhaust OS threads.
                let Some(slot) = shared.try_acquire_conn_slot() else {
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                };
                // An accepted socket inherits the listener's non-blocking mode
                // on some platforms; put it back into blocking mode so the peer
                // thread can block on a read rather than spinning on WouldBlock.
                stream.set_nonblocking(false).ok();
                let shared = shared.clone();
                // Detached: the peer thread exits when its socket closes, which
                // `shutdown` forces. Nothing waits on its result.
                thread::spawn(move || {
                    let _slot = slot;
                    if let Err(e) = serve_peer(&shared, stream, peer_addr) {
                        if shared.running.load(Ordering::Relaxed) {
                            tracing::warn!(peer = %peer_addr, error = %e, "session peer error");
                        }
                    }
                });
            }
            Err(ref e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(ACCEPT_POLL),
            Err(e) => {
                if shared.running.load(Ordering::Relaxed) {
                    tracing::warn!(error = %e, "failed to accept session connection");
                    // Transient errors (e.g. ECONNABORTED, EMFILE) must not
                    // permanently stop the server from accepting new peers.
                    thread::sleep(ACCEPT_POLL);
                }
            }
        }
    }
}

/// Run one client's whole lifetime: handshake, then block reading until the
/// connection ends, then announce the departure.
fn serve_peer(shared: &Arc<Shared>, stream: TcpStream, peer_addr: SocketAddr) -> io::Result<()> {
    stream.set_nodelay(true).ok();

    // Bound the handshake on the handle we will actually read from: a read
    // timeout belongs to the handle rather than the shared socket on Windows, so
    // setting it on one clone and clearing it on another leaves this reader
    // waking up every few seconds for the life of the connection.
    let mut reader = stream.try_clone()?;
    reader.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;

    let mut scratch = Vec::new();
    let join = match Control::read(&mut reader, &mut scratch) {
        Ok(message) => message,
        // A peer that connects and hangs up without joining — a port scan, or a
        // client that changed its mind — is not worth reporting.
        Err(ref e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(()),
        Err(e) => return Err(e),
    };
    let (name, client_pub) = match join {
        Control::Join {
            version,
            name,
            client_pub,
        } => {
            if version != SESSION_VERSION {
                let reason = format!(
                    "server speaks session protocol v{SESSION_VERSION}, client speaks v{version}"
                );
                reject(&stream, &reason);
                return Ok(());
            }
            (session::normalize_name(&name, "guest"), client_pub)
        }
        other => {
            reject(&stream, "expected a JOIN message");
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("first control message was {other:?}, not JOIN"),
            ));
        }
    };

    // Ephemeral X25519 key exchange + optional room-password authentication.
    let server_kp = Keypair::generate()?;
    let server_pub = server_kp.public_bytes();
    let shared_secret = match server_kp.diffie_hellman(client_pub) {
        Ok(ss) => ss,
        Err(_) => {
            reject(&stream, "invalid key exchange");
            return Ok(());
        }
    };
    let password = shared.config.password.as_deref().filter(|p| !p.is_empty());
    let auth_required = password.is_some();
    let keys = crypto::derive_handshake_keys(&shared_secret, &client_pub, &server_pub, password);

    let mut plain_writer = stream.try_clone()?;
    plain_writer.set_write_timeout(Some(WRITE_TIMEOUT)).ok();
    Control::ServerHello {
        server_pub,
        auth_required,
    }
    .write(&mut plain_writer)?;

    let client_proof = match Control::read(&mut reader, &mut scratch)? {
        Control::Auth { proof } => proof,
        other => {
            reject(&stream, "expected an AUTH message");
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("expected AUTH, got {other:?}"),
            ));
        }
    };
    if !crypto::ct_eq(&client_proof, &*keys.client_auth_proof) {
        reject(&stream, "invalid room password");
        return Ok(());
    }

    // The handshake is over; from here a client may be silent for as long as it
    // likes, and a blocked read is exactly how we detect it hanging up. Clear the
    // timeout on the same handle it was set on.
    reader.set_read_timeout(None)?;

    let mut rx_cipher = ControlCipher::new(&keys.c2s_key, DIR_CLIENT_TO_SERVER);
    let tx_cipher = ControlCipher::new(&keys.s2c_key, DIR_SERVER_TO_CLIENT);
    let bind_token = crypto::random_bytes::<TOKEN_LEN>()?;

    let control = Arc::new(Mutex::new(ControlTx {
        stream: plain_writer,
        cipher: tx_cipher,
    }));

    // Hold the new peer's write lock across registration and the initial
    // Auth + encrypted Welcome/Roster writes so no concurrent Ping or Joined
    // broadcast can arrive ahead of Welcome/Roster on the wire.
    let mut tx = control.lock().unwrap();

    let (id, roster) = {
        let mut registry = shared.registry.lock().unwrap();
        if registry.peers.len() >= shared.config.max_clients {
            drop(registry);
            drop(tx);
            reject(&stream, "session is full");
            return Ok(());
        }
        let roster = shared.roster_from_registry(&registry);
        let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
        registry.peers.insert(
            id,
            Peer {
                name: name.clone(),
                control: control.clone(),
                shutdown: stream.try_clone()?,
                endpoint: None,
                control_ip: peer_addr.ip(),
                bind_token,
                last_heard: Instant::now(),
            },
        );
        (id, roster)
    };
    let participant = Participant {
        id,
        name: name.clone(),
    };

    // Confirm mutual authentication (plaintext), then switch to encrypted frames
    // for WELCOME and ROSTER.
    let welcome = Control::Welcome {
        id,
        params: shared.params,
        bind_token,
        audio_key: shared.audio_key,
    };
    let handshake_result = Control::Auth {
        proof: *keys.server_auth_proof,
    }
    .write(&mut tx.stream)
    .and_then(|()| tx.write_message(&welcome))
    .and_then(|()| tx.write_message(&Control::Roster(roster)));
    drop(tx);

    if let Err(e) = handshake_result {
        depart(shared, id);
        return Err(e);
    }

    // Tell everyone else, and the application hosting us.
    shared.broadcast(&Control::Joined(participant.clone()), Some(id));
    shared.emit(SessionEvent::Joined(participant));

    // Clients answer our probes and otherwise say nothing; this read is how we
    // learn they left. A timeout is not a departure — only a closed or broken
    // connection is.
    loop {
        match Control::read_encrypted(&mut reader, &mut rx_cipher, &mut scratch) {
            Ok(_) => {
                // Anything at all — a PONG, today — proves they are still there.
                if let Some(peer) = shared.registry.lock().unwrap().peers.get_mut(&id) {
                    peer.last_heard = Instant::now();
                }
            }
            Err(ref e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                continue;
            }
            Err(_) => break,
        }
    }

    depart(shared, id);
    Ok(())
}

/// Best-effort refusal: tell the peer why, then hang up.
fn reject(stream: &TcpStream, reason: &str) {
    let mut stream = stream;
    let _ = Control::Reject {
        reason: reason.to_string(),
    }
    .write(&mut stream);
    let _ = stream.shutdown(Shutdown::Both);
}

/// Probe every client on a schedule, and drop the ones that stop answering.
fn keepalive_loop(shared: Arc<Shared>) {
    let mut last_ping = Instant::now();
    let poll = KEEPALIVE_POLL.min(shared.config.ping_interval.max(Duration::from_millis(10)));

    while shared.running.load(Ordering::Relaxed) {
        if last_ping.elapsed() >= shared.config.ping_interval {
            shared.broadcast(&Control::Ping, None);
            last_ping = Instant::now();

            // Collect first, then depart: `depart` takes the registry lock too.
            let stale: Vec<u32> = {
                let registry = shared.registry.lock().unwrap();
                registry
                    .peers
                    .iter()
                    .filter(|(_, peer)| peer.last_heard.elapsed() > shared.config.peer_timeout)
                    .map(|(&id, _)| id)
                    .collect()
            };
            for id in stale {
                tracing::info!(session_id = id, "peer stopped answering; dropping");
                depart(&shared, id);
            }
        }
        thread::sleep(poll);
    }
}

/// Remove a peer and announce it, both to the other clients and to the host.
fn depart(shared: &Arc<Shared>, id: u32) {
    let Some(peer) = shared.registry.lock().unwrap().remove(id) else {
        return; // already cleaned up
    };
    // Usually already closed — this peer's own thread saw the read fail and
    // called us. When the keepalive reaper calls us instead, the peer's thread is
    // still blocked on a read, and this is what frees it.
    let _ = peer.shutdown.shutdown(Shutdown::Both);
    if let Some(mixer) = &shared.mixer {
        mixer.remove(id);
    }
    shared.broadcast(&Control::Left { id }, Some(id));
    shared.emit(SessionEvent::Left(Participant {
        id,
        name: peer.name,
    }));
}

// ---------------------------------------------------------------------------
// Audio plane
// ---------------------------------------------------------------------------

/// Receive audio datagrams, fan them out, and decode them for the host.
fn relay_loop(shared: Arc<Shared>) {
    let mut buf = vec![0u8; MAX_DATAGRAM];
    let mut plain_opus = Vec::with_capacity(4096);
    let mut endpoints = Vec::with_capacity(16);
    let mut last_sweep = Instant::now();

    while shared.running.load(Ordering::Relaxed) {
        // The host plays the session too, so its mixer needs the same
        // housekeeping a client's does: retire talk spurts whose terminator went
        // missing, and forget sources long gone.
        if last_sweep.elapsed() >= SOURCE_IDLE {
            if let Some(mixer) = &shared.mixer {
                mixer.sweep(SOURCE_IDLE, SOURCE_FORGET);
            }
            last_sweep = Instant::now();
        }

        let (len, from) = match shared.udp.recv_from(&mut buf) {
            Ok(v) => v,
            Err(ref e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock
                        | ErrorKind::TimedOut
                        | ErrorKind::Interrupted
                        | ErrorKind::ConnectionReset
                ) =>
            {
                // On Windows an ICMP port-unreachable from a closed peer surfaces
                // here as WSAECONNRESET (`ConnectionReset`); keep relaying.
                continue;
            }
            Err(e) => {
                if shared.running.load(Ordering::Relaxed) {
                    tracing::warn!(error = %e, "session audio receive error");
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                return;
            }
        };

        // Attribute the datagram before parsing its body, since `BIND` is the
        // one message that arrives from a not-yet-known endpoint.
        match session::parse_datagram(&buf[..len]) {
            Some(Datagram::Bind { id, token }) => handle_bind(&shared, id, token, from),
            Some(Datagram::Audio {
                src: claimed_src, ..
            }) => {
                let Some(src) = endpoint_owner(&shared, from) else {
                    continue; // audio from an endpoint that never bound
                };
                if claimed_src != src {
                    continue; // reject forged source id
                }
                // Authenticate and decrypt before fanning out so forged or
                // corrupt datagrams are never amplified to other peers.
                let Ok((_, seq, flags)) =
                    shared.audio_cipher.open_audio(&buf[..len], &mut plain_opus)
                else {
                    continue;
                };
                // Relay the authenticated encrypted datagram BEFORE decoding
                // Opus for the host so clients don't wait on host decoding.
                shared.relay(&buf[..len], Some(src), &mut endpoints);
                // The host hears everyone else (skipped in headless relay mode).
                if let Some(mixer) = &shared.mixer {
                    if let Err(e) = mixer.push_audio(src, seq, flags, &plain_opus) {
                        tracing::debug!(session_id = src, error = %e, "failed to decode audio");
                    }
                }
            }
            None => continue,
        }
    }
}

/// Honour a `BIND` only when it comes from the peer's control IP AND carries
/// the peer's secret 128-bit `bind_token` (preventing hijacking even behind
/// shared NAT or localhost).
fn handle_bind(shared: &Arc<Shared>, id: u32, token: [u8; TOKEN_LEN], from: SocketAddr) {
    let mut registry = shared.registry.lock().unwrap();
    match registry.peers.get(&id) {
        Some(peer) if peer.control_ip == from.ip() && crypto::ct_eq(&peer.bind_token, &token) => {
            registry.bind_endpoint(id, from);
        }
        Some(_) => tracing::warn!(session_id = id, from = %from, "ignoring unauthenticated BIND"),
        None => {} // unknown or stale session id
    }
}

fn endpoint_owner(shared: &Arc<Shared>, endpoint: SocketAddr) -> Option<u32> {
    shared
        .registry
        .lock()
        .unwrap()
        .by_endpoint
        .get(&endpoint)
        .copied()
}
