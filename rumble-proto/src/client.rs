//! The session client: join a server, learn who else is there, and exchange
//! audio with them.
//!
//! [`SessionClient::connect`] runs the whole handshake before returning, so a
//! caller that gets a client back already knows its session id, the audio
//! parameters to encode at, and the roster. A refusal from the server (version
//! mismatch, session full) comes back as an error carrying the server's reason
//! rather than a silent failure.
//!
//! Afterwards two threads run: one blocked on the control connection, turning
//! roster changes into [`SessionEvent`]s and noticing if the server goes away;
//! and one receiving audio datagrams and decoding them into the [`Mixer`].

use std::io::{self, ErrorKind};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rumble_core::crypto::{
    self, AudioCipher, ControlCipher, Keypair, DIR_CLIENT_TO_SERVER, DIR_SERVER_TO_CLIENT,
    TOKEN_LEN,
};
use rumble_core::mixer::Mixer;
use rumble_core::session::{self, AudioParams, Control, Participant, SESSION_VERSION};

use crate::event::SessionEvent;

/// How long to wait for the TCP connection and `WELCOME` before giving up.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a control-channel write may block when answering a `PING`.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Poll interval on the control read so we can notice a vanished server.
const CONTROL_READ_POLL: Duration = Duration::from_secs(1);
/// Drop the session if the server sends nothing (not even a `PING`) for this long.
const SERVER_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the UDP receive blocks before looping, so shutdown is prompt.
const UDP_READ_TIMEOUT: Duration = Duration::from_millis(200);
/// How often to re-send `BIND`, keeping the server's endpoint mapping (and any
/// NAT mapping along the way) alive through long silences.
const BIND_INTERVAL: Duration = Duration::from_secs(1);
/// `BIND`s sent back-to-back at startup, so the mapping survives some loss.
const BIND_BURST: usize = 5;
/// Largest datagram we will read.
const MAX_DATAGRAM: usize = 4096;
/// Close a source's talk spurt if nothing arrives for this long, in case its
/// end-of-talkburst datagram was the one that got lost.
const SOURCE_IDLE: Duration = Duration::from_millis(400);
/// Forget a source entirely after this long without audio.
const SOURCE_FORGET: Duration = Duration::from_secs(30);

/// Tuning knobs for [`SessionClient::connect_with_config`].
#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub connect_timeout: Duration,
    pub server_timeout: Duration,
    /// Optional room password when connecting to a password-protected host.
    pub password: Option<String>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            connect_timeout: HANDSHAKE_TIMEOUT,
            server_timeout: SERVER_TIMEOUT,
            password: None,
        }
    }
}

/// Encrypted write half of the client's TCP control connection.
struct ControlTx {
    stream: TcpStream,
    cipher: ControlCipher,
}

/// State shared between the caller and the client's two worker threads.
struct Shared {
    running: AtomicBool,
    id: u32,
    bind_token: [u8; TOKEN_LEN],
    params: AudioParams,
    /// Everyone in the session, this client included, ordered by session id.
    roster: Mutex<Vec<Participant>>,
    udp: UdpSocket,
    audio_cipher: AudioCipher,
    mixer: Arc<Mixer>,
    events: Mutex<Sender<SessionEvent>>,
    /// Serialized audio scratch, reused so sending does not allocate per frame.
    scratch: Mutex<Vec<u8>>,
    /// The control channel's encrypted write half, for answering server probes.
    control_tx: Mutex<ControlTx>,
    server_timeout: Duration,
}

impl Shared {
    fn emit(&self, event: SessionEvent) {
        let _ = self.events.lock().unwrap().send(event);
    }

    /// Answer a liveness probe. A failure here is not fatal on its own — the
    /// blocked read on the same connection is what actually detects a break.
    fn send_pong(&self) {
        let mut control = self.control_tx.lock().unwrap();
        let ControlTx { stream, cipher } = &mut *control;
        let _ = Control::Pong.write_encrypted(stream, cipher);
    }

    fn send_bind(&self) {
        let mut buf = [0u8; session::BIND_LEN];
        session::write_bind(&mut buf, self.id, &self.bind_token);
        let _ = self.udp.send(&buf);
    }

    fn has_participant(&self, id: u32) -> bool {
        self.roster.lock().unwrap().iter().any(|p| p.id == id)
    }

    /// Insert or update a participant; returns `true` if newly added.
    fn insert(&self, participant: Participant) -> bool {
        let mut roster = self.roster.lock().unwrap();
        match roster.iter_mut().find(|other| other.id == participant.id) {
            Some(existing) => {
                existing.name = participant.name;
                false
            }
            None => {
                roster.push(participant);
                roster.sort_by_key(|participant| participant.id);
                true
            }
        }
    }

