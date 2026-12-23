//! Lock-free bounded mono sample ring buffer shared between the audio callback
//! thread and the encoder/network thread.
//!
//! Internally the ring stores `f32` samples as `AtomicU32` bit patterns in a
//! fixed-size pre-allocated slice (power-of-two length), with `Acquire`/`Release`
//! read and write cursors. This gives:
//! * **Zero `unsafe` code** and **zero mutex blocking** on real-time audio
//!   callbacks.
//! * **Zero heap allocations** after [`AudioBuffer::new`].
//! * Optional [`AudioBuffer::wait_for`] wakeup via a condition variable for
//!   non-realtime consumers (such as the encoder thread), avoiding 2 ms busy
//!   polling while keeping the producer's audio callback non-blocking
//!   (`try_lock` only when a consumer is actively waiting).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// Downmix interleaved `f32` frames to mono, replacing `out`.
///
/// When `channel` is `Some(ch)`, extracts that single channel (clamped to
/// `channels - 1`), which avoids -6 dB+ attenuation on multi-channel USB audio
/// interfaces where a mono mic is plugged into one input. When `None`, averages
/// all channels.
pub fn downmix_f32_channel(
    data: &[f32],
    channels: usize,
    channel: Option<usize>,
    out: &mut Vec<f32>,
) {
    out.clear();
    if channels <= 1 {
        out.extend_from_slice(data);
        return;
    }
    let frames = data.len() / channels;
    out.reserve(frames);
    if let Some(ch) = channel {
        let idx = ch.min(channels - 1);
        for frame in data.chunks_exact(channels) {
            out.push(frame[idx]);
        }
        return;
    }
    let inv = 1.0 / channels as f32;
    for frame in data.chunks_exact(channels) {
        out.push(frame.iter().sum::<f32>() * inv);
    }
}

/// Downmix interleaved `f32` frames to mono, replacing `out`.
pub fn downmix_f32(data: &[f32], channels: usize, out: &mut Vec<f32>) {
    downmix_f32_channel(data, channels, None, out);
}

/// Downmix interleaved `i16` frames to mono `f32`, replacing `out`.
pub fn downmix_i16_channel(
    data: &[i16],
    channels: usize,
    channel: Option<usize>,
    out: &mut Vec<f32>,
) {
    const SCALE: f32 = 1.0 / 32768.0;
    out.clear();
    if channels <= 1 {
        out.extend(data.iter().map(|&s| s as f32 * SCALE));
        return;
    }
    let frames = data.len() / channels;
    out.reserve(frames);
    if let Some(ch) = channel {
        let idx = ch.min(channels - 1);
        for frame in data.chunks_exact(channels) {
            out.push(frame[idx] as f32 * SCALE);
        }
        return;
    }
    let inv = SCALE / channels as f32;
    for frame in data.chunks_exact(channels) {
        let sum: i32 = frame.iter().map(|&x| x as i32).sum();
        out.push(sum as f32 * inv);
    }
}

/// Downmix interleaved `i16` frames to mono `f32`, replacing `out`.
pub fn downmix_i16(data: &[i16], channels: usize, out: &mut Vec<f32>) {
    downmix_i16_channel(data, channels, None, out);
}

/// Downmix interleaved `i32` frames to mono `f32`, replacing `out`.
pub fn downmix_i32_channel(
    data: &[i32],
    channels: usize,
    channel: Option<usize>,
    out: &mut Vec<f32>,
) {
    const SCALE: f64 = 1.0 / 2_147_483_648.0;
    out.clear();
    if channels <= 1 {
        out.extend(data.iter().map(|&s| (s as f64 * SCALE) as f32));
        return;
    }
    let frames = data.len() / channels;
    out.reserve(frames);
    if let Some(ch) = channel {
        let idx = ch.min(channels - 1);
        for frame in data.chunks_exact(channels) {
            out.push((frame[idx] as f64 * SCALE) as f32);
        }
        return;
    }
    let inv = SCALE / channels as f64;
    for frame in data.chunks_exact(channels) {
        let sum: i64 = frame.iter().map(|&x| x as i64).sum();
        out.push((sum as f64 * inv) as f32);
    }
}

