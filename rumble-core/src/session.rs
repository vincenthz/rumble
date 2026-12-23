//! Wire protocol for a multi-party session: one server relaying audio between
//! many named participants.
//!
//! A session has two planes.
//!
//! * **Control**, over TCP — reliable and ordered, carrying the join handshake
//!   and roster events. The TCP connection *is* the session: while it is up the
//!   participant is present, and when it closes the participant is gone.
//! * **Audio**, over UDP — one datagram per Opus frame, tagged with the source's
//!   session id so a receiver can demultiplex several concurrent speakers.
//!
//! Both planes use the same port number, so a participant only ever configures
//! one address.
//!
//! # Control frames
//!
//! Every control frame is length-prefixed and starts with a type byte:
//!
//! ```text
//! [ u16 little-endian length ][ type:u8 ][ payload ... ]
//! ```
//!
//! The length covers the type byte and the payload. The handshake is:
//!
//! ```text
//! client -> server : JOIN    { version, name }
//! server -> client : WELCOME { session id, audio parameters }
//! server -> client : ROSTER  { everyone already present }
//! server -> others : JOINED  { the new participant }
//! ```
//!
//! or, if the server turns the participant away, a single `REJECT { reason }`
//! before it closes the connection.
//!
//! The **server** assigns session ids and dictates the audio parameters, so all
//! participants share one Opus configuration and a receiver can decode any
//! source without negotiating per-source.
//!
//! # Audio datagrams
//!
//! ```text
//! BIND : [ 3 ][ session:u32 le ]
//! AUDIO: [ 4 ][ src:u32 le ][ seq:u32 le ][ flags:u8 ][ Opus packet bytes ... ]
//! ```
//!
//! A participant sends `BIND` on startup and periodically afterwards; that is
//! how the server learns which UDP endpoint belongs to which session id (and
//! how the mapping survives a NAT rebinding). `src` is the session id of
//! whoever spoke, `seq` counts that source's transmitted frames — the server
//! relays it untouched so loss detection stays end-to-end — and `flags` marks
//! the end of a talk spurt.
//!
//! This is a separate message space from [`crate::protocol`], which carries the
//! one-to-one direct stream; the type bytes deliberately do not overlap.

use std::io::{self, Read, Write};

use crate::crypto::{ControlCipher, KEY_LEN, PROOF_LEN, TAG_LEN, TOKEN_LEN};

/// Protocol version for the session plane.
///
/// Bumped to 4 when ephemeral X25519 key exchange, AEAD encryption for both
/// control and audio planes, optional room-password authentication, and
/// authenticated `BIND` tokens were added.
pub const SESSION_VERSION: u8 = 4;
/// Longest participant name accepted, in bytes of UTF-8.
pub const MAX_NAME_LEN: usize = 32;
/// Largest control frame we will buffer, as a guard against a hostile peer.
pub const MAX_CONTROL_FRAME: usize = 8192;

// ---------------------------------------------------------------------------
// Control plane
// ---------------------------------------------------------------------------

/// Type byte: client announces itself and starts X25519 key exchange.
pub const CTRL_JOIN: u8 = 1;
/// Type byte: server accepts, assigning session id, audio params, and keys.
pub const CTRL_WELCOME: u8 = 2;
/// Type byte: server lists the participants already present.
pub const CTRL_ROSTER: u8 = 3;
/// Type byte: server announces a participant that just joined.
pub const CTRL_JOINED: u8 = 4;
/// Type byte: server announces a participant that just left.
pub const CTRL_LEFT: u8 = 5;
/// Type byte: server refuses the join and closes the connection.
pub const CTRL_REJECT: u8 = 6;
/// Type byte: server's periodic liveness probe.
pub const CTRL_PING: u8 = 7;
/// Type byte: client's answer to a probe.
pub const CTRL_PONG: u8 = 8;
/// Type byte: server's ephemeral X25519 public key and whether a password is required.
pub const CTRL_SERVER_HELLO: u8 = 9;
/// Type byte: client's key-derived authentication proof.
pub const CTRL_AUTH: u8 = 10;

