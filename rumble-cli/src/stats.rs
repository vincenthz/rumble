//! Live statistics shared across threads and a background reporter that prints
//! a one-line summary every second.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rumble_core::buffer::AudioBuffer;

#[derive(Default)]
pub struct Stats {
    /// Opus packets sent / received.
    pub packets: AtomicU64,
    /// Payload bytes sent / received (excludes framing).
    pub bytes: AtomicU64,
    /// Samples dropped because a buffer overflowed.
    pub dropped: AtomicU64,
    /// Samples of silence played because a buffer underran (receiver only).
    pub underruns: Arc<AtomicU64>,
    /// Datagrams detected as lost via sequence gaps (UDP receiver only).
    pub lost: AtomicU64,
    /// Frames suppressed by the voice-activity gate (sender only).
    pub gated: AtomicU64,
}

pub enum Role {
    Sender,
    Receiver,
}

/// Spawn a thread that prints a stats line once per second until `running`
/// becomes false. `buffer`, when present, reports current buffer fill in ms.
pub fn spawn_reporter(
    stats: Arc<Stats>,
    buffer: Option<Arc<AudioBuffer>>,
    running: Arc<AtomicBool>,
    role: Role,
    sample_rate: u32,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let start = Instant::now();
        let mut last = start;
        let mut last_bytes = 0u64;
        let mut last_packets = 0u64;
        let mut last_gated = 0u64;

        while running.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(1000));
            if !running.load(Ordering::Relaxed) {
                break;
            }

            let now = Instant::now();
            let dt = now.duration_since(last).as_secs_f64().max(1e-3);
            last = now;

            let bytes = stats.bytes.load(Ordering::Relaxed);
            let packets = stats.packets.load(Ordering::Relaxed);
            let sent_delta = packets.saturating_sub(last_packets);
            let kbps = (bytes.saturating_sub(last_bytes) as f64 * 8.0 / 1000.0) / dt;
            let pps = sent_delta as f64 / dt;
            last_bytes = bytes;
            last_packets = packets;

            let elapsed = now.duration_since(start).as_secs();

            match role {
                Role::Sender => {
                    let dropped = stats.dropped.load(Ordering::Relaxed);
                    let gated = stats.gated.load(Ordering::Relaxed);
                    let gated_delta = gated.saturating_sub(last_gated);
                    last_gated = gated;
                    let voice_pct = voice_activity_pct(sent_delta, gated_delta);
                    println!(
                        "[{elapsed:>4}s] sent {packets:>7} pkt | {pps:>6.1} pkt/s | {kbps:>6.1} kbit/s | voice {voice_pct:>3.0}% | dropped {dropped}"
                    );
                }
                Role::Receiver => {
                    let underruns = stats.underruns.load(Ordering::Relaxed);
                    let lost = stats.lost.load(Ordering::Relaxed);
                    let buf_ms = buffer
                        .as_ref()
                        .map(|b| b.len() as f64 * 1000.0 / sample_rate as f64)
                        .unwrap_or(0.0);
                    println!(
                        "[{elapsed:>4}s] recv {packets:>7} pkt | {pps:>6.1} pkt/s | {kbps:>6.1} kbit/s | buffer {buf_ms:>5.1} ms | lost {lost} | underruns {underruns}"
                    );
                }
            }
        }
    })
}

fn voice_activity_pct(sent_delta: u64, gated_delta: u64) -> f64 {
    let considered = sent_delta + gated_delta;
    if considered > 0 {
        100.0 * sent_delta as f64 / considered as f64
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_activity_percentage_reflects_sent_vs_gated() {
        assert_eq!(voice_activity_pct(0, 0), 0.0);
        assert_eq!(voice_activity_pct(50, 0), 100.0);
        assert_eq!(voice_activity_pct(0, 50), 0.0);
        assert!((voice_activity_pct(25, 75) - 25.0).abs() < 1e-6);
    }
}