/// Downmix interleaved `u16` frames (unsigned PCM centered at 32768) to mono `f32`.
pub fn downmix_u16_channel(
    data: &[u16],
    channels: usize,
    channel: Option<usize>,
    out: &mut Vec<f32>,
) {
    const SCALE: f32 = 1.0 / 32768.0;
    out.clear();
    if channels <= 1 {
        out.extend(data.iter().map(|&s| (s as i32 - 32768) as f32 * SCALE));
        return;
    }
    let frames = data.len() / channels;
    out.reserve(frames);
    if let Some(ch) = channel {
        let idx = ch.min(channels - 1);
        for frame in data.chunks_exact(channels) {
            out.push((frame[idx] as i32 - 32768) as f32 * SCALE);
        }
        return;
    }
    let inv = SCALE / channels as f32;
    for frame in data.chunks_exact(channels) {
        let sum: i32 = frame.iter().map(|&x| x as i32 - 32768).sum();
        out.push(sum as f32 * inv);
    }
}

/// Lock-free bounded SPSC ring buffer for mono `f32` audio samples.
pub struct AudioBuffer {
    slots: Box<[AtomicU32]>,
    mask: usize,
    capacity: usize,
    read: AtomicUsize,
    write: AtomicUsize,
    /// Set by a consumer blocked in [`AudioBuffer::wait_for`]; avoids touching
    /// the condvar mutex on the audio thread when nobody is sleeping.
    waiting: AtomicBool,
    wake_lock: Mutex<()>,
    wake_cvar: Condvar,
}