/// The Opus configuration every participant in a session shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioParams {
    /// Opus sampling rate (8000/12000/16000/24000/48000).
    pub sample_rate: u32,
    /// Channels in the encoded stream.
    pub channels: u8,
    /// Samples-per-channel per Opus frame (e.g. 960 for 20 ms @ 48 kHz).
    pub frame_samples: u16,
}

impl AudioParams {
    /// Frame duration in milliseconds, rounded down and floored at 1.
    pub fn frame_ms(&self) -> u32 {
        (self.frame_samples as u32 * 1000 / self.sample_rate.max(1)).max(1)
    }

    /// Validate that these parameters are a legal Opus stream configuration.
    pub fn validate(&self) -> io::Result<()> {
        if !matches!(self.sample_rate, 8_000 | 12_000 | 16_000 | 24_000 | 48_000) {
            return Err(invalid(format!(
                "invalid Opus sample rate {}",
                self.sample_rate
            )));
        }
        if !matches!(self.channels, 1 | 2) {
            return Err(invalid(format!(
                "invalid Opus channel count {}",
                self.channels
            )));
        }
        let max_frame_samples = self.sample_rate * 120 / 1000;
        if self.frame_samples == 0 || (self.frame_samples as u32) > max_frame_samples {
            return Err(invalid(format!(
                "invalid Opus frame size {} samples for {} Hz",
                self.frame_samples, self.sample_rate
            )));
        }
        Ok(())
    }
}

/// One participant in a session, as carried on the control plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Participant {
    /// Session id assigned by the server; unique for the life of the server.
    pub id: u32,
    /// Display name the participant chose when it joined.
    pub name: String,
}

/// A control-plane message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    Join {
        version: u8,
        name: String,
        client_pub: [u8; KEY_LEN],
    },
    ServerHello {
        server_pub: [u8; KEY_LEN],
        auth_required: bool,
    },
    Auth {
        proof: [u8; PROOF_LEN],
    },
    Welcome {
        id: u32,
        params: AudioParams,
        bind_token: [u8; TOKEN_LEN],
        audio_key: [u8; KEY_LEN],
    },
    Roster(Vec<Participant>),
    Joined(Participant),
    Left {
        id: u32,
    },
    Reject {
        reason: String,
    },
    /// Server's liveness probe, sent a few times a minute so the control channel
    /// is never idle. See [`Control::Pong`].
    Ping,
    /// Client's answer to a [`Control::Ping`].
    Pong,
    /// A message type this build does not know.
    Unknown {
        kind: u8,
    },
}

impl Control {
    /// Serialize the raw unframed message body (`[type][payload...]`) into `buf`.
    pub fn encode_body(&self, buf: &mut Vec<u8>) {
        buf.clear();
        match self {
            Control::Join {
                version,
                name,
                client_pub,
            } => {
                buf.push(CTRL_JOIN);
                buf.push(*version);
                push_str(buf, name);
                buf.extend_from_slice(client_pub);
            }
            Control::ServerHello {
                server_pub,
                auth_required,
            } => {
                buf.push(CTRL_SERVER_HELLO);
                buf.extend_from_slice(server_pub);
                buf.push(u8::from(*auth_required));
            }
            Control::Auth { proof } => {
                buf.push(CTRL_AUTH);
                buf.extend_from_slice(proof);
            }
            Control::Welcome {
                id,
                params,
                bind_token,
                audio_key,
            } => {
                buf.push(CTRL_WELCOME);
                buf.extend_from_slice(&id.to_le_bytes());
                push_params(buf, params);
                buf.extend_from_slice(bind_token);
                buf.extend_from_slice(audio_key);
            }
            Control::Roster(participants) => {
                buf.push(CTRL_ROSTER);
                let count = participants.len().min(u16::MAX as usize) as u16;
                buf.extend_from_slice(&count.to_le_bytes());
                for participant in participants.iter().take(count as usize) {
                    buf.extend_from_slice(&participant.id.to_le_bytes());
                    push_str(buf, &participant.name);
                }
            }
            Control::Joined(participant) => {
                buf.push(CTRL_JOINED);
                buf.extend_from_slice(&participant.id.to_le_bytes());
                push_str(buf, &participant.name);
            }
            Control::Left { id } => {
                buf.push(CTRL_LEFT);
                buf.extend_from_slice(&id.to_le_bytes());
            }
            Control::Reject { reason } => {
                buf.push(CTRL_REJECT);
                push_str(buf, reason);
            }
            Control::Ping => buf.push(CTRL_PING),
            Control::Pong => buf.push(CTRL_PONG),
            Control::Unknown { kind } => buf.push(*kind),
        }
    }

