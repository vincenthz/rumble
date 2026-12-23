//! Authenticated encryption and key exchange for rumble sessions.
//!
//! Every v4 session performs an ephemeral X25519 key exchange during the TCP
//! handshake and derives directional ChaCha20-Poly1305 keys via HKDF-SHA256.
//! When a room password is configured, it is mixed into the key derivation and
//! verified in constant time before the peer is admitted.
//!
//! Once the handshake completes:
//! * Every TCP control frame is encrypted and authenticated with a per-peer,
//!   per-direction [`ControlCipher`] using a monotonic 64-bit nonce.
//! * The server distributes a fresh 256-bit room `audio_key` inside the
//!   encrypted `WELCOME` message; every UDP `AUDIO` datagram's Opus payload is
//!   encrypted with [`AudioCipher`], binding `(type, src, seq, flags)` as AAD.
//! * Each peer also receives a 128-bit random `bind_token` inside `WELCOME` to
//!   authenticate its UDP `BIND` datagrams.

use std::io;

use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use hkdf::Hkdf;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

use crate::session::{AUDIO_HEADER_LEN, UDP_AUDIO};

/// Length of an X25519 public key or symmetric ChaCha20-Poly1305 key.
pub const KEY_LEN: usize = 32;
/// Length of a random per-peer UDP `BIND` authentication token.
pub const TOKEN_LEN: usize = 16;
/// Length of a Poly1305 authentication tag.
pub const TAG_LEN: usize = 16;
/// Length of the client authentication proof sent during handshake.
pub const PROOF_LEN: usize = 32;

/// Direction byte for client-to-server TCP control frames.
pub const DIR_CLIENT_TO_SERVER: u8 = 0;
/// Direction byte for server-to-client TCP control frames.
pub const DIR_SERVER_TO_CLIENT: u8 = 1;

/// Fill an array with OS cryptographically secure random bytes.
pub fn random_bytes<const N: usize>() -> io::Result<[u8; N]> {
    let mut buf = [0u8; N];
    getrandom::getrandom(&mut buf)
        .map_err(|e| io::Error::other(format!("OS randomness failed: {e}")))?;
    Ok(buf)
}

/// Constant-time slice equality check.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// Ephemeral X25519 keypair used for one TCP handshake.
pub struct Keypair {
    secret: StaticSecret,
    public: [u8; KEY_LEN],
}

impl Keypair {
    /// Generate a fresh ephemeral X25519 keypair from OS randomness.
    pub fn generate() -> io::Result<Self> {
        let seed = Zeroizing::new(random_bytes::<KEY_LEN>()?);
        let secret = StaticSecret::from(*seed);
        let public = PublicKey::from(&secret).to_bytes();
        Ok(Self { secret, public })
    }

    /// Public key bytes to send on the wire.
    pub fn public_bytes(&self) -> [u8; KEY_LEN] {
        self.public
    }

    /// Perform X25519 Diffie-Hellman with `peer_public`, rejecting low-order
    /// non-contributory points.
    pub fn diffie_hellman(
        self,
        peer_public: [u8; KEY_LEN],
    ) -> io::Result<Zeroizing<[u8; KEY_LEN]>> {
        let shared = self.secret.diffie_hellman(&PublicKey::from(peer_public));
        if !shared.was_contributory() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid peer X25519 public key",
            ));
        }
        Ok(Zeroizing::new(*shared.as_bytes()))
    }
}

/// Keys derived from one TCP handshake.
pub struct HandshakeKeys {
    pub c2s_key: Zeroizing<[u8; KEY_LEN]>,
    pub s2c_key: Zeroizing<[u8; KEY_LEN]>,
    pub client_auth_proof: Zeroizing<[u8; PROOF_LEN]>,
    pub server_auth_proof: Zeroizing<[u8; PROOF_LEN]>,
}

/// Derive directional TCP control keys and mutual authentication proofs from
/// the X25519 shared secret, both ephemeral public keys, and optional password.
pub fn derive_handshake_keys(
    shared_secret: &[u8; KEY_LEN],
    client_pub: &[u8; KEY_LEN],
    server_pub: &[u8; KEY_LEN],
    password: Option<&str>,
) -> HandshakeKeys {
    let mut salt = [0u8; KEY_LEN * 2];
    salt[..KEY_LEN].copy_from_slice(client_pub);
    salt[KEY_LEN..].copy_from_slice(server_pub);

    let pass_bytes = password.unwrap_or("").as_bytes();
    let mut ikm = Zeroizing::new(Vec::with_capacity(KEY_LEN + pass_bytes.len()));
    ikm.extend_from_slice(shared_secret);
    ikm.extend_from_slice(pass_bytes);

    let hk = Hkdf::<Sha256>::new(Some(&salt), &ikm);

    let mut c2s_key = Zeroizing::new([0u8; KEY_LEN]);
    let mut s2c_key = Zeroizing::new([0u8; KEY_LEN]);
    let mut client_auth_proof = Zeroizing::new([0u8; PROOF_LEN]);
    let mut server_auth_proof = Zeroizing::new([0u8; PROOF_LEN]);

    hk.expand(b"rumble-v4-c2s-control", &mut *c2s_key)
        .expect("32-byte HKDF expand");
    hk.expand(b"rumble-v4-s2c-control", &mut *s2c_key)
        .expect("32-byte HKDF expand");
    hk.expand(b"rumble-v4-client-auth", &mut *client_auth_proof)
        .expect("32-byte HKDF expand");
    hk.expand(b"rumble-v4-server-auth", &mut *server_auth_proof)
        .expect("32-byte HKDF expand");

    HandshakeKeys {
        c2s_key,
        s2c_key,
        client_auth_proof,
        server_auth_proof,
    }
}

