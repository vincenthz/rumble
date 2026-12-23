//! The incoming side: bind, listen, and receive audio from peers.
//!
//! TCP is connection-oriented: [`TcpAudioListener`] polls for connections, and
//! each [`TcpConnection`] yields the stream header then a run of Opus packets.
//! UDP is connectionless: [`UdpAudioSocket`] receives and parses one datagram at
//! a time, leaving session and sequencing policy to the caller.

use std::io::{self, ErrorKind};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::time::Duration;

use rumble_core::protocol::{self, StreamHeader, UdpPacket};

/// How long a UDP receive blocks before returning `Ok(None)`, so the caller can
/// re-check its shutdown flag.
const UDP_READ_TIMEOUT: Duration = Duration::from_millis(200);
/// How long a fresh TCP sender has to deliver its stream header.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// TCP
// ---------------------------------------------------------------------------

/// A non-blocking TCP listener for incoming audio streams.
pub struct TcpAudioListener {
    listener: TcpListener,
}

impl TcpAudioListener {
    /// Bind and start listening. The listener is non-blocking so [`accept`] can
    /// be polled against a shutdown flag.
    ///
    /// [`accept`]: TcpAudioListener::accept
    pub fn bind(addr: &str) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Poll for a new connection. Returns `Ok(None)` if none is pending yet. The
    /// returned connection is put back into blocking mode with `TCP_NODELAY`.
    pub fn accept(&self) -> io::Result<Option<TcpConnection>> {
        match self.listener.accept() {
            Ok((stream, peer)) => {
                stream.set_nonblocking(false).ok();
                stream.set_nodelay(true).ok();
                Ok(Some(TcpConnection { stream, peer }))
            }
            Err(ref e) if e.kind() == ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// An accepted TCP connection carrying one audio stream.
pub struct TcpConnection {
    stream: TcpStream,
    peer: SocketAddr,
}

impl TcpConnection {
    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    /// Read and validate the stream header the sender writes first.
    pub fn read_header(&mut self) -> io::Result<StreamHeader> {
        self.stream.set_read_timeout(Some(HEADER_READ_TIMEOUT))?;
        let res = StreamHeader::read(&mut self.stream);
        self.stream.set_read_timeout(None)?;
        res
    }

    /// Split into a blocking [`PacketReader`] (to move onto a decode thread) and
    /// a [`ConnShutdown`] (to keep on the control thread and use to unblock the
    /// reader at exit). Call [`read_header`] first.
    ///
    /// [`read_header`]: TcpConnection::read_header
    pub fn split(self) -> io::Result<(PacketReader, ConnShutdown)> {
        let reader = self.stream.try_clone()?;
        Ok((
            PacketReader { stream: reader },
            ConnShutdown {
                stream: self.stream,
            },
        ))
    }
}

/// Reads length-prefixed Opus packets from a TCP connection.
pub struct PacketReader {
    stream: TcpStream,
}

impl PacketReader {
    /// Read one Opus packet into `buf`, resizing it to fit; returns its length.
    /// A clean disconnect surfaces as [`io::ErrorKind::UnexpectedEof`].
    pub fn read(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        protocol::read_packet(&mut self.stream, buf)
    }
}

/// Shuts a TCP connection down, waking a [`PacketReader`] blocked in `read`.
pub struct ConnShutdown {
    stream: TcpStream,
}

impl ConnShutdown {
    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

// ---------------------------------------------------------------------------
// UDP
// ---------------------------------------------------------------------------

/// A UDP socket that receives and parses one audio datagram at a time.
pub struct UdpAudioSocket {
    socket: UdpSocket,
}

impl UdpAudioSocket {
    /// Bind and set a short read timeout so [`recv`] returns periodically.
    ///
    /// [`recv`]: UdpAudioSocket::recv
    pub fn bind(addr: &str) -> io::Result<Self> {
        let socket = UdpSocket::bind(addr)?;
        socket.set_read_timeout(Some(UDP_READ_TIMEOUT))?;
        Ok(Self { socket })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Receive and parse the next datagram into `buf`. Returns `Ok(None)` on a
    /// read timeout or an unrecognized datagram; otherwise the sender's address
    /// and the parsed [`UdpPacket`] (which borrows `buf`).
    pub fn recv<'a>(&self, buf: &'a mut [u8]) -> io::Result<Option<(SocketAddr, UdpPacket<'a>)>> {
        let (n, peer) = match self.socket.recv_from(buf) {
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
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        Ok(protocol::parse_udp(&buf[..n]).map(|packet| (peer, packet)))
    }
}