    /// Serialize into `buf` (replacing its contents) as a complete plaintext
    /// framed message, ready to write to a stream.
    pub fn encode(&self, buf: &mut Vec<u8>) {
        let mut body = Vec::with_capacity(64);
        self.encode_body(&mut body);
        buf.clear();
        let len = body.len() as u16;
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(&body);
    }

    /// Serialize and write one plaintext message to `w`.
    pub fn write<W: Write>(&self, w: &mut W) -> io::Result<()> {
        let mut buf = Vec::with_capacity(64);
        self.encode(&mut buf);
        w.write_all(&buf)
    }

    /// Serialize, encrypt with `cipher`, and write one framed message to `w`.
    pub fn write_encrypted<W: Write>(
        &self,
        w: &mut W,
        cipher: &mut ControlCipher,
    ) -> io::Result<()> {
        let mut plain = Vec::with_capacity(64);
        self.encode_body(&mut plain);
        write_encrypted_body(w, &plain, cipher)
    }

    /// Read one plaintext message from `r`, using `buf` as scratch space.
    pub fn read<R: Read>(r: &mut R, buf: &mut Vec<u8>) -> io::Result<Control> {
        let mut len_bytes = [0u8; 2];
        r.read_exact(&mut len_bytes)?;
        let len = u16::from_le_bytes(len_bytes) as usize;
        if len == 0 || len > MAX_CONTROL_FRAME {
            return Err(invalid(format!("bad control frame length {len}")));
        }
        buf.resize(len, 0);
        r.read_exact(&mut buf[..len])?;
        Self::parse(&buf[..len])
    }

    /// Read one encrypted message from `r`, authenticate and decrypt it with
    /// `cipher`, and parse the resulting control frame.
    pub fn read_encrypted<R: Read>(
        r: &mut R,
        cipher: &mut ControlCipher,
        buf: &mut Vec<u8>,
    ) -> io::Result<Control> {
        let mut len_bytes = [0u8; 2];
        r.read_exact(&mut len_bytes)?;
        let len = u16::from_le_bytes(len_bytes) as usize;
        if !(TAG_LEN + 1..=MAX_CONTROL_FRAME + TAG_LEN).contains(&len) {
            return Err(invalid(format!("bad encrypted control frame length {len}")));
        }
        buf.resize(len, 0);
        r.read_exact(&mut buf[..len])?;
        let mut plain = Vec::with_capacity(len - TAG_LEN);
        cipher.open(&buf[..len], &mut plain)?;
        Self::parse(&plain)
    }