impl AudioBuffer {
    /// Create a pre-allocated ring buffer holding at least `capacity` samples.
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        let ring_len = capacity.next_power_of_two();
        let slots: Vec<AtomicU32> = (0..ring_len).map(|_| AtomicU32::new(0)).collect();
        Self {
            slots: slots.into_boxed_slice(),
            mask: ring_len - 1,
            capacity,
            read: AtomicUsize::new(0),
            write: AtomicUsize::new(0),
            waiting: AtomicBool::new(false),
            wake_lock: Mutex::new(()),
            wake_cvar: Condvar::new(),
        }
    }

    /// Configured maximum number of mono samples held before overflow.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of mono samples currently buffered.
    pub fn len(&self) -> usize {
        let w = self.write.load(Ordering::Acquire);
        let r = self.read.load(Ordering::Acquire);
        w.wrapping_sub(r)
    }

    /// Whether the buffer currently holds zero samples.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Push already-mono samples without locking or allocating.
    ///
    /// If the buffer is full, excess incoming samples are dropped and counted
    /// in the return value, keeping the real-time producer strictly wait-free.
    pub fn push_mono(&self, samples: &[f32]) -> usize {
        if samples.is_empty() {
            return 0;
        }
        let w = self.write.load(Ordering::Relaxed);
        let r = self.read.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let free = self.capacity.saturating_sub(used);
        let n = samples.len().min(free);
        for (i, &sample) in samples.iter().take(n).enumerate() {
            self.slots[(w.wrapping_add(i)) & self.mask].store(sample.to_bits(), Ordering::Relaxed);
        }
        if n > 0 {
            self.write.store(w.wrapping_add(n), Ordering::Release);
            self.notify_waiter();
        }
        samples.len() - n
    }

    /// Push interleaved `f32` samples, downmixing `channels` channels to mono.
    /// Returns the number of mono samples dropped due to overflow.
    pub fn push_interleaved_f32(&self, data: &[f32], channels: usize) -> usize {
        if channels <= 1 {
            return self.push_mono(data);
        }
        let frames = data.len() / channels;
        if frames == 0 {
            return 0;
        }
        let w = self.write.load(Ordering::Relaxed);
        let r = self.read.load(Ordering::Acquire);
        let free = self.capacity.saturating_sub(w.wrapping_sub(r));
        let n = frames.min(free);
        let inv = 1.0 / channels as f32;
        for (i, frame) in data.chunks_exact(channels).take(n).enumerate() {
            let sum: f32 = frame.iter().sum();
            self.slots[(w.wrapping_add(i)) & self.mask]
                .store((sum * inv).to_bits(), Ordering::Relaxed);
        }
        if n > 0 {
            self.write.store(w.wrapping_add(n), Ordering::Release);
            self.notify_waiter();
        }
        frames - n
    }

    /// Push interleaved `i16` samples, converting to `f32` and downmixing
    /// `channels` channels to mono. Returns the number of samples dropped.
    pub fn push_interleaved_i16(&self, data: &[i16], channels: usize) -> usize {
        const SCALE: f32 = 1.0 / 32768.0;
        let ch = channels.max(1);
        let frames = data.len() / ch;
        if frames == 0 {
            return 0;
        }
        let w = self.write.load(Ordering::Relaxed);
        let r = self.read.load(Ordering::Acquire);
        let free = self.capacity.saturating_sub(w.wrapping_sub(r));
        let n = frames.min(free);
        let inv = SCALE / ch as f32;
        for (i, frame) in data.chunks_exact(ch).take(n).enumerate() {
            let sum: i32 = frame.iter().map(|&x| x as i32).sum();
            self.slots[(w.wrapping_add(i)) & self.mask]
                .store((sum as f32 * inv).to_bits(), Ordering::Relaxed);
        }
        if n > 0 {
            self.write.store(w.wrapping_add(n), Ordering::Release);
            self.notify_waiter();
        }
        frames - n
    }

    /// Pop up to `out.len()` mono samples into `out` without locking.
    /// Returns the number of samples actually popped (less than `out.len()` on
    /// underrun).
    pub fn pop_into(&self, out: &mut [f32]) -> usize {
        let r = self.read.load(Ordering::Relaxed);
        let w = self.write.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r);
        let n = out.len().min(avail);
        for (i, slot) in out.iter_mut().take(n).enumerate() {
            *slot =
                f32::from_bits(self.slots[(r.wrapping_add(i)) & self.mask].load(Ordering::Relaxed));
        }
        if n > 0 {
            self.read.store(r.wrapping_add(n), Ordering::Release);
        }
        n
    }

    /// Discard the oldest buffered samples from the consumer side until at most
    /// `keep` samples remain. Returns how many samples were discarded.
    pub fn trim_oldest_to(&self, keep: usize) -> usize {
        let r = self.read.load(Ordering::Relaxed);
        let w = self.write.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r);
        if avail <= keep {
            return 0;
        }
        let drop_n = avail - keep;
        self.read.store(r.wrapping_add(drop_n), Ordering::Release);
        drop_n
    }

    /// Block the consumer thread until at least `min_samples` are available or
    /// `timeout` elapses. Returns `true` if `min_samples` are ready.
    ///
    /// Intended for the encoder thread; never call this from a real-time audio
    /// callback.
    pub fn wait_for(&self, min_samples: usize, timeout: Duration) -> bool {
        if self.len() >= min_samples {
            return true;
        }
        let deadline = Instant::now() + timeout;
        self.waiting.store(true, Ordering::Release);
        let mut guard = self.wake_lock.lock().unwrap();
        let ready = loop {
            if self.len() >= min_samples {
                break true;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break false;
            };
            // Cap each wait step to 10 ms in case a non-blocking `try_lock`
            // notification happened right as we were entering `wait_timeout`.
            let step = remaining.min(Duration::from_millis(10));
            let (next_guard, _) = self.wake_cvar.wait_timeout(guard, step).unwrap();
            guard = next_guard;
        };
        self.waiting.store(false, Ordering::Relaxed);
        ready
    }

    /// Wake a sleeping consumer, without ever blocking the audio producer.
    #[inline]
    fn notify_waiter(&self) {
        if self.waiting.load(Ordering::Acquire) {
            if let Ok(_guard) = self.wake_lock.try_lock() {
                self.wake_cvar.notify_one();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downmixing_averages_the_channels() {
        let mut out = Vec::new();
        // Stereo: two frames, each averaging to 0.5 and -0.5.
        downmix_f32(&[0.0, 1.0, -1.0, 0.0], 2, &mut out);
        assert_eq!(out, vec![0.5, -0.5]);

        // Mono passes through untouched.
        downmix_f32(&[0.25, -0.75], 1, &mut out);
        assert_eq!(out, vec![0.25, -0.75]);
    }

    #[test]
    fn downmixing_can_extract_a_single_channel() {
        let mut out = Vec::new();
        // Mic on ch 0, silent ch 1 — extracting ch 0 preserves full amplitude.
        downmix_f32_channel(&[0.8, 0.0, -0.6, 0.0], 2, Some(0), &mut out);
        assert_eq!(out, vec![0.8, -0.6]);
    }

    #[test]
    fn downmixing_i16_scales_to_unit_range() {
        let mut out = Vec::new();
        downmix_i16(&[32767, 32767], 2, &mut out);
        assert_eq!(out.len(), 1);
        assert!((out[0] - 1.0).abs() < 1e-3, "got {}", out[0]);

        downmix_i16(&[-32768], 1, &mut out);
        assert_eq!(out, vec![-1.0]);
    }

    #[test]
    fn downmixing_i32_and_u16_scale_to_unit_range() {
        let mut out = Vec::new();
        downmix_i32_channel(&[i32::MAX, i32::MIN], 1, None, &mut out);
        assert!((out[0] - 1.0).abs() < 1e-5);
        assert!((out[1] + 1.0).abs() < 1e-5);

        downmix_u16_channel(&[32768, 65535, 0], 1, None, &mut out);
        assert!(out[0].abs() < 1e-5);
        assert!((out[1] - 1.0).abs() < 1e-3);
        assert!((out[2] + 1.0).abs() < 1e-5);
    }

    #[test]
    fn downmixing_matches_pushing_interleaved() {
        let stereo = [0.1, 0.3, -0.4, 0.2, 0.5, -0.1];
        let mut expected = Vec::new();
        downmix_f32(&stereo, 2, &mut expected);

        let buffer = AudioBuffer::new(64);
        buffer.push_interleaved_f32(&stereo, 2);
        let mut popped = vec![0.0; expected.len()];
        assert_eq!(buffer.pop_into(&mut popped), expected.len());
        for (a, b) in popped.iter().zip(expected.iter()) {
            assert!((a - b).abs() < 1e-6, "{a} vs {b}");
        }
    }

    #[test]
    fn a_ragged_final_frame_is_dropped_rather_than_skewing_the_mix() {
        let mut out = Vec::new();
        downmix_f32(&[1.0, 1.0, 1.0, 1.0, 1.0], 2, &mut out);
        assert_eq!(out, vec![1.0, 1.0]);
    }

    #[test]
    fn ring_buffer_wraps_bounds_overflow_and_trims() {
        let buffer = AudioBuffer::new(5);
        assert_eq!(buffer.push_mono(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]), 1);
        assert_eq!(buffer.len(), 5);

        let mut out = [0.0; 3];
        assert_eq!(buffer.pop_into(&mut out), 3);
        assert_eq!(out, [1.0, 2.0, 3.0]);

        // Wrap around the power-of-two boundary.
        assert_eq!(buffer.push_mono(&[6.0, 7.0, 8.0]), 0);
        assert_eq!(buffer.len(), 5);
        assert_eq!(buffer.trim_oldest_to(2), 3);
        let mut tail = [0.0; 2];
        assert_eq!(buffer.pop_into(&mut tail), 2);
        assert_eq!(tail, [7.0, 8.0]);
    }

    #[test]
    fn wait_for_wakes_promptly_when_producer_pushes() {
        let buf = std::sync::Arc::new(AudioBuffer::new(1024));
        let producer = buf.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            producer.push_mono(&[0.5; 16]);
        });
        assert!(buf.wait_for(16, Duration::from_secs(1)));
        handle.join().unwrap();
    }
}
