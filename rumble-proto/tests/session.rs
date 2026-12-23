//! End-to-end tests for a multi-party session over real loopback sockets.
//!
//! These drive the actual server and client — real TCP handshakes, real UDP
//! datagrams, real Opus frames — so they cover the parts that unit tests on the
//! protocol types cannot: session id assignment, roster broadcast, audio
//! fan-out between clients, and departure handling.

use std::net::{TcpStream, UdpSocket};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

use opus_rs::{Application, OpusEncoder};
use rumble_core::crypto::{self, ControlCipher, Keypair, DIR_SERVER_TO_CLIENT, KEY_LEN, TOKEN_LEN};
use rumble_core::mixer::Mixer;
use rumble_core::session::{
    self, AudioParams, Control, Participant, BIND_LEN, FLAG_END_OF_TALKBURST, SESSION_VERSION,
};
use rumble_proto::client::{ClientConfig, SessionClient};
use rumble_proto::server::{ServerConfig, SessionServer, HOST_ID};
use rumble_proto::SessionEvent;

const PARAMS: AudioParams = AudioParams {
    sample_rate: 48_000,
    channels: 1,
    frame_samples: 960,
};
const FRAME: usize = 960;
/// Generous ceiling for anything that has to cross threads and sockets.
const SETTLE: Duration = Duration::from_secs(5);

/// Poll `condition` until it holds or `SETTLE` elapses. Returns whether it held.
fn wait_until(condition: impl FnMut() -> bool) -> bool {
    wait_until_within(SETTLE, condition)
}

/// Poll `condition` until it holds or `timeout` elapses.
fn wait_until_within(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    condition()
}

/// Drain whatever events have arrived so far, without blocking.
fn drain(events: &Receiver<SessionEvent>) -> Vec<SessionEvent> {
    events.try_iter().collect()
}

/// Collect events until `predicate` matches one of them, or time runs out.
fn wait_for_event(
    events: &Receiver<SessionEvent>,
    predicate: impl FnMut(&SessionEvent) -> bool,
) -> Option<SessionEvent> {
    wait_for_event_within(events, SETTLE, predicate)
}

fn wait_for_event_within(
    events: &Receiver<SessionEvent>,
    timeout: Duration,
    mut predicate: impl FnMut(&SessionEvent) -> bool,
) -> Option<SessionEvent> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(remaining) {
            Ok(event) if predicate(&event) => return Some(event),
            Ok(_) => continue,
            Err(_) => return None,
        }
    }
    None
}

fn encoder() -> OpusEncoder {
    let mut encoder =
        OpusEncoder::new(PARAMS.sample_rate as i32, 1, Application::Voip).expect("encoder");
    encoder.bitrate_bps = 24_000;
    encoder.complexity = 5;
    encoder.use_cbr = false;
    encoder
}

fn encode_tone(encoder: &mut OpusEncoder) -> Vec<u8> {
    let pcm: Vec<f32> = (0..FRAME).map(|i| 0.3 * (i as f32 * 0.05).sin()).collect();
    let mut packet = vec![0u8; 4000];
    let n = encoder.encode(&pcm, FRAME, &mut packet).expect("encode");
    packet.truncate(n);
    packet
}

/// Start a server on a loopback port the OS picks, and hand back its mixer.
fn start_server(host_name: &str) -> (SessionServer, Receiver<SessionEvent>, Arc<Mixer>, String) {
    let mixer = Arc::new(Mixer::new(PARAMS));
    let (server, events) =
        SessionServer::start("127.0.0.1:0", host_name, mixer.clone()).expect("start server");
    let addr = server.local_addr().to_string();
    (server, events, mixer, addr)
}

fn join(addr: &str, name: &str) -> (SessionClient, Receiver<SessionEvent>, Arc<Mixer>) {
    let mixer = Arc::new(Mixer::new(PARAMS));
    let (client, events) = SessionClient::connect(addr, name, mixer.clone()).expect("join");
    (client, events, mixer)
}

fn names(roster: &[Participant]) -> Vec<&str> {
    roster.iter().map(|p| p.name.as_str()).collect()
}