    /// Parse one already-deframed message (type byte plus payload).
    pub fn parse(frame: &[u8]) -> io::Result<Control> {
        let (&kind, mut rest) = frame
            .split_first()
            .ok_or_else(|| invalid("empty control frame"))?;
        match kind {
            CTRL_JOIN => {
                let version = take_u8(&mut rest)?;
                let name = take_str(&mut rest)?;
                // Allow a v3 client's shorter JOIN to parse far enough for the
                // server to reply with a clear version-mismatch REJECT.
                let client_pub = if rest.len() >= KEY_LEN {
                    take_array::<KEY_LEN>(&mut rest)?
                } else if version != SESSION_VERSION {
                    [0u8; KEY_LEN]
                } else {
                    return Err(invalid("control frame truncated"));
                };
                Ok(Control::Join {
                    version,
                    name,
                    client_pub,
                })
            }
            CTRL_SERVER_HELLO => {
                let server_pub = take_array::<KEY_LEN>(&mut rest)?;
                let auth_required = take_u8(&mut rest)? != 0;
                Ok(Control::ServerHello {
                    server_pub,
                    auth_required,
                })
            }
            CTRL_AUTH => {
                let proof = take_array::<PROOF_LEN>(&mut rest)?;
                Ok(Control::Auth { proof })
            }
            CTRL_WELCOME => {
                let id = take_u32(&mut rest)?;
                let params = take_params(&mut rest)?;
                let bind_token = take_array::<TOKEN_LEN>(&mut rest)?;
                let audio_key = take_array::<KEY_LEN>(&mut rest)?;
                Ok(Control::Welcome {
                    id,
                    params,
                    bind_token,
                    audio_key,
                })
            }
            CTRL_ROSTER => {
                let count = take_u16(&mut rest)? as usize;
                // Each participant entry is at least 5 bytes (4-byte id + 1-byte name len),
                // so cap the pre-allocation against the remaining frame length.
                let mut participants = Vec::with_capacity(count.min(rest.len() / 5));
                for _ in 0..count {
                    let id = take_u32(&mut rest)?;
                    let raw = take_str(&mut rest)?;
                    let name = normalize_name(&raw, "guest");
                    participants.push(Participant { id, name });
                }
                Ok(Control::Roster(participants))
            }
            CTRL_JOINED => {
                let id = take_u32(&mut rest)?;
                let raw = take_str(&mut rest)?;
                let name = normalize_name(&raw, "guest");
                Ok(Control::Joined(Participant { id, name }))
            }
            CTRL_LEFT => Ok(Control::Left {
                id: take_u32(&mut rest)?,
            }),
            CTRL_REJECT => Ok(Control::Reject {
                reason: sanitize_text(&take_str(&mut rest)?),
            }),
            CTRL_PING => Ok(Control::Ping),
            CTRL_PONG => Ok(Control::Pong),
            // Forward compatibility: a type we do not know is reported rather
            // than treated as a broken stream. The frame is self-delimiting, so
            // skipping it costs nothing and keeps the connection usable.
            kind => Ok(Control::Unknown { kind }),
        }
    }
}

/// Encrypt an already-encoded control body with `cipher` and write it with its
/// 2-byte little-endian length prefix to `w`.
pub fn write_encrypted_body<W: Write>(
    w: &mut W,
    plain_body: &[u8],
    cipher: &mut ControlCipher,
) -> io::Result<()> {
    let mut ct = Vec::with_capacity(plain_body.len() + TAG_LEN);
    cipher.seal(plain_body, &mut ct)?;
    let len = u16::try_from(ct.len())
        .map_err(|_| invalid("encrypted control frame exceeds u16 length"))?;
    let mut framed = Vec::with_capacity(2 + ct.len());
    framed.extend_from_slice(&len.to_le_bytes());
    framed.extend_from_slice(&ct);
    w.write_all(&framed)
}