    fn take(&self, id: u32) -> Option<Participant> {
        let mut roster = self.roster.lock().unwrap();
        let index = roster.iter().position(|other| other.id == id)?;
        Some(roster.remove(index))
    }
}

/// A live membership of a session.
pub struct SessionClient {
    shared: Arc<Shared>,
    /// Unblocks the control thread's blocked read at shutdown.
    control_shutdown: TcpStream,
    control: Option<JoinHandle<()>>,
    audio: Option<JoinHandle<()>>,
}

impl SessionClient {
    /// Connect to `addr`, join as `name`, and start exchanging audio.
    ///
    /// Audio from the other participants is decoded into `mixer`. The server
    /// dictates the audio parameters, so a caller should check
    /// [`SessionClient::params`] against what it built `mixer` and its encoder
    /// for, and reconnect with a matching pair if they differ.
    pub fn connect(
        addr: &str,
        name: &str,
        mixer: Arc<Mixer>,
    ) -> io::Result<(Self, Receiver<SessionEvent>)> {
        Self::connect_with_config(addr, name, mixer, ClientConfig::default())
    }

    /// Like [`SessionClient::connect`], with custom timeout settings.
    pub fn connect_with_config(
        addr: &str,
        name: &str,
        mixer: Arc<Mixer>,
        config: ClientConfig,
    ) -> io::Result<(Self, Receiver<SessionEvent>)> {
        let server = resolve(addr)?;
        let control = TcpStream::connect_timeout(&server, config.connect_timeout)?;
        control.set_nodelay(true).ok();

        let mut writer = control.try_clone()?;
        writer.set_write_timeout(Some(WRITE_TIMEOUT)).ok();
        let mut reader = control.try_clone()?;

        // Bound the handshake on the handle we will actually read from. A read
        // timeout belongs to the handle rather than the shared socket on Windows.
        reader.set_read_timeout(Some(config.connect_timeout))?;

        // Announce ourselves with an ephemeral X25519 public key.
        let client_kp = Keypair::generate()?;
        let client_pub = client_kp.public_bytes();
        Control::Join {
            version: SESSION_VERSION,
            name: session::normalize_name(name, "guest"),
            client_pub,
        }
        .write(&mut writer)?;

        // Expect SERVER_HELLO (or REJECT).
        let mut scratch = Vec::new();
        let (server_pub, auth_required) = match Control::read(&mut reader, &mut scratch)? {
            Control::ServerHello {
                server_pub,
                auth_required,
            } => (server_pub, auth_required),
            Control::Reject { reason } => {
                return Err(io::Error::new(
                    ErrorKind::ConnectionRefused,
                    format!("server refused the connection: {reason}"),
                ));
            }
            other => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("expected SERVER_HELLO, got {other:?}"),
                ));
            }
        };

        let password = config.password.as_deref().filter(|p| !p.is_empty());
        if auth_required && password.is_none() {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "server requires a room password",
            ));
        }

        let shared_secret = client_kp.diffie_hellman(server_pub)?;
        let keys =
            crypto::derive_handshake_keys(&shared_secret, &client_pub, &server_pub, password);

        // Prove knowledge of the shared secret + password.
        Control::Auth {
            proof: *keys.client_auth_proof,
        }
        .write(&mut writer)?;

        // Server either replies with mutual AUTH proof or REJECT.
        match Control::read(&mut reader, &mut scratch)? {
            Control::Auth { proof } => {
                if !crypto::ct_eq(&proof, &*keys.server_auth_proof) {
                    return Err(io::Error::new(
                        ErrorKind::PermissionDenied,
                        "server authentication proof failed",
                    ));
                }
            }
            Control::Reject { reason } => {
                return Err(io::Error::new(
                    ErrorKind::ConnectionRefused,
                    format!("server refused the connection: {reason}"),
                ));
            }
            other => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("expected AUTH confirmation, got {other:?}"),
                ));
            }
        }

        // Control channel is now authenticated and encrypted.
        let tx_cipher = ControlCipher::new(&keys.c2s_key, DIR_CLIENT_TO_SERVER);
        let mut rx_cipher = ControlCipher::new(&keys.s2c_key, DIR_SERVER_TO_CLIENT);

        // Expect encrypted WELCOME, then encrypted ROSTER.
        let (id, params, bind_token, audio_key) =
            match Control::read_encrypted(&mut reader, &mut rx_cipher, &mut scratch)? {
                Control::Welcome {
                    id,
                    params,
                    bind_token,
                    audio_key,
                } => {
                    params.validate()?;
                    (id, params, bind_token, audio_key)
                }
                Control::Reject { reason } => {
                    return Err(io::Error::new(
                        ErrorKind::ConnectionRefused,
                        format!("server refused the connection: {reason}"),
                    ));
                }
                other => {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        format!("expected WELCOME, got {other:?}"),
                    ));
                }
            };
        let peers = match Control::read_encrypted(&mut reader, &mut rx_cipher, &mut scratch)? {
            Control::Roster(peers) => peers,
            other => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("expected ROSTER, got {other:?}"),
                ));
            }
        };

        // Handshake done. Poll the control read periodically so we detect a
        // server that vanished silently without closing TCP (missing PINGs).
        let poll = CONTROL_READ_POLL.min(config.server_timeout.max(Duration::from_millis(50)));
        reader.set_read_timeout(Some(poll))?;

        // Audio socket. Connecting it means we only exchange datagrams with the
        // server, and lets `send` be used without repeating the address.
        let udp = UdpSocket::bind(local_bind_for(server))?;
        udp.connect(server)?;
        udp.set_read_timeout(Some(UDP_READ_TIMEOUT))?;

        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            running: AtomicBool::new(true),
            id,
            bind_token,
            params,
            roster: Mutex::new(Vec::new()),
            udp,
            audio_cipher: AudioCipher::new(&audio_key),
            mixer,
            events: Mutex::new(tx),
            scratch: Mutex::new(Vec::with_capacity(4096)),
            control_tx: Mutex::new(ControlTx {
                stream: writer,
                cipher: tx_cipher,
            }),
            server_timeout: config.server_timeout,
        });

        // Seed the roster: ourselves plus everyone the server listed. Existing
        // participants are reported as joins too, so a caller can build its view
        // from events alone.
        shared.insert(Participant {
            id,
            name: session::normalize_name(name, "guest"),
        });
        for peer in peers {
            shared.insert(peer.clone());
            shared.emit(SessionEvent::Joined(peer));
        }

        // Claim our UDP endpoint before any audio flows.
        for _ in 0..BIND_BURST {
            shared.send_bind();
        }

        let control_thread = {
            let shared = shared.clone();
            thread::spawn(move || control_loop(shared, reader, rx_cipher))
        };
        let audio_thread = {
            let shared = shared.clone();
            thread::spawn(move || audio_loop(shared))
        };

        Ok((
            Self {
                shared,
                control_shutdown: control,
                control: Some(control_thread),
                audio: Some(audio_thread),
            },
            rx,
        ))
    }

    /// This client's own session id, as assigned by the server.
    pub fn local_id(&self) -> u32 {
        self.shared.id
    }

    /// The audio parameters the server dictated.
    pub fn params(&self) -> AudioParams {
        self.shared.params
    }

    /// Everyone in the session, this client included, ordered by session id.
    pub fn roster(&self) -> Vec<Participant> {
        self.shared.roster.lock().unwrap().clone()
    }

    /// Whether the session is still up. Goes false when the server hangs up.
    pub fn is_connected(&self) -> bool {
        self.shared.running.load(Ordering::Relaxed)
    }

    /// Send one locally-captured Opus frame to the server for relaying.
    ///
    /// `flags` carries [`session::FLAG_END_OF_TALKBURST`] on the final frame of a
    /// talk spurt. Send errors are swallowed: a datagram that cannot leave is
    /// exactly the loss the receivers already tolerate, and tearing the session
    /// down over one would be worse.
    pub fn send_audio(&self, seq: u32, flags: u8, opus: &[u8]) {
        let mut scratch = self.shared.scratch.lock().unwrap();
        if self
            .shared
            .audio_cipher
            .seal_audio(self.shared.id, seq, flags, opus, &mut scratch)
            .is_ok()
        {
            let _ = self.shared.udp.send(&scratch);
        }
    }

    /// Leave the session and stop both worker threads.
    pub fn shutdown(&mut self) {
        self.shared.running.store(false, Ordering::Relaxed);
        // Unblock the control thread's read; the audio thread's receive times
        // out on its own.
        let _ = self.control_shutdown.shutdown(Shutdown::Both);
        if let Some(handle) = self.control.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.audio.take() {
            let _ = handle.join();
        }
        self.shared.mixer.clear();
    }
}