#[test]
fn the_server_assigns_ids_and_shares_the_roster() {
    let (server, host_events, _host_mixer, addr) = start_server("host");
    assert_eq!(server.local_id(), HOST_ID);
    assert_eq!(names(&server.roster()), vec!["host"]);

    let (alice, alice_events, _alice_mixer) = join(&addr, "alice");
    assert_ne!(
        alice.local_id(),
        HOST_ID,
        "clients must not reuse the host id"
    );
    // Alice sees the host already present.
    assert!(wait_until(
        || names(&alice.roster()) == vec!["host", "alice"]
    ));

    let (bob, bob_events, _bob_mixer) = join(&addr, "bob");
    assert_ne!(bob.local_id(), alice.local_id(), "ids must be unique");

    // Everyone converges on the same three-person roster.
    assert!(wait_until(
        || names(&server.roster()) == vec!["host", "alice", "bob"]
    ));
    assert!(wait_until(
        || names(&alice.roster()) == vec!["host", "alice", "bob"]
    ));
    assert!(wait_until(
        || names(&bob.roster()) == vec!["host", "alice", "bob"]
    ));

    // The host was told about both arrivals.
    assert!(wait_until(|| server.client_count() == 2));
    let host_seen = drain(&host_events);
    let joined: Vec<&str> = host_seen
        .iter()
        .filter_map(|event| match event {
            SessionEvent::Joined(p) => Some(p.name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(joined, vec!["alice", "bob"]);

    // Alice was told bob arrived, and bob was told the host was already there.
    assert!(
        wait_for_event(&alice_events, |event| {
            matches!(event, SessionEvent::Joined(p) if p.name == "bob")
        })
        .is_some(),
        "alice should have been told bob joined"
    );
    let bob_seen = drain(&bob_events);
    assert!(
        bob_seen
            .iter()
            .any(|event| matches!(event, SessionEvent::Joined(p) if p.name == "host")),
        "bob should see the participants already present, got {bob_seen:?}"
    );
}

#[test]
fn the_server_dictates_the_audio_parameters() {
    let (server, _events, _mixer, addr) = start_server("host");
    let (alice, _alice_events, _alice_mixer) = join(&addr, "alice");
    assert_eq!(alice.params(), server.params());
    assert_eq!(alice.params(), PARAMS);
}

#[test]
fn audio_reaches_the_other_client_and_the_host() {
    let (_server, _host_events, host_mixer, addr) = start_server("host");
    let (alice, _alice_events, alice_mixer) = join(&addr, "alice");
    let (_bob, _bob_events, bob_mixer) = join(&addr, "bob");
    let alice_id = alice.local_id();

    // Keep sending until it lands: the server has to process alice's BIND
    // before it can attribute her audio, and that happens on another thread.
    let mut enc = encoder();
    let mut seq = 0u32;
    let arrived = wait_until(|| {
        let packet = encode_tone(&mut enc);
        alice.send_audio(seq, 0, &packet);
        seq = seq.wrapping_add(1);
        std::thread::sleep(Duration::from_millis(20));
        bob_mixer.is_talking(alice_id) && host_mixer.is_talking(alice_id)
    });
    assert!(
        arrived,
        "alice's audio should reach both bob and the host, tagged with her id"
    );

    // Bob mixes real samples out of it, not silence.
    let mut out = vec![0.0f32; FRAME];
    let heard = wait_until(|| {
        bob_mixer.mix_into(&mut out);
        out.iter().any(|&s| s != 0.0)
    });
    assert!(heard, "bob should hear decoded audio");

    // Alice never hears herself back: the relay skips the sender, so she is
    // never a source in her own mixer.
    assert!(
        !alice_mixer.is_talking(alice_id),
        "a participant must not be echoed their own audio"
    );
    assert!(
        alice_mixer.talking().is_empty(),
        "alice has no sources at all, since only she is speaking"
    );
}

#[test]
fn the_end_of_talkburst_flag_survives_the_relay() {
    let (_server, _host_events, _host_mixer, addr) = start_server("host");
    let (alice, _alice_events, _alice_mixer) = join(&addr, "alice");
    let (_bob, _bob_events, bob_mixer) = join(&addr, "bob");
    let alice_id = alice.local_id();

    let mut enc = encoder();
    let mut seq = 0u32;
    assert!(
        wait_until(|| {
            let packet = encode_tone(&mut enc);
            alice.send_audio(seq, 0, &packet);
            seq = seq.wrapping_add(1);
            std::thread::sleep(Duration::from_millis(20));
            bob_mixer.is_talking(alice_id)
        }),
        "audio should be flowing before the terminator is sent"
    );

    // Close the spurt, then drain: bob should stop showing alice as talking.
    let packet = encode_tone(&mut enc);
    alice.send_audio(seq, FLAG_END_OF_TALKBURST, &packet);

    let mut out = vec![0.0f32; FRAME];
    let stopped = wait_until(|| {
        bob_mixer.mix_into(&mut out);
        !bob_mixer.is_talking(alice_id)
    });
    assert!(
        stopped,
        "the terminator should retire alice's talking indicator on bob's side"
    );
}

#[test]
fn a_departure_is_broadcast_to_everyone() {
    let (server, host_events, _host_mixer, addr) = start_server("host");
    let (alice, alice_events, _alice_mixer) = join(&addr, "alice");
    let (bob, _bob_events, _bob_mixer) = join(&addr, "bob");
    let bob_id = bob.local_id();

    assert!(wait_until(
        || names(&alice.roster()) == vec!["host", "alice", "bob"]
    ));

    drop(bob);

    // The host hears about it and the server forgets him.
    assert!(
        wait_for_event(&host_events, |event| {
            matches!(event, SessionEvent::Left(p) if p.id == bob_id && p.name == "bob")
        })
        .is_some(),
        "the host should be told bob left"
    );
    assert!(wait_until(|| server.client_count() == 1));
    assert!(wait_until(
        || names(&server.roster()) == vec!["host", "alice"]
    ));

    // So does alice, and he drops off her roster.
    assert!(
        wait_for_event(&alice_events, |event| {
            matches!(event, SessionEvent::Left(p) if p.id == bob_id)
        })
        .is_some(),
        "alice should be told bob left"
    );
    assert!(wait_until(
        || names(&alice.roster()) == vec!["host", "alice"]
    ));
}

/// Join by hand over the v4 encrypted handshake and return the stream,
/// receive cipher, and assigned session id.
fn join_by_hand(addr: &str, name: &str) -> (TcpStream, ControlCipher, u32) {
    let mut stream = TcpStream::connect(addr).expect("connect");
    let kp = Keypair::generate().expect("keypair");
    let client_pub = kp.public_bytes();
    Control::Join {
        version: SESSION_VERSION,
        name: name.to_string(),
        client_pub,
    }
    .write(&mut stream)
    .expect("send join");

    let mut scratch = Vec::new();
    let server_pub = match Control::read(&mut stream, &mut scratch).expect("server hello") {
        Control::ServerHello { server_pub, .. } => server_pub,
        other => panic!("expected SERVER_HELLO, got {other:?}"),
    };
    let ss = kp.diffie_hellman(server_pub).expect("dh");
    let keys = crypto::derive_handshake_keys(&ss, &client_pub, &server_pub, None);
    Control::Auth {
        proof: *keys.client_auth_proof,
    }
    .write(&mut stream)
    .expect("send auth");

    match Control::read(&mut stream, &mut scratch).expect("server auth") {
        Control::Auth { proof } => assert!(crypto::ct_eq(&proof, &*keys.server_auth_proof)),
        other => panic!("expected AUTH, got {other:?}"),
    }

    let mut rx_cipher = ControlCipher::new(&keys.s2c_key, DIR_SERVER_TO_CLIENT);
    let id = match Control::read_encrypted(&mut stream, &mut rx_cipher, &mut scratch)
        .expect("welcome")
    {
        Control::Welcome { id, .. } => id,
        other => panic!("expected WELCOME, got {other:?}"),
    };
    match Control::read_encrypted(&mut stream, &mut rx_cipher, &mut scratch).expect("roster") {
        Control::Roster(_) => {}
        other => panic!("expected ROSTER, got {other:?}"),
    }
    (stream, rx_cipher, id)
}

/// The control channel carries nothing between joins and departures, so the
/// server probes it. That is what keeps a healthy but silent session from being
/// torn down by a socket timeout or a firewall reaping idle connections.
#[test]
fn the_server_probes_the_control_channel() {
    let (_server, _host_events, _host_mixer, addr) = start_server("host");
    let (mut stream, mut rx_cipher, _id) = join_by_hand(&addr, "watcher");

    // A probe should arrive well inside a few intervals.
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .expect("set timeout");
    let mut scratch = Vec::new();
    assert_eq!(
        Control::read_encrypted(&mut stream, &mut rx_cipher, &mut scratch).expect("probe"),
        Control::Ping,
        "the server should probe an otherwise idle control channel"
    );
}

/// A machine that vanishes without closing its connection — powered off, or
/// unplugged — would otherwise sit in everyone's roster forever, since the
/// server's read just stays blocked.
#[test]
fn the_server_drops_a_client_that_stops_answering() {
    let mixer = Arc::new(Mixer::new(PARAMS));
    let config = ServerConfig {
        ping_interval: Duration::from_millis(100),
        peer_timeout: Duration::from_millis(500),
        ..ServerConfig::default()
    };
    let (server, host_events) =
        SessionServer::start_with_config("127.0.0.1:0", "host", mixer, config)
            .expect("start server");
    let addr = server.local_addr().to_string();
    let (stream, _rx_cipher, id) = join_by_hand(&addr, "mute");
    assert!(wait_until(
        || names(&server.roster()) == vec!["host", "mute"]
    ));

    // Hold the connection open but never answer a probe.
    let departed = wait_for_event_within(
        &host_events,
        Duration::from_secs(5),
        |event| matches!(event, SessionEvent::Left(p) if p.id == id && p.name == "mute"),
    );
    assert!(
        departed.is_some(),
        "the server should give up on a client that stops answering"
    );
    assert!(wait_until(|| names(&server.roster()) == vec!["host"]));

    drop(stream);
    // And the server is still usable afterwards.
    let (alice, _alice_events, _alice_mixer) = join(&addr, "alice");
    assert!(wait_until(
        || names(&server.roster()) == vec!["host", "alice"]
    ));
    assert!(alice.is_connected());
}

/// The handshake bounds its own reads with a timeout, but that bound must not
/// survive into the control loop: a session is silent whenever nobody joins or
/// leaves, and the first expiry would otherwise look like the server hanging up.
///
/// The timeout must therefore be cleared on the very handle the control loop
/// reads from. On Unix `try_clone` dups the descriptor and the two share the
/// option, so clearing either works; on Windows the option belongs to the handle
/// and clearing the wrong clone leaves the reader stuck with it.
#[test]
fn a_client_survives_a_quiet_control_connection() {
    // Comfortably longer than the client's 5 s handshake timeout.
    const QUIET: Duration = Duration::from_secs(7);

    let (server, _host_events, _host_mixer, addr) = start_server("host");
    let (alice, alice_events, _alice_mixer) = join(&addr, "alice");
    assert!(alice.is_connected());

    std::thread::sleep(QUIET);

    assert!(
        alice.is_connected(),
        "a quiet control connection must not be mistaken for a dead one"
    );
    let seen = drain(&alice_events);
    assert!(
        !seen
            .iter()
            .any(|event| matches!(event, SessionEvent::Disconnected { .. })),
        "no disconnect should have been reported, got {seen:?}"
    );
    assert_eq!(
        names(&server.roster()),
        vec!["host", "alice"],
        "and the server should still have her"
    );
}

#[test]
fn a_client_notices_the_server_going_away() {
    let (server, _host_events, _host_mixer, addr) = start_server("host");
    let (alice, alice_events, _alice_mixer) = join(&addr, "alice");
    assert!(alice.is_connected());

    drop(server);

    assert!(
        wait_for_event(&alice_events, |event| matches!(
            event,
            SessionEvent::Disconnected { .. }
        ))
        .is_some(),
        "alice should be told the session ended"
    );
    assert!(wait_until(|| !alice.is_connected()));
}

#[test]
fn a_version_mismatch_is_refused_with_a_reason() {
    let (_server, _host_events, _host_mixer, addr) = start_server("host");

    // Hand-roll a JOIN carrying a version the server does not speak.
    let mut stream = TcpStream::connect(&addr).expect("connect");
    Control::Join {
        version: SESSION_VERSION.wrapping_add(7),
        name: "stranger".into(),
        client_pub: [0u8; KEY_LEN],
    }
    .write(&mut stream)
    .expect("send join");

    let mut scratch = Vec::new();
    match Control::read(&mut stream, &mut scratch).expect("read reply") {
        Control::Reject { reason } => {
            assert!(
                reason.contains("session protocol"),
                "reason should explain the mismatch, got {reason:?}"
            );
        }
        other => panic!("expected REJECT, got {other:?}"),
    }
}

#[test]
fn names_are_normalized_on_the_way_in() {
    let (server, _host_events, _host_mixer, addr) = start_server("  host  ");
    assert_eq!(
        names(&server.roster()),
        vec!["host"],
        "host name is trimmed"
    );

    // A blank name falls back rather than showing as an empty row.
    let (_blank, _events, _mixer) = join(&addr, "   ");
    assert!(wait_until(
        || names(&server.roster()) == vec!["host", "guest"]
    ));
}

#[test]
fn the_server_survives_a_client_that_connects_and_says_nothing() {
    let (server, _host_events, _host_mixer, addr) = start_server("host");

    // Connect but never send a JOIN, then leave. The server must not count it as
    // a participant, and must stay usable.
    let silent = TcpStream::connect(&addr).expect("connect");
    drop(silent);

    let (alice, _alice_events, _alice_mixer) = join(&addr, "alice");
    assert!(wait_until(
        || names(&server.roster()) == vec!["host", "alice"]
    ));
    assert!(alice.is_connected());
}

#[test]
fn concurrent_joins_during_rapid_pings_do_not_corrupt_handshakes() {
    let mixer = Arc::new(Mixer::new(PARAMS));
    let config = ServerConfig {
        ping_interval: Duration::from_millis(10),
        peer_timeout: Duration::from_secs(5),
        max_clients: 64,
        password: None,
    };
    let (server, _events) = SessionServer::start_with_config("127.0.0.1:0", "host", mixer, config)
        .expect("start server");
    let addr = server.local_addr().to_string();

    // Join several clients concurrently while PINGs fire every 10 ms.
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let addr = addr.clone();
            std::thread::spawn(move || {
                let mixer = Arc::new(Mixer::new(PARAMS));
                let name = format!("peer-{i}");
                SessionClient::connect(&addr, &name, mixer)
                    .expect("handshake must not fail due to interleaved Ping/Joined")
            })
        })
        .collect();

    let clients: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert!(wait_until(|| server.roster().len() == 9));
    for (client, _) in &clients {
        assert!(client.is_connected());
        assert!(wait_until(|| client.roster().len() == 9));
    }
    drop(clients);
    drop(server);
}

#[test]
fn a_client_detects_a_silent_server_timeout() {
    use std::net::TcpListener;

    // Fake server that completes WELCOME + ROSTER, then never sends PING.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake server");
    let addr = listener.local_addr().unwrap().to_string();
    let server_thread = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut scratch = Vec::new();
        let client_pub = match Control::read(&mut stream, &mut scratch).expect("join") {
            Control::Join { client_pub, .. } => client_pub,
            other => panic!("expected JOIN, got {other:?}"),
        };
        let kp = Keypair::generate().expect("kp");
        let server_pub = kp.public_bytes();
        let ss = kp.diffie_hellman(client_pub).expect("dh");
        let keys = crypto::derive_handshake_keys(&ss, &client_pub, &server_pub, None);
        Control::ServerHello {
            server_pub,
            auth_required: false,
        }
        .write(&mut stream)
        .expect("server hello");
        let _ = Control::read(&mut stream, &mut scratch).expect("auth");
        Control::Auth {
            proof: *keys.server_auth_proof,
        }
        .write(&mut stream)
        .expect("server auth");

        let mut tx_cipher = ControlCipher::new(&keys.s2c_key, DIR_SERVER_TO_CLIENT);
        Control::Welcome {
            id: 2,
            params: PARAMS,
            bind_token: [0x11; TOKEN_LEN],
            audio_key: [0x22; KEY_LEN],
        }
        .write_encrypted(&mut stream, &mut tx_cipher)
        .expect("welcome");
        Control::Roster(vec![Participant {
            id: 1,
            name: "host".into(),
        }])
        .write_encrypted(&mut stream, &mut tx_cipher)
        .expect("roster");
        // Stay open and completely silent longer than the client's server_timeout.
        std::thread::sleep(Duration::from_secs(2));
    });

    let mixer = Arc::new(Mixer::new(PARAMS));
    let config = ClientConfig {
        connect_timeout: Duration::from_secs(2),
        server_timeout: Duration::from_millis(350),
        password: None,
    };
    let (client, events) =
        SessionClient::connect_with_config(&addr, "alice", mixer, config).expect("connect");

    let disconnected = wait_for_event_within(
        &events,
        Duration::from_secs(3),
        |e| matches!(e, SessionEvent::Disconnected { reason } if reason.contains("stopped responding")),
    );
    assert!(
        disconnected.is_some(),
        "client should disconnect when a server stops sending pings"
    );
    assert!(!client.is_connected());
    drop(client);
    let _ = server_thread.join();
}