/// Strip Unicode control characters (including ANSI ESC `\x1b`, CR, LF, BEL,
/// NUL) from untrusted wire text so it cannot inject terminal escape sequences.
pub fn sanitize_text(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// Trim and validate a display name, returning the form to put on the wire.
/// Control characters are stripped; empty or whitespace-only names fall back
/// to `fallback`; over-long names are truncated on a UTF-8 boundary.
pub fn normalize_name(name: &str, fallback: &str) -> String {
    let cleaned = sanitize_text(name);
    let trimmed = cleaned.trim();
    let chosen = if trimmed.is_empty() {
        fallback
    } else {
        trimmed
    };
    if chosen.len() <= MAX_NAME_LEN {
        return chosen.to_string();
    }
    let mut end = MAX_NAME_LEN;
    while end > 0 && !chosen.is_char_boundary(end) {
        end -= 1;
    }
    chosen[..end].to_string()
}

// ---------------------------------------------------------------------------
// Audio plane
// ---------------------------------------------------------------------------

/// Datagram type byte: bind this UDP endpoint to a session id.
pub const UDP_BIND: u8 = 3;
/// Datagram type byte: one Opus frame from one source.
pub const UDP_AUDIO: u8 = 4;

/// Size of a BIND datagram (`type:1 + id:4 + bind_token:16`).
pub const BIND_LEN: usize = 1 + 4 + TOKEN_LEN;
/// Size of the fixed part of an AUDIO datagram, before the encrypted Opus payload.
pub const AUDIO_HEADER_LEN: usize = 10;
/// Byte offset of the `src` field inside an AUDIO datagram.
const AUDIO_SRC_OFFSET: usize = 1;

/// Flag bit: this is the final frame of a talk spurt. The sender sets it as the
/// microphone closes so a receiver can retire the source's talking indicator
/// and re-prime its jitter buffer at once, instead of waiting for a timeout it
/// cannot distinguish from packet loss.
pub const FLAG_END_OF_TALKBURST: u8 = 0x01;

/// A parsed session datagram.
#[derive(Debug)]
pub enum Datagram<'a> {
    /// Claim a UDP endpoint for a session id, authenticated by `token`.
    Bind { id: u32, token: [u8; TOKEN_LEN] },
    /// One Opus frame (or encrypted payload) from `src`.
    Audio {
        src: u32,
        seq: u32,
        flags: u8,
        opus: &'a [u8],
    },
}

/// Serialize a BIND datagram into `buf`.
pub fn write_bind(buf: &mut [u8; BIND_LEN], id: u32, token: &[u8; TOKEN_LEN]) {
    buf[0] = UDP_BIND;
    buf[1..5].copy_from_slice(&id.to_le_bytes());
    buf[5..BIND_LEN].copy_from_slice(token);
}

/// Serialize an AUDIO datagram into `buf`, replacing its contents.
pub fn write_audio(buf: &mut Vec<u8>, src: u32, seq: u32, flags: u8, opus: &[u8]) {
    buf.clear();
    buf.reserve(AUDIO_HEADER_LEN + opus.len());
    buf.push(UDP_AUDIO);
    buf.extend_from_slice(&src.to_le_bytes());
    buf.extend_from_slice(&seq.to_le_bytes());
    buf.push(flags);
    buf.extend_from_slice(opus);
}

/// Parse a received datagram. Returns `None` for anything unrecognized.
pub fn parse_datagram(data: &[u8]) -> Option<Datagram<'_>> {
    match *data.first()? {
        UDP_BIND if data.len() >= BIND_LEN => Some(Datagram::Bind {
            id: u32::from_le_bytes(data[1..5].try_into().ok()?),
            token: data[5..BIND_LEN].try_into().ok()?,
        }),
        UDP_AUDIO if data.len() >= AUDIO_HEADER_LEN => Some(Datagram::Audio {
            src: u32::from_le_bytes(data[1..5].try_into().ok()?),
            seq: u32::from_le_bytes(data[5..9].try_into().ok()?),
            flags: data[9],
            opus: &data[AUDIO_HEADER_LEN..],
        }),
        _ => None,
    }
}

/// Overwrite the `src` field of an already-serialized AUDIO datagram.
///
/// The server uses this to stamp the authoritative session id of whoever sent
/// the datagram before relaying it, so a client cannot impersonate a peer by
/// forging `src` — and so the relay never has to rebuild the buffer.
pub fn set_audio_src(data: &mut [u8], src: u32) -> bool {
    if data.len() < AUDIO_HEADER_LEN || data[0] != UDP_AUDIO {
        return false;
    }
    data[AUDIO_SRC_OFFSET..AUDIO_SRC_OFFSET + 4].copy_from_slice(&src.to_le_bytes());
    true
}