/// Stateful directional AEAD cipher for framed TCP control messages.
pub struct ControlCipher {
    cipher: ChaCha20Poly1305,
    direction: u8,
    seq: u64,
}

impl ControlCipher {
    pub fn new(key: &[u8; KEY_LEN], direction: u8) -> Self {
        Self {
            cipher: ChaCha20Poly1305::new(key.into()),
            direction,
            seq: 0,
        }
    }

    fn next_nonce(&mut self) -> io::Result<[u8; 12]> {
        if self.seq == u64::MAX {
            return Err(io::Error::other("control cipher nonce space exhausted"));
        }
        let mut nonce = [0u8; 12];
        nonce[0] = self.direction;
        nonce[4..12].copy_from_slice(&self.seq.to_le_bytes());
        self.seq += 1;
        Ok(nonce)
    }

    /// Encrypt `plaintext` into `out` (replacing `out`), appending the 16-byte
    /// Poly1305 authentication tag.
    pub fn seal(&mut self, plaintext: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        let nonce_bytes = self.next_nonce()?;
        let nonce = Nonce::from_slice(&nonce_bytes);
        let aad = [self.direction];

        out.clear();
        out.reserve(plaintext.len() + TAG_LEN);
        out.extend_from_slice(plaintext);
        self.cipher
            .encrypt_in_place(nonce, &aad, out)
            .map_err(|_| io::Error::other("control frame encryption failed"))
    }

    /// Decrypt and authenticate `ciphertext` (including its 16-byte tag) into
    /// `out` (replacing `out`).
    pub fn open(&mut self, ciphertext: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        if ciphertext.len() < TAG_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "encrypted control frame truncated",
            ));
        }
        let nonce_bytes = self.next_nonce()?;
        let nonce = Nonce::from_slice(&nonce_bytes);
        let aad = [self.direction];

        out.clear();
        out.extend_from_slice(ciphertext);
        self.cipher.decrypt_in_place(nonce, &aad, out).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "control frame authentication failed",
            )
        })
    }
}

/// Stateless AEAD cipher for session UDP `AUDIO` datagrams.
///
/// The 10-byte audio header `[type=4, src:u32, seq:u32, flags:u8]` is sent in
/// cleartext and bound as AEAD associated data; `(src, seq)` forms the unique
/// 12-byte nonce so the cipher is safe to share across threads with `&self`.
#[derive(Clone)]
pub struct AudioCipher {
    cipher: ChaCha20Poly1305,
}

impl AudioCipher {
    pub fn new(key: &[u8; KEY_LEN]) -> Self {
        Self {
            cipher: ChaCha20Poly1305::new(key.into()),
        }
    }

    fn nonce_for(src: u32, seq: u32) -> [u8; 12] {
        let mut nonce = [0u8; 12];
        nonce[0..4].copy_from_slice(&src.to_le_bytes());
        nonce[4..8].copy_from_slice(&seq.to_le_bytes());
        nonce
    }

    /// Serialize and encrypt one `AUDIO` datagram into `out` (replacing `out`).
    pub fn seal_audio(
        &self,
        src: u32,
        seq: u32,
        flags: u8,
        opus: &[u8],
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        out.clear();
        out.reserve(AUDIO_HEADER_LEN + opus.len() + TAG_LEN);
        out.push(UDP_AUDIO);
        out.extend_from_slice(&src.to_le_bytes());
        out.extend_from_slice(&seq.to_le_bytes());
        out.push(flags);

        let aad: [u8; AUDIO_HEADER_LEN] = out[..AUDIO_HEADER_LEN].try_into().unwrap();
        let nonce_bytes = Self::nonce_for(src, seq);
        let nonce = Nonce::from_slice(&nonce_bytes);

        let payload_start = out.len();
        out.extend_from_slice(opus);
        let tag = self
            .cipher
            .encrypt_in_place_detached(nonce, &aad, &mut out[payload_start..])
            .map_err(|_| io::Error::other("audio encryption failed"))?;
        out.extend_from_slice(&tag);
        Ok(())
    }

