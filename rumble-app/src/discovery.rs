//! Lightweight LAN session auto-discovery via UDP broadcast beacons.
//!
//! Hosting a session optionally broadcasts a small beacon every 2 seconds on
//! UDP port [`DISCOVERY_PORT`] so other machines on the same LAN see it
//! automatically without having to look up and type IP addresses. Both
//! announcing and scanning are strictly best-effort: if the port is busy or
//! broadcast is blocked by a firewall, rumble simply continues without it.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rumble_core::session;

/// UDP port used for LAN discovery beacons.
pub const DISCOVERY_PORT: u16 = 40001;
const BEACON_MAGIC: &[u8; 6] = b"RMBLD1";
const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(2);
const EXPIRE_AFTER: Duration = Duration::from_secs(7);

/// A session discovered on the local network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredServer {
    pub host: IpAddr,
    pub port: u16,
    pub name: String,
    pub auth_required: bool,
}

impl DiscoveredServer {
    /// Formatted `host:port` string suitable for connecting.
    pub fn address(&self) -> String {
        match self.host {
            IpAddr::V4(v4) => format!("{v4}:{}", self.port),
            IpAddr::V6(v6) => format!("[{v6}]:{}", self.port),
        }
    }
}

/// Encode one LAN beacon packet.
pub fn encode_beacon(port: u16, auth_required: bool, host_name: &str) -> Vec<u8> {
    let clean = session::normalize_name(host_name, "host");
    let bytes = clean.as_bytes();
    let len = bytes.len().min(u8::MAX as usize);
    let mut out = Vec::with_capacity(BEACON_MAGIC.len() + 2 + 1 + 1 + len);
    out.extend_from_slice(BEACON_MAGIC);
    out.extend_from_slice(&port.to_le_bytes());
    out.push(u8::from(auth_required));
    out.push(len as u8);
    out.extend_from_slice(&bytes[..len]);
    out
}

/// Parse one LAN beacon packet. Returns `(port, auth_required, host_name)`.
pub fn parse_beacon(data: &[u8]) -> Option<(u16, bool, String)> {
    if data.len() < BEACON_MAGIC.len() + 4 || &data[..BEACON_MAGIC.len()] != BEACON_MAGIC {
        return None;
    }
    let port = u16::from_le_bytes(data[6..8].try_into().ok()?);
    if port == 0 {
        return None;
    }
    let auth_required = data[8] != 0;
    let name_len = data[9] as usize;
    if data.len() < 10 + name_len {
        return None;
    }
    let raw = std::str::from_utf8(&data[10..10 + name_len]).ok()?;
    let name = session::normalize_name(raw, "host");
    Some((port, auth_required, name))
}

/// Periodically broadcasts a hosted session on the LAN until dropped.
pub struct LanAnnouncer {
    running: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl LanAnnouncer {
    /// Start announcing a session hosted on `port`. Returns `None` if UDP
    /// broadcast cannot be initialized.
    pub fn start(port: u16, auth_required: bool, host_name: &str) -> Option<Self> {
        let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.set_broadcast(true).ok()?;
        let payload = encode_beacon(port, auth_required, host_name);
        let running = Arc::new(AtomicBool::new(true));
        let flag = running.clone();
        let target = SocketAddr::from(([255, 255, 255, 255], DISCOVERY_PORT));

        let worker = thread::spawn(move || {
            let mut last_sent = Instant::now() - ANNOUNCE_INTERVAL;
            while flag.load(Ordering::Relaxed) {
                if last_sent.elapsed() >= ANNOUNCE_INTERVAL {
                    let _ = socket.send_to(&payload, target);
                    last_sent = Instant::now();
                }
                thread::sleep(Duration::from_millis(200));
            }
        });

        Some(Self {
            running,
            worker: Some(worker),
        })
    }
}

impl Drop for LanAnnouncer {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

type DiscoveryMap = HashMap<(IpAddr, u16), (DiscoveredServer, Instant)>;

/// Listens for LAN session beacons in the background.
pub struct LanScanner {
    running: Arc<AtomicBool>,
    entries: Arc<Mutex<DiscoveryMap>>,
    worker: Option<JoinHandle<()>>,
}

impl LanScanner {
    /// Start scanning on [`DISCOVERY_PORT`]. Returns `None` if the port is
    /// unavailable (e.g. another local instance is already bound).
    pub fn start() -> Option<Self> {
        let socket = UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], DISCOVERY_PORT))).ok()?;
        socket
            .set_read_timeout(Some(Duration::from_millis(250)))
            .ok()?;

        let running = Arc::new(AtomicBool::new(true));
        let entries: Arc<Mutex<DiscoveryMap>> = Arc::new(Mutex::new(HashMap::new()));

        let flag = running.clone();
        let map = entries.clone();
        let worker = thread::spawn(move || {
            let mut buf = [0u8; 256];
            while flag.load(Ordering::Relaxed) {
                if let Ok((len, from)) = socket.recv_from(&mut buf) {
                    if let Some((port, auth_required, name)) = parse_beacon(&buf[..len]) {
                        let server = DiscoveredServer {
                            host: from.ip(),
                            port,
                            name,
                            auth_required,
                        };
                        map.lock()
                            .unwrap()
                            .insert((from.ip(), port), (server, Instant::now()));
                    }
                }
            }
        });

        Some(Self {
            running,
            entries,
            worker: Some(worker),
        })
    }

    /// Snapshot currently active LAN sessions, pruning stale entries.
    pub fn discovered(&self) -> Vec<DiscoveredServer> {
        let now = Instant::now();
        let mut map = self.entries.lock().unwrap();
        map.retain(|_, (_, seen)| now.saturating_duration_since(*seen) <= EXPIRE_AFTER);
        let mut list: Vec<DiscoveredServer> = map.values().map(|(s, _)| s.clone()).collect();
        list.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.address().cmp(&b.address()))
        });
        list
    }
}

impl Drop for LanScanner {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beacon_round_trips_and_sanitizes_name() {
        let pkt = encode_beacon(4000, true, "  Alice\x1b[31m  ");
        let (port, auth, name) = parse_beacon(&pkt).expect("parse beacon");
        assert_eq!(port, 4000);
        assert!(auth);
        assert_eq!(name, "Alice[31m");
    }

    #[test]
    fn invalid_beacons_are_rejected() {
        assert!(parse_beacon(&[]).is_none());
        assert!(parse_beacon(b"WRONG!123456").is_none());
        let zero_port = encode_beacon(0, false, "host");
        assert!(parse_beacon(&zero_port).is_none());
    }
}