// ---------------------------------------------------------------------------
// Encoding helpers
// ---------------------------------------------------------------------------

fn push_str(buf: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let mut len = bytes.len().min(u8::MAX as usize);
    while len > 0 && !s.is_char_boundary(len) {
        len -= 1;
    }
    buf.push(len as u8);
    buf.extend_from_slice(&bytes[..len]);
}

fn push_params(buf: &mut Vec<u8>, params: &AudioParams) {
    buf.push(params.channels);
    buf.extend_from_slice(&params.sample_rate.to_le_bytes());
    buf.extend_from_slice(&params.frame_samples.to_le_bytes());
}

fn take<'a>(rest: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
    if rest.len() < n {
        return Err(invalid("control frame truncated"));
    }
    let (head, tail) = rest.split_at(n);
    *rest = tail;
    Ok(head)
}

fn take_u8(rest: &mut &[u8]) -> io::Result<u8> {
    Ok(take(rest, 1)?[0])
}

fn take_u16(rest: &mut &[u8]) -> io::Result<u16> {
    Ok(u16::from_le_bytes(take(rest, 2)?.try_into().unwrap()))
}

fn take_u32(rest: &mut &[u8]) -> io::Result<u32> {
    Ok(u32::from_le_bytes(take(rest, 4)?.try_into().unwrap()))
}

fn take_array<const N: usize>(rest: &mut &[u8]) -> io::Result<[u8; N]> {
    Ok(take(rest, N)?.try_into().unwrap())
}

fn take_str(rest: &mut &[u8]) -> io::Result<String> {
    let len = take_u8(rest)? as usize;
    let bytes = take(rest, len)?;
    String::from_utf8(bytes.to_vec()).map_err(|_| invalid("name is not valid UTF-8"))
}

fn take_params(rest: &mut &[u8]) -> io::Result<AudioParams> {
    let channels = take_u8(rest)?;
    let sample_rate = take_u32(rest)?;
    let frame_samples = take_u16(rest)?;
    Ok(AudioParams {
        sample_rate,
        channels,
        frame_samples,
    })
}