    /// Authenticate and decrypt one `AUDIO` datagram into `plain_out`
    /// (replacing `plain_out`), returning `(src, seq, flags)`.
    pub fn open_audio(
        &self,
        datagram: &[u8],
        plain_out: &mut Vec<u8>,
    ) -> io::Result<(u32, u32, u8)> {
        if datagram.len() < AUDIO_HEADER_LEN + TAG_LEN || datagram[0] != UDP_AUDIO {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid or truncated encrypted audio datagram",
            ));
        }
        let src = u32::from_le_bytes(datagram[1..5].try_into().unwrap());
        let seq = u32::from_le_bytes(datagram[5..9].try_into().unwrap());
        let flags = datagram[9];
        let aad = &datagram[..AUDIO_HEADER_LEN];
        let body = &datagram[AUDIO_HEADER_LEN..];
        let ct_len = body.len() - TAG_LEN;
        let (ciphertext, tag) = body.split_at(ct_len);

        let nonce_bytes = Self::nonce_for(src, seq);
        let nonce = Nonce::from_slice(&nonce_bytes);

        plain_out.clear();
        plain_out.extend_from_slice(ciphertext);
        self.cipher
            .decrypt_in_place_detached(nonce, aad, plain_out, tag.into())
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "audio datagram authentication failed",
                )
            })?;
        Ok((src, seq, flags))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_exchange_derives_identical_keys_with_matching_password() {
        let client_kp = Keypair::generate().unwrap();
        let server_kp = Keypair::generate().unwrap();
        let c_pub = client_kp.public_bytes();
        let s_pub = server_kp.public_bytes();

        let c_ss = client_kp.diffie_hellman(s_pub).unwrap();
        let s_ss = server_kp.diffie_hellman(c_pub).unwrap();
        assert_eq!(*c_ss, *s_ss);

        let c_keys = derive_handshake_keys(&c_ss, &c_pub, &s_pub, Some("secret"));
        let s_keys = derive_handshake_keys(&s_ss, &c_pub, &s_pub, Some("secret"));
        assert_eq!(*c_keys.c2s_key, *s_keys.c2s_key);
        assert_eq!(*c_keys.s2c_key, *s_keys.s2c_key);
        assert_eq!(*c_keys.client_auth_proof, *s_keys.client_auth_proof);
        assert_eq!(*c_keys.server_auth_proof, *s_keys.server_auth_proof);
        assert_ne!(*c_keys.c2s_key, *c_keys.s2c_key);
        assert_ne!(*c_keys.client_auth_proof, *c_keys.server_auth_proof);

        // Wrong password must derive a different auth proof.
        let wrong = derive_handshake_keys(&c_ss, &c_pub, &s_pub, Some("wrong"));
        assert!(!ct_eq(
            &*wrong.client_auth_proof,
            &*s_keys.client_auth_proof
        ));
    }

    #[test]
    fn low_order_x25519_public_key_is_rejected() {
        let kp = Keypair::generate().unwrap();
        assert!(kp.diffie_hellman([0u8; KEY_LEN]).is_err());
    }

    #[test]
    fn control_cipher_round_trips_and_detects_tampering() {
        let key = random_bytes::<KEY_LEN>().unwrap();
        let mut enc = ControlCipher::new(&key, DIR_SERVER_TO_CLIENT);
        let mut dec = ControlCipher::new(&key, DIR_SERVER_TO_CLIENT);

        let mut ct = Vec::new();
        let mut pt = Vec::new();
        enc.seal(b"hello world", &mut ct).unwrap();
        assert_ne!(ct, b"hello world");
        dec.open(&ct, &mut pt).unwrap();
        assert_eq!(pt, b"hello world");

        // Flipping a bit must fail authentication.
        let mut ct2 = Vec::new();
        enc.seal(b"second frame", &mut ct2).unwrap();
        ct2[0] ^= 0x01;
        assert!(dec.open(&ct2, &mut pt).is_err());
    }

    #[test]
    fn audio_cipher_round_trips_and_binds_header_fields() {
        let key = random_bytes::<KEY_LEN>().unwrap();
        let cipher = AudioCipher::new(&key);

        let mut datagram = Vec::new();
        cipher
            .seal_audio(7, 42, 0x01, &[1, 2, 3, 4], &mut datagram)
            .unwrap();

        let mut plain = Vec::new();
        let (src, seq, flags) = cipher.open_audio(&datagram, &mut plain).unwrap();
        assert_eq!((src, seq, flags), (7, 42, 0x01));
        assert_eq!(plain, &[1, 2, 3, 4]);

        // Tampering with src, seq, or flags in the header must fail AEAD check.
        let mut bad_src = datagram.clone();
        bad_src[1] ^= 0x01;
        assert!(cipher.open_audio(&bad_src, &mut plain).is_err());

        let mut bad_flags = datagram.clone();
        bad_flags[9] ^= 0x01;
        assert!(cipher.open_audio(&bad_flags, &mut plain).is_err());
    }
}