#[test]
fn server_enforces_max_clients_limit() {
    let mixer = Arc::new(Mixer::new(PARAMS));
    let config = ServerConfig {
        max_clients: 2,
        ..ServerConfig::default()
    };
    let (server, _events) = SessionServer::start_with_config("127.0.0.1:0", "host", mixer, config)
        .expect("start server");
    let addr = server.local_addr().to_string();

    let (_c1, _, _) = join(&addr, "alice");
    let (_c2, _, _) = join(&addr, "bob");
    assert!(wait_until(|| server.client_count() == 2));

    let mixer3 = Arc::new(Mixer::new(PARAMS));
    let err = SessionClient::connect(&addr, "charlie", mixer3)
        .err()
        .expect("third client should be refused");
    assert!(
        err.to_string().contains("full"),
        "expected refusal reason mentioning full, got {err}"
    );
}

#[test]
fn password_protected_session_enforces_room_password() {
    let host_mixer = Arc::new(Mixer::new(PARAMS));
    let config = ServerConfig {
        password: Some("hunter2".into()),
        ..ServerConfig::default()
    };
    let (server, _events) =
        SessionServer::start_with_config("127.0.0.1:0", "host", host_mixer.clone(), config)
            .expect("start server");
    let addr = server.local_addr().to_string();

    // Missing password is refused.
    let err = SessionClient::connect(&addr, "nope", Arc::new(Mixer::new(PARAMS)))
        .err()
        .expect("missing password should fail");
    assert!(
        err.to_string().contains("password"),
        "expected password error, got {err}"
    );

    // Wrong password is refused by the server.
    let wrong_cfg = ClientConfig {
        password: Some("wrong".into()),
        ..ClientConfig::default()
    };
    let err =
        SessionClient::connect_with_config(&addr, "wrong", Arc::new(Mixer::new(PARAMS)), wrong_cfg)
            .err()
            .expect("wrong password should fail");
    assert!(
        err.to_string().contains("password"),
        "expected invalid password refusal, got {err}"
    );

    // Correct password succeeds and encrypted audio flows normally.
    let ok_cfg = ClientConfig {
        password: Some("hunter2".into()),
        ..ClientConfig::default()
    };
    let (alice, _events) =
        SessionClient::connect_with_config(&addr, "alice", Arc::new(Mixer::new(PARAMS)), ok_cfg)
            .expect("correct password should join");
    assert!(alice.is_connected());
    assert!(wait_until(
        || names(&server.roster()) == vec!["host", "alice"]
    ));

    let mut enc = encoder();
    let mut seq = 0u32;
    assert!(wait_until(|| {
        let pkt = encode_tone(&mut enc);
        alice.send_audio(seq, 0, &pkt);
        seq = seq.wrapping_add(1);
        std::thread::sleep(Duration::from_millis(20));
        host_mixer.is_talking(alice.local_id())
    }));
}