impl Drop for SessionClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Follow roster changes until the server hangs up or stops responding.
fn control_loop(shared: Arc<Shared>, mut reader: TcpStream, mut rx_cipher: ControlCipher) {
    let mut scratch = Vec::new();
    let mut last_heard = Instant::now();
    loop {
        match Control::read_encrypted(&mut reader, &mut rx_cipher, &mut scratch) {
            Ok(msg) => {
                last_heard = Instant::now();
                match msg {
                    Control::Joined(participant) => {
                        if shared.insert(participant.clone()) {
                            shared.emit(SessionEvent::Joined(participant));
                        }
                    }
                    Control::Left { id } => {
                        shared.mixer.remove(id);
                        if let Some(participant) = shared.take(id) {
                            shared.emit(SessionEvent::Left(participant));
                        }
                    }
                    Control::Roster(peers) => {
                        // Not sent today beyond the handshake, but treat a re-send as
                        // authoritative rather than ignoring it.
                        for peer in peers {
                            if shared.insert(peer.clone()) {
                                shared.emit(SessionEvent::Joined(peer));
                            }
                        }
                    }
                    Control::Ping => shared.send_pong(),
                    Control::Reject { reason } => {
                        finish(&shared, format!("server ended the session: {reason}"));
                        return;
                    }
                    // A message only a server would receive, or one a newer server knows
                    // about and we do not. Neither is a reason to hang up.
                    _ => continue,
                }
            }
            Err(ref e)
                if e.kind() == ErrorKind::WouldBlock
                    || e.kind() == ErrorKind::TimedOut
                    || e.kind() == ErrorKind::Interrupted =>
            {
                if !shared.running.load(Ordering::Relaxed) {
                    return;
                }
                if last_heard.elapsed() > shared.server_timeout {
                    finish(&shared, "server stopped responding".to_string());
                    return;
                }
                continue;
            }
            Err(e) => {
                let reason = if e.kind() == ErrorKind::UnexpectedEof {
                    "server closed the connection".to_string()
                } else {
                    // Include the classification as well as the OS text: the two
                    // together are what make a report like this actionable.
                    format!("control connection failed: {e} [kind {:?}]", e.kind())
                };
                finish(&shared, reason);
                return;
            }
        }
    }
}