fn invalid<E: Into<Box<dyn std::error::Error + Send + Sync>>>(msg: E) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARAMS: AudioParams = AudioParams {
        sample_rate: 48_000,
        channels: 1,
        frame_samples: 960,
    };

    /// Encode, then read back through the framing, as a stream peer would.
    fn round_trip(message: &Control) -> Control {
        let mut buf = Vec::new();
        message.encode(&mut buf);
        let mut cursor = io::Cursor::new(buf);
        let mut scratch = Vec::new();
        Control::read(&mut cursor, &mut scratch).expect("read back")
    }

    #[test]
    fn control_messages_round_trip() {
        let messages = [
            Control::Join {
                version: SESSION_VERSION,
                name: "Vincent".into(),
                client_pub: [0x11; KEY_LEN],
            },
            Control::ServerHello {
                server_pub: [0x22; KEY_LEN],
                auth_required: true,
            },
            Control::Auth {
                proof: [0x33; PROOF_LEN],
            },
            Control::Welcome {
                id: 7,
                params: PARAMS,
                bind_token: [0x44; TOKEN_LEN],
                audio_key: [0x55; KEY_LEN],
            },
            Control::Roster(vec![
                Participant {
                    id: 1,
                    name: "host".into(),
                },
                Participant {
                    id: 2,
                    name: "guest".into(),
                },
            ]),
            Control::Joined(Participant {
                id: 3,
                name: "third".into(),
            }),
            Control::Left { id: 3 },
            Control::Reject {
                reason: "server full".into(),
            },
            Control::Ping,
            Control::Pong,
        ];
        for message in messages {
            assert_eq!(round_trip(&message), message);
        }
    }

    #[test]
    fn encrypted_control_messages_round_trip() {
        let key = [0xAB; KEY_LEN];
        let mut tx = ControlCipher::new(&key, crate::crypto::DIR_SERVER_TO_CLIENT);
        let mut rx = ControlCipher::new(&key, crate::crypto::DIR_SERVER_TO_CLIENT);

        let msg = Control::Welcome {
            id: 2,
            params: PARAMS,
            bind_token: [0x12; TOKEN_LEN],
            audio_key: [0x34; KEY_LEN],
        };
        let mut wire = Vec::new();
        msg.write_encrypted(&mut wire, &mut tx).unwrap();
        let mut cursor = io::Cursor::new(wire);
        let mut scratch = Vec::new();
        assert_eq!(
            Control::read_encrypted(&mut cursor, &mut rx, &mut scratch).unwrap(),
            msg
        );
    }

    #[test]
    fn several_messages_read_back_in_order() {
        let mut stream = Vec::new();
        let first = Control::Left { id: 1 };
        let second = Control::Left { id: 2 };
        let mut buf = Vec::new();
        first.encode(&mut buf);
        stream.extend_from_slice(&buf);
        second.encode(&mut buf);
        stream.extend_from_slice(&buf);

        let mut cursor = io::Cursor::new(stream);
        let mut scratch = Vec::new();
        assert_eq!(Control::read(&mut cursor, &mut scratch).unwrap(), first);
        assert_eq!(Control::read(&mut cursor, &mut scratch).unwrap(), second);
        assert_eq!(
            Control::read(&mut cursor, &mut scratch).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn names_are_trimmed_sanitized_truncated_and_defaulted() {
        assert_eq!(normalize_name("  Bob \n", "anon"), "Bob");
        assert_eq!(normalize_name("   ", "anon"), "anon");
        // Control chars and ANSI ESC sequences are stripped so peers cannot
        // inject terminal escapes.
        assert_eq!(normalize_name("\x1b[31mEvil\x07\r\n", "anon"), "[31mEvil");
        assert_eq!(normalize_name("\x1b\r\n\0", "anon"), "anon");
        // Truncation lands on a character boundary, never mid-code-point.
        let long = "é".repeat(MAX_NAME_LEN);
        let normalized = normalize_name(&long, "anon");
        assert!(normalized.len() <= MAX_NAME_LEN);
        assert_eq!(normalized, "é".repeat(MAX_NAME_LEN / 2));
    }

    #[test]
    fn audio_datagram_round_trips() {
        let mut buf = Vec::new();
        write_audio(&mut buf, 9, 1234, FLAG_END_OF_TALKBURST, &[0xAA, 0xBB]);
        match parse_datagram(&buf).expect("parse") {
            Datagram::Audio {
                src,
                seq,
                flags,
                opus,
            } => {
                assert_eq!((src, seq, flags), (9, 1234, FLAG_END_OF_TALKBURST));
                assert_eq!(opus, &[0xAA, 0xBB]);
            }
            other => panic!("expected audio, got {other:?}"),
        }
    }

    #[test]
    fn bind_datagram_round_trips() {
        let mut buf = [0u8; BIND_LEN];
        let token = [0x9A; TOKEN_LEN];
        write_bind(&mut buf, 42, &token);
        match parse_datagram(&buf).expect("parse") {
            Datagram::Bind { id, token: got } => {
                assert_eq!(id, 42);
                assert_eq!(got, token);
            }
            other => panic!("expected bind, got {other:?}"),
        }
    }

    #[test]
    fn relay_can_restamp_the_source() {
        let mut buf = Vec::new();
        write_audio(&mut buf, 1, 5, 0, &[1, 2, 3]);
        assert!(set_audio_src(&mut buf, 99));
        match parse_datagram(&buf).expect("parse") {
            Datagram::Audio { src, seq, opus, .. } => {
                assert_eq!(src, 99);
                assert_eq!(seq, 5, "relay must not disturb the sequence number");
                assert_eq!(opus, &[1, 2, 3]);
            }
            other => panic!("expected audio, got {other:?}"),
        }
        // Refuses to stamp anything that is not an AUDIO datagram.
        let mut bind = [0u8; BIND_LEN];
        write_bind(&mut bind, 1, &[0u8; TOKEN_LEN]);
        assert!(!set_audio_src(&mut bind, 99));
    }

    #[test]
    fn garbage_is_rejected_not_panicked_on() {
        assert!(parse_datagram(&[]).is_none());
        assert!(parse_datagram(&[UDP_AUDIO, 0, 0]).is_none()); // too short
        assert!(parse_datagram(&[200, 1, 2, 3, 4, 5]).is_none()); // unknown type
        assert!(Control::parse(&[]).is_err());
        assert!(Control::parse(&[CTRL_JOIN]).is_err()); // truncated
                                                        // A name length that overruns the frame must not panic.
        assert!(Control::parse(&[CTRL_JOINED, 1, 0, 0, 0, 200, b'x']).is_err());
    }

    #[test]
    fn an_unknown_message_type_is_skipped_rather_than_fatal() {
        // A build that has never heard of type 200 must keep the connection
        // usable, so a newer peer can add messages without breaking this one.
        assert_eq!(
            Control::parse(&[200, 1, 2, 3]).unwrap(),
            Control::Unknown { kind: 200 }
        );
        assert_eq!(
            round_trip(&Control::Unknown { kind: 200 }),
            Control::Unknown { kind: 200 }
        );

        // And a later frame still reads back cleanly after one.
        let mut stream = Vec::new();
        let mut buf = Vec::new();
        Control::Unknown { kind: 200 }.encode(&mut buf);
        stream.extend_from_slice(&buf);
        Control::Left { id: 9 }.encode(&mut buf);
        stream.extend_from_slice(&buf);

        let mut cursor = io::Cursor::new(stream);
        let mut scratch = Vec::new();
        assert_eq!(
            Control::read(&mut cursor, &mut scratch).unwrap(),
            Control::Unknown { kind: 200 }
        );
        assert_eq!(
            Control::read(&mut cursor, &mut scratch).unwrap(),
            Control::Left { id: 9 }
        );
    }

    #[test]
    fn oversized_control_frames_are_refused() {
        let len = (MAX_CONTROL_FRAME + 1) as u16;
        let mut stream = len.to_le_bytes().to_vec();
        stream.push(CTRL_LEFT);
        let mut cursor = io::Cursor::new(stream);
        let mut scratch = Vec::new();
        assert_eq!(
            Control::read(&mut cursor, &mut scratch).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn overlong_utf8_reject_reason_truncates_on_char_boundary() {
        // 200 two-byte chars = 400 bytes, exceeding u8::MAX (255).
        let reason = "é".repeat(200);
        let decoded = round_trip(&Control::Reject { reason });
        match decoded {
            Control::Reject { reason } => {
                assert!(reason.len() <= u8::MAX as usize);
                assert_eq!(reason, "é".repeat(u8::MAX as usize / 2));
            }
            other => panic!("expected reject, got {other:?}"),
        }
    }

    #[test]
    fn bogus_roster_count_fails_cleanly_without_over_allocating() {
        // Claim 65,535 participants in a 3-byte frame.
        assert!(Control::parse(&[CTRL_ROSTER, 0xFF, 0xFF]).is_err());
    }

    #[test]
    fn audio_params_validation_rejects_nonsense() {
        assert!(PARAMS.validate().is_ok());
        assert!(AudioParams {
            sample_rate: 0,
            ..PARAMS
        }
        .validate()
        .is_err());
        assert!(AudioParams {
            channels: 0,
            ..PARAMS
        }
        .validate()
        .is_err());
        assert!(AudioParams {
            frame_samples: 0,
            ..PARAMS
        }
        .validate()
        .is_err());
    }
}