#[test]
fn unauthenticated_udp_bind_cannot_hijack_same_ip_peer() {
    let (_server, _events, host_mixer, addr) = start_server("host");
    let (alice, _a_events, _a_mixer) = join(&addr, "alice");
    let (_bob, _b_events, bob_mixer) = join(&addr, "bob");
    let alice_id = alice.local_id();

    // Establish Alice's genuine UDP binding first.
    let mut enc = encoder();
    let mut seq = 0u32;
    assert!(wait_until(|| {
        let pkt = encode_tone(&mut enc);
        alice.send_audio(seq, 0, &pkt);
        seq = seq.wrapping_add(1);
        std::thread::sleep(Duration::from_millis(20));
        host_mixer.is_talking(alice_id) && bob_mixer.is_talking(alice_id)
    }));

    // An attacker on the same host (127.0.0.1!) sends a forged BIND for Alice's
    // session id with a wrong token, then sends forged/unencrypted audio.
    let attacker = UdpSocket::bind("127.0.0.1:0").expect("bind attacker");
    attacker.connect(&addr).expect("connect attacker");
    let mut forged_bind = [0u8; BIND_LEN];
    session::write_bind(&mut forged_bind, alice_id, &[0xDE; TOKEN_LEN]);
    for _ in 0..5 {
        let _ = attacker.send(&forged_bind);
    }
    let mut forged_audio = Vec::new();
    session::write_audio(&mut forged_audio, alice_id, 9999, 0, &[0xFF; 32]);
    let _ = attacker.send(&forged_audio);

    // Alice's real audio still flows uninterrupted to Bob (binding was NOT hijacked).
    let pkt = encode_tone(&mut enc);
    alice.send_audio(seq, FLAG_END_OF_TALKBURST, &pkt);
    let mut out = vec![0.0f32; FRAME];
    assert!(wait_until(|| {
        bob_mixer.mix_into(&mut out);
        !bob_mixer.is_talking(alice_id)
    }));
}