/// Report the session as over, unless we are the ones who ended it.
fn finish(shared: &Arc<Shared>, reason: String) {
    if shared.running.swap(false, Ordering::Relaxed) {
        shared.emit(SessionEvent::Disconnected { reason });
    }
}

/// Receive audio, decode it into the mixer, and keep our endpoint mapping fresh.
fn audio_loop(shared: Arc<Shared>) {
    let mut buf = vec![0u8; MAX_DATAGRAM];
    let mut plain_opus = Vec::with_capacity(4096);
    let mut last_bind = Instant::now();
    let mut last_sweep = Instant::now();

    while shared.running.load(Ordering::Relaxed) {
        if last_bind.elapsed() >= BIND_INTERVAL {
            shared.send_bind();
            last_bind = Instant::now();
        }
        // Retire talk spurts whose terminator went missing, and forget sources
        // that have been gone a long time.
        if last_sweep.elapsed() >= SOURCE_IDLE {
            shared.mixer.sweep(SOURCE_IDLE, SOURCE_FORGET);
            last_sweep = Instant::now();
        }

        let len = match shared.udp.recv(&mut buf) {
            Ok(len) => len,
            Err(ref e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                continue;
            }
            // On Windows an ICMP port-unreachable surfaces here as a hard error
            // even though the socket is fine; keep going rather than going deaf.
            Err(_) => continue,
        };

        let Ok((src, seq, flags)) = shared.audio_cipher.open_audio(&buf[..len], &mut plain_opus)
        else {
            continue;
        };
        // The server never echoes our own audio back, and ignore any source id
        // not currently in the session roster (guards Mixer decoder allocations).
        if src == shared.id || !shared.has_participant(src) {
            continue;
        }
        if let Err(e) = shared.mixer.push_audio(src, seq, flags, &plain_opus) {
            tracing::debug!(session_id = src, error = %e, "failed to decode audio");
        }
    }
}

/// Resolve `addr` to a single socket address, preferring the first entry.
fn resolve(addr: &str) -> io::Result<SocketAddr> {
    addr.to_socket_addrs()?.next().ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("could not resolve '{addr}'"),
        )
    })
}

/// A wildcard local address in the same family as the server we are reaching.
fn local_bind_for(server: SocketAddr) -> SocketAddr {
    match server {
        SocketAddr::V4(_) => SocketAddr::from(([0, 0, 0, 0], 0)),
        SocketAddr::V6(_) => SocketAddr::from(([0u16; 8], 0)),
    }
}
