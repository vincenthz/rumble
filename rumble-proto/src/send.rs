//! The outgoing side: connect to a peer and stream Opus packets to it.
//!
//! [`connect`] opens the transport and returns a [`PacketSink`] (to move onto
//! the encoder thread) plus a [`SenderShutdown`] handle (to keep on the control
//! thread and use to interrupt a blocked send at exit).

use std::io::{self, ErrorKind};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::time::Duration;

use rumble_core::protocol::{self, StreamHeader};

use crate::Transport;

/// How long TCP connect may block before giving up.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Transport-specific way to emit encoded packets. Implementations run on the
/// encoder/network thread.
pub trait PacketSink: Send {
    /// Announce the stream to the peer (TCP: header; UDP: HELLO burst).
    fn start(&mut self) -> io::Result<()>;
    /// Called once per captured frame, even when no audio is sent, for periodic
    /// maintenance (UDP: HELLO keepalive so the receiver keeps the session
    /// alive across gated silence). No-op for TCP.
    fn keepalive(&mut self);
    /// Send one Opus packet. Returning `Err` stops the sender.
    fn send_audio(&mut self, opus: &[u8]) -> io::Result<()>;
}

/// TCP: write the header once, then length-prefixed packets.
struct TcpSink {
    stream: TcpStream,
    header: StreamHeader,
}

impl PacketSink for TcpSink {
    fn start(&mut self) -> io::Result<()> {
        self.header.write(&mut self.stream)
    }
    fn keepalive(&mut self) {}
    fn send_audio(&mut self, opus: &[u8]) -> io::Result<()> {
        protocol::write_packet(&mut self.stream, opus)
    }
}

/// UDP: send HELLO datagrams periodically and each frame as its own datagram
/// with a sequence number. Transient send errors (e.g. no listener yet) are
/// swallowed so the sender keeps trying.
struct UdpSink {
    socket: UdpSocket,
    header: StreamHeader,
    seq: u32,
    scratch: Vec<u8>,
    /// Emit a HELLO every this many keepalive ticks (~one per second).
    hello_interval: u32,
    keepalive_tick: u32,
}

impl UdpSink {
    fn send_hello(&self) {
        let mut buf = [0u8; protocol::UDP_HELLO_LEN];
        protocol::write_hello(&mut buf, &self.header);
        let _ = self.socket.send(&buf);
    }
}

impl PacketSink for UdpSink {
    fn start(&mut self) -> io::Result<()> {
        // Burst a few HELLOs so setup survives some loss.
        for _ in 0..5 {
            self.send_hello();
        }
        Ok(())
    }
    fn keepalive(&mut self) {
        if self.hello_interval > 0 && self.keepalive_tick.is_multiple_of(self.hello_interval) {
            self.send_hello();
        }
        self.keepalive_tick = self.keepalive_tick.wrapping_add(1);
    }
    fn send_audio(&mut self, opus: &[u8]) -> io::Result<()> {
        protocol::write_audio(&mut self.scratch, self.seq, opus);
        let _ = self.socket.send(&self.scratch);
        self.seq = self.seq.wrapping_add(1);
        Ok(())
    }
}

/// A handle to tear a sender connection down and unblock a blocked send. For TCP
/// this shuts the socket down (waking the encoder thread's `send_audio`); for
/// UDP it is a no-op, since UDP sends never block.
pub struct SenderShutdown(Option<TcpStream>);

impl SenderShutdown {
    pub fn shutdown(&self) {
        if let Some(stream) = &self.0 {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

/// Connect to `addr` over `transport` and prepare to stream `header`'s audio.
///
/// Returns the [`PacketSink`] to move onto the encoder thread and a
/// [`SenderShutdown`] to keep on the control thread. The stream is not announced
/// yet — call [`PacketSink::start`] once you are ready to send.
pub fn connect(
    transport: Transport,
    addr: &str,
    header: StreamHeader,
) -> io::Result<(Box<dyn PacketSink>, SenderShutdown)> {
    let target = addr.to_socket_addrs()?.next().ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("could not resolve '{addr}'"),
        )
    })?;
    match transport {
        Transport::Tcp => {
            let stream = TcpStream::connect_timeout(&target, CONNECT_TIMEOUT)?;
            stream.set_nodelay(true).ok();
            let shutdown = stream.try_clone()?;
            Ok((
                Box::new(TcpSink { stream, header }),
                SenderShutdown(Some(shutdown)),
            ))
        }
        Transport::Udp => {
            let bind_addr = match target {
                SocketAddr::V4(_) => SocketAddr::from(([0, 0, 0, 0], 0)),
                SocketAddr::V6(_) => SocketAddr::from(([0u16; 8], 0)),
            };
            let socket = UdpSocket::bind(bind_addr)?;
            socket.connect(target)?;
            // ~1 HELLO per second: frame_ms recovered from the header.
            let frame_ms = (header.frame_samples as u32 * 1000 / header.sample_rate.max(1)).max(1);
            Ok((
                Box::new(UdpSink {
                    socket,
                    header,
                    seq: 0,
                    scratch: Vec::with_capacity(4096),
                    hello_interval: (1000 / frame_ms).max(1),
                    keepalive_tick: 0,
                }),
                SenderShutdown(None),
            ))
        }
    }
}