#[test]
fn ansi_escapes_in_display_names_are_stripped_end_to_end() {
    let (server, _events, _mixer, addr) = start_server("host");
    let (_evil, _e_events, _e_mixer) = join(&addr, "\x1b[31mMallory\x07\r\n");
    assert!(wait_until(|| {
        names(&server.roster()) == vec!["host", "[31mMallory"]
    }));
}

#[test]
fn headless_relay_forwards_audio_without_appearing_in_roster() {
    let (server, _events) =
        SessionServer::start_headless("127.0.0.1:0", PARAMS, ServerConfig::default())
            .expect("start headless");
    let addr = server.local_addr().to_string();
    assert!(
        server.roster().is_empty(),
        "headless server must not list a ghost host"
    );

    let (alice, _a_events, _a_mixer) = join(&addr, "alice");
    let (_bob, _b_events, bob_mixer) = join(&addr, "bob");
    assert!(wait_until(
        || names(&server.roster()) == vec!["alice", "bob"]
    ));
    assert!(wait_until(|| names(&alice.roster()) == vec!["alice", "bob"]));

    let alice_id = alice.local_id();
    let mut enc = encoder();
    let mut seq = 0u32;
    assert!(wait_until(|| {
        let pkt = encode_tone(&mut enc);
        alice.send_audio(seq, 0, &pkt);
        seq = seq.wrapping_add(1);
        std::thread::sleep(Duration::from_millis(20));
        bob_mixer.is_talking(alice_id)
    }));
}
