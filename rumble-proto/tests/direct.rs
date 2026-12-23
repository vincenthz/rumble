//! End-to-end tests for one-to-one (`send` / `recv`) TCP and UDP transports.

use std::time::{Duration, Instant};

use rumble_core::protocol::{StreamHeader, UdpPacket};
use rumble_proto::recv::{TcpAudioListener, UdpAudioSocket};
use rumble_proto::send;
use rumble_proto::Transport;

const HEADER: StreamHeader = StreamHeader {
    sample_rate: 48_000,
    channels: 1,
    frame_samples: 960,
};

#[test]
fn tcp_one_to_one_header_and_packets_round_trip() {
    let listener = TcpAudioListener::bind("127.0.0.1:0").expect("bind tcp");
    let addr = listener.local_addr().unwrap().to_string();

    let (mut sink, sender_shutdown) =
        send::connect(Transport::Tcp, &addr, HEADER).expect("connect tcp");
    sink.start().expect("send header");

    // Accept the pending connection.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut conn = loop {
        if let Some(c) = listener.accept().expect("accept") {
            break c;
        }
        assert!(Instant::now() < deadline, "timed out waiting for accept");
        std::thread::sleep(Duration::from_millis(10));
    };

    let got_header = conn.read_header().expect("read header");
    assert_eq!(got_header.sample_rate, HEADER.sample_rate);
    assert_eq!(got_header.channels, HEADER.channels);
    assert_eq!(got_header.frame_samples, HEADER.frame_samples);

    let (mut reader, recv_shutdown) = conn.split().expect("split");
    let payloads = [b"frame-one".as_slice(), b"frame-two-longer".as_slice()];
    for p in payloads {
        sink.send_audio(p).expect("send packet");
    }

    let mut buf = Vec::new();
    for expected in payloads {
        let n = reader.read(&mut buf).expect("read packet");
        assert_eq!(&buf[..n], expected);
    }

    sender_shutdown.shutdown();
    recv_shutdown.shutdown();
}

#[test]
fn udp_one_to_one_hello_and_audio_round_trip() {
    let socket = UdpAudioSocket::bind("127.0.0.1:0").expect("bind udp");
    let addr = socket.local_addr().unwrap().to_string();

    let (mut sink, _shutdown) = send::connect(Transport::Udp, &addr, HEADER).expect("connect udp");
    sink.start().expect("hello burst");
    sink.send_audio(b"opus-bytes-0").expect("send audio 0");
    sink.send_audio(b"opus-bytes-1").expect("send audio 1");

    let mut saw_hello = false;
    let mut seen_audio: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(2);

    while Instant::now() < deadline && (!saw_hello || seen_audio.len() < 2) {
        if let Some((_peer, pkt)) = socket.recv(&mut buf).expect("recv") {
            match pkt {
                UdpPacket::Hello(h) => {
                    assert_eq!(h.sample_rate, HEADER.sample_rate);
                    assert_eq!(h.frame_samples, HEADER.frame_samples);
                    saw_hello = true;
                }
                UdpPacket::Audio { seq, opus } => {
                    seen_audio.push((seq, opus.to_vec()));
                }
            }
        }
    }

    assert!(saw_hello, "expected at least one UDP HELLO");
    assert_eq!(
        seen_audio,
        vec![(0, b"opus-bytes-0".to_vec()), (1, b"opus-bytes-1".to_vec()),]
    );
}
