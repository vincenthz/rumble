//! Wire protocol for the audio stream.
//!
//! A connection starts with a fixed-size [`StreamHeader`] sent by the sender,
//! describing the Opus stream parameters. After that, the sender writes a
//! sequence of length-prefixed Opus packets:
//!
//! ```text
//! [ u16 little-endian length ][ Opus packet bytes ]
//! ```

use std::io::{self, Read, Write};

/// Magic bytes at the start of every stream ("RuMBLe").
pub const MAGIC: &[u8; 4] = b"RMBL";
/// Protocol version.
pub const VERSION: u8 = 1;
/// Size of the fixed header on the wire.
pub const HEADER_LEN: usize = 12;

/// Describes the Opus stream the sender is about to transmit.
#[derive(Debug, Clone, Copy)]
pub struct StreamHeader {
    /// Opus sampling rate (must be 8000/12000/16000/24000/48000).
    pub sample_rate: u32,
    /// Number of channels in the encoded stream.
    pub channels: u8,
    /// Samples-per-channel in every Opus frame (e.g. 960 for 20 ms @ 48 kHz).
    pub frame_samples: u16,
}

impl StreamHeader {
    /// Serialize the header and write it to `w`.
    pub fn write<W: Write>(&self, w: &mut W) -> io::Result<()> {
        let mut buf = [0u8; HEADER_LEN];
        buf[0..4].copy_from_slice(MAGIC);
        buf[4] = VERSION;
        buf[5] = self.channels;
        buf[6..10].copy_from_slice(&self.sample_rate.to_le_bytes());
        buf[10..12].copy_from_slice(&self.frame_samples.to_le_bytes());
        w.write_all(&buf)
    }

    /// Read and validate a header from `r`.
    pub fn read<R: Read>(r: &mut R) -> io::Result<Self> {
        let mut buf = [0u8; HEADER_LEN];
        r.read_exact(&mut buf)?;
        if &buf[0..4] != MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad magic: peer is not a rumble sender",
            ));
        }
        if buf[4] != VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported protocol version {}", buf[4]),
            ));
        }
        Ok(Self {
            channels: buf[5],
            sample_rate: u32::from_le_bytes(buf[6..10].try_into().unwrap()),
            frame_samples: u16::from_le_bytes(buf[10..12].try_into().unwrap()),
        })
    }
}

// ---------------------------------------------------------------------------
// UDP datagram format
//
// UDP is connectionless and lossy, so each datagram is self-delimiting and
// tagged with a type byte:
//
//   HELLO: [ 1 ][ version:u8 ][ channels:u8 ][ sample_rate:u32 le ][ frame_samples:u16 le ]
//   AUDIO: [ 2 ][ seq:u32 le ][ Opus packet bytes ... ]
//
// The sender emits HELLO repeatedly (a startup burst plus ~1/s) so the receiver
// can configure itself without a reliable handshake. AUDIO carries a sequence
// number so the receiver can detect loss and reordering.
// ---------------------------------------------------------------------------

/// Datagram type byte for a HELLO (stream description).
pub const UDP_HELLO: u8 = 1;
/// Datagram type byte for an AUDIO frame.
pub const UDP_AUDIO: u8 = 2;
/// Size of a HELLO datagram.
pub const UDP_HELLO_LEN: usize = 9;
/// Size of the fixed part of an AUDIO datagram (type + seq), before the payload.
pub const UDP_AUDIO_HEADER_LEN: usize = 5;

/// A parsed UDP datagram.
pub enum UdpPacket<'a> {
    Hello(StreamHeader),
    Audio { seq: u32, opus: &'a [u8] },
}

/// Serialize a HELLO datagram into `buf`.
pub fn write_hello(buf: &mut [u8; UDP_HELLO_LEN], header: &StreamHeader) {
    buf[0] = UDP_HELLO;
    buf[1] = VERSION;
    buf[2] = header.channels;
    buf[3..7].copy_from_slice(&header.sample_rate.to_le_bytes());
    buf[7..9].copy_from_slice(&header.frame_samples.to_le_bytes());
}

/// Serialize an AUDIO datagram (header + Opus payload) into `buf`, replacing its
/// contents.
pub fn write_audio(buf: &mut Vec<u8>, seq: u32, opus: &[u8]) {
    buf.clear();
    buf.reserve(UDP_AUDIO_HEADER_LEN + opus.len());
    buf.push(UDP_AUDIO);
    buf.extend_from_slice(&seq.to_le_bytes());
    buf.extend_from_slice(opus);
}

/// Parse a received UDP datagram. Returns `None` for anything unrecognized.
pub fn parse_udp(data: &[u8]) -> Option<UdpPacket<'_>> {
    match *data.first()? {
        UDP_HELLO if data.len() >= UDP_HELLO_LEN && data[1] == VERSION => {
            Some(UdpPacket::Hello(StreamHeader {
                channels: data[2],
                sample_rate: u32::from_le_bytes(data[3..7].try_into().ok()?),
                frame_samples: u16::from_le_bytes(data[7..9].try_into().ok()?),
            }))
        }
        UDP_AUDIO if data.len() >= UDP_AUDIO_HEADER_LEN => Some(UdpPacket::Audio {
            seq: u32::from_le_bytes(data[1..5].try_into().ok()?),
            opus: &data[UDP_AUDIO_HEADER_LEN..],
        }),
        _ => None,
    }
}

/// Write a single length-prefixed Opus packet.
pub fn write_packet<W: Write>(w: &mut W, packet: &[u8]) -> io::Result<()> {
    debug_assert!(packet.len() <= u16::MAX as usize);
    w.write_all(&(packet.len() as u16).to_le_bytes())?;
    w.write_all(packet)
}

/// Read a single length-prefixed Opus packet into `buf`, resizing it to fit.
/// Returns the packet length. On a clean disconnect this returns
/// [`io::ErrorKind::UnexpectedEof`].
pub fn read_packet<R: Read>(r: &mut R, buf: &mut Vec<u8>) -> io::Result<usize> {
    let mut len_bytes = [0u8; 2];
    r.read_exact(&mut len_bytes)?;
    let len = u16::from_le_bytes(len_bytes) as usize;
    buf.resize(len, 0);
    r.read_exact(&mut buf[..len])?;
    Ok(len)
}
