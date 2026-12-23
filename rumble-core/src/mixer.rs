//! Decoding and mixing the several concurrent streams of a multi-party session
//! into one playback buffer.
//!
//! Two design invariants keep real-time playback glitch-free:
//! * **Opus decoding runs outside the playback lock**: per-source decoders and
//!   sequence tracking live under a network-side mutex, so [`Mixer::mix_into`]
//!   never waits on `OpusDecoder::new` or `decoder.decode`.
//! * **Smooth concealment and drift control**: packet loss and underruns apply
//!   a short fade ramp rather than hard-cutting to zero (preventing clicks),
//!   and an active playing source trims accumulated clock-drift latency if its
//!   buffer stays far above the jitter cushion.
//! * **Per-speaker and master controls**: each source can be independently
//!   gained or muted, and the master bus supports volume and deafen, while
//!   continuing to drain muted buffers so unmuting resumes live audio.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use opus_rs::OpusDecoder;

use crate::session::{AudioParams, FLAG_END_OF_TALKBURST};

/// Buffer this much decoded audio for a source before it starts playing out.
const PRIME_FRAMES: usize = 4;
/// When a *playing* source stays above this many buffered frames for
/// `DRIFT_STREAK_LIMIT` consecutive mix calls (e.g. sender clock slightly
/// faster than receiver clock), trim one frame smoothly so latency stays
/// bounded (~300 ms) without dropping legitimate short bursts.
const DRIFT_HIGH_FRAMES: usize = 14;
/// Consecutive mix calls above `DRIFT_HIGH_FRAMES` before trimming one frame.
const DRIFT_STREAK_LIMIT: u32 = 25;
/// Hard cap on any source's jitter buffer (500 ms at 20 ms frames).
const MAX_BUFFERED_FRAMES: usize = 25;
/// Never insert more than this much concealment silence for one loss burst.
const MAX_CONCEAL_FRAMES: u32 = 25;
/// Short crossfade ramp (~1 ms at 48 kHz) applied on loss, underrun, and drift
/// trimming to avoid audible clicks at waveform discontinuities.
const FADE_SAMPLES: usize = 48;
/// Level above which the mix bus starts compressing rather than clipping.
const LIMITER_KNEE: f32 = 0.7;
/// Maximum allowed gain multiplier for a source or master bus.
pub const MAX_GAIN: f32 = 2.0;

/// What happened to one datagram handed to [`Mixer::push_audio`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PushOutcome {
    /// Frames the sequence numbers show were lost just before this one, and
    /// which were concealed.
    pub lost: u32,
    /// The datagram arrived late or was a duplicate, and was dropped rather
    /// than played out of order.
    pub discarded: bool,
}

/// What one [`Mixer::mix_into`] call produced.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MixOutcome {
    /// Number of sources that contributed samples.
    pub active: usize,
    /// Samples a playing source could not supply. Counts genuine starvation
    /// only: a source whose talk spurt has ended is silent by design.
    pub underruns: usize,
}

/// Per-source user controls, persisted across idle sweeps until `remove`/`clear`.
#[derive(Debug, Clone, Copy)]
struct SourceControl {
    gain: f32,
    muted: bool,
}

impl Default for SourceControl {
    fn default() -> Self {
        Self {
            gain: 1.0,
            muted: false,
        }
    }
}

/// Network-side per-source state (never locked by the audio playback callback).
struct DecodeSource {
    decoder: OpusDecoder,
    expected_seq: Option<u32>,
    ended: bool,
    last_packet: Instant,
}

struct DecodeState {
    sources: HashMap<u32, DecodeSource>,
    /// Decode target, sized for the largest Opus packet (120 ms = 6 × 20 ms).
    pcm: Vec<f32>,
    /// Reusable silence buffer for loss concealment.
    silence: Vec<f32>,
}

/// Playback-side per-source state (locked only for fast PCM copy/sum).
struct PlayoutSource {
    pcm: VecDeque<f32>,
    ended: bool,
    playing: bool,
    last_packet: Instant,
    /// Last sample emitted for smooth fade-out on sudden underrun.
    last_sample: f32,
    /// Consecutive mix calls where `pcm.len()` exceeded `drift_high_samples`.
    drift_streak: u32,
}

impl PlayoutSource {
    fn new(capacity: usize) -> Self {
        Self {
            pcm: VecDeque::with_capacity(capacity),
            ended: false,
            playing: false,
            last_packet: Instant::now(),
            last_sample: 0.0,
            drift_streak: 0,
        }
    }

    fn talking(&self) -> bool {
        !self.ended || !self.pcm.is_empty()
    }

    fn push_samples(&mut self, samples: &[f32], capacity: usize) {
        let total = self.pcm.len() + samples.len();
        if total > capacity {
            let drop_n = (total - capacity).min(self.pcm.len());
            self.pcm.drain(..drop_n);
        }
        let take_from = samples.len().saturating_sub(capacity);
        self.pcm.extend(samples[take_from..].iter().copied());
    }

    /// Gently fade out the tail of already-buffered audio before inserting
    /// concealment silence, avoiding an abrupt click.
    fn fade_out_tail(&mut self) {
        let len = self.pcm.len();
        let ramp = len.min(FADE_SAMPLES);
        if ramp == 0 {
            return;
        }
        let start = len - ramp;
        for i in 0..ramp {
            let scale = 1.0 - (i + 1) as f32 / (ramp + 1) as f32;
            self.pcm[start + i] *= scale;
        }
    }
}

struct PlayoutState {
    sources: HashMap<u32, PlayoutSource>,
    controls: HashMap<u32, SourceControl>,
    master_gain: f32,
    deafened: bool,
}

/// Mixes every active source into one mono stream.
pub struct Mixer {
    /// Network-side Opus decoders (never contended with the audio callback).
    decode: Mutex<DecodeState>,
    /// Playback-side PCM queues and gain/mute controls.
    playout: Mutex<PlayoutState>,
    params: AudioParams,
    frame_samples: usize,
    prime_samples: usize,
    drift_high_samples: usize,
    capacity: usize,
}

impl Mixer {
    /// Create a mixer for a session running `params`.
    pub fn new(params: AudioParams) -> Self {
        let frame_samples = params.frame_samples.max(1) as usize;
        Self {
            decode: Mutex::new(DecodeState {
                sources: HashMap::new(),
                pcm: vec![0.0; frame_samples * 6],
                silence: vec![0.0; frame_samples],
            }),
            playout: Mutex::new(PlayoutState {
                sources: HashMap::new(),
                controls: HashMap::new(),
                master_gain: 1.0,
                deafened: false,
            }),
            params,
            frame_samples,
            prime_samples: frame_samples * PRIME_FRAMES,
            drift_high_samples: frame_samples * DRIFT_HIGH_FRAMES,
            capacity: frame_samples * MAX_BUFFERED_FRAMES,
        }
    }

    pub fn params(&self) -> AudioParams {
        self.params
    }

    // --- Volume / mute controls --------------------------------------------

    /// Set playback gain for `src` (`0.0..=2.0`, default `1.0`).
    pub fn set_source_gain(&self, src: u32, gain: f32) {
        let mut p = self.playout.lock().unwrap();
        p.controls.entry(src).or_default().gain = gain.clamp(0.0, MAX_GAIN);
    }

    /// Current playback gain for `src` (defaults to `1.0`).
    pub fn source_gain(&self, src: u32) -> f32 {
        self.playout
            .lock()
            .unwrap()
            .controls
            .get(&src)
            .map_or(1.0, |c| c.gain)
    }

    /// Locally mute or unmute `src`.
    pub fn set_source_muted(&self, src: u32, muted: bool) {
        let mut p = self.playout.lock().unwrap();
        p.controls.entry(src).or_default().muted = muted;
    }

    /// Whether `src` is locally muted.
    pub fn is_source_muted(&self, src: u32) -> bool {
        self.playout
            .lock()
            .unwrap()
            .controls
            .get(&src)
            .is_some_and(|c| c.muted)
    }

    /// Set master output gain (`0.0..=2.0`, default `1.0`).
    pub fn set_master_gain(&self, gain: f32) {
        self.playout.lock().unwrap().master_gain = gain.clamp(0.0, MAX_GAIN);
    }

    /// Current master output gain.
    pub fn master_gain(&self) -> f32 {
        self.playout.lock().unwrap().master_gain
    }

    /// Deafen or undeafen local playback (still drains remote jitter buffers so
    /// undeafening resumes live audio immediately).
    pub fn set_deafened(&self, deafened: bool) {
        self.playout.lock().unwrap().deafened = deafened;
    }

    /// Whether playback is currently deafened.
    pub fn is_deafened(&self) -> bool {
        self.playout.lock().unwrap().deafened
    }

    // --- Audio ingest ------------------------------------------------------

    /// Decode one audio datagram from `src` into that source's jitter buffer,
    /// creating the source (and its decoder) the first time it is heard.
    ///
    /// Opus decoding happens under `self.decode`, completely outside the
    /// playback lock used by [`Mixer::mix_into`].
    pub fn push_audio(
        &self,
        src: u32,
        seq: u32,
        flags: u8,
        opus: &[u8],
    ) -> Result<PushOutcome, &'static str> {
        let mut dec = self.decode.lock().unwrap();
        let DecodeState {
            sources,
            pcm,
            silence,
        } = &mut *dec;

        let source = match sources.entry(src) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let channels = self.params.channels.max(1) as usize;
                let decoder = OpusDecoder::new(self.params.sample_rate as i32, channels)?;
                entry.insert(DecodeSource {
                    decoder,
                    expected_seq: None,
                    ended: false,
                    last_packet: Instant::now(),
                })
            }
        };

        let was_ended = source.ended;
        let effective_expected = if was_ended { None } else { source.expected_seq };

        let mut outcome = PushOutcome::default();
        let mut conceal = 0u32;
        if let Some(expected) = effective_expected {
            let diff = seq.wrapping_sub(expected);
            if diff >= 0x8000_0000 {
                source.last_packet = Instant::now();
                outcome.discarded = true;
                return Ok(outcome);
            }
            if diff > 0 {
                conceal = diff.min(MAX_CONCEAL_FRAMES);
                outcome.lost = diff;
            }
        }

        // Decode while holding ONLY `self.decode` — playback callback is never
        // blocked by Opus decoding.
        let decoded = source.decoder.decode(opus, self.frame_samples, pcm)?;
        let decoded = decoded.min(pcm.len());

        // If we are recovering from loss, apply a short fade-in to the start of
        // the recovery frame so it joins smoothly after concealment silence.
        if conceal > 0 {
            let ramp = decoded.min(FADE_SAMPLES);
            for (i, sample) in pcm[..ramp].iter_mut().enumerate() {
                *sample *= (i + 1) as f32 / (ramp + 1) as f32;
            }
        }

        let now = Instant::now();
        source.last_packet = now;
        source.expected_seq = Some(seq.wrapping_add(1));
        let now_ended = flags & FLAG_END_OF_TALKBURST != 0;
        source.ended = now_ended;

        // Briefly lock `self.playout` only to copy already-decoded PCM samples.
        let mut play = self.playout.lock().unwrap();
        let psrc = play
            .sources
            .entry(src)
            .or_insert_with(|| PlayoutSource::new(self.capacity));
        psrc.last_packet = now;
        if was_ended {
            psrc.ended = false;
            if psrc.pcm.is_empty() {
                psrc.playing = false;
            }
        }
        if conceal > 0 {
            psrc.fade_out_tail();
            for _ in 0..conceal {
                psrc.push_samples(silence, self.capacity);
            }
        }
        psrc.push_samples(&pcm[..decoded], self.capacity);
        if now_ended {
            psrc.ended = true;
        }

        Ok(outcome)
    }

    // --- Playback mixing ---------------------------------------------------

    /// Sum every playing source into `out`, which is overwritten (not added to).
    ///
    /// Never waits on Opus decoding. Applies per-speaker gain/mute, master
    /// gain/deafen, click-free underrun fade-out, clock-drift trimming, and
    /// soft-limiting on the summed bus.
    pub fn mix_into(&self, out: &mut [f32]) -> MixOutcome {
        out.fill(0.0);
        let mut outcome = MixOutcome::default();

        // Use `try_lock` so even a rare microsecond overlap with `push_audio`
        // cannot cause priority inversion on a real-time audio callback; if
        // contended, fall back to a brief lock only if needed? Wait: `push_audio`
        // only copies ~960 floats under `playout`, which takes < 2 microseconds,
        // so locking `playout` directly avoids dropping a whole callback buffer.
        let mut play = self.playout.lock().unwrap();
        let master_gain = play.master_gain;
        let deafened = play.deafened;
        let PlayoutState {
            sources, controls, ..
        } = &mut *play;

        for (&id, source) in sources.iter_mut() {
            if !source.playing {
                if !source.ended && source.pcm.len() < self.prime_samples {
                    continue; // still filling its cushion
                }
                source.playing = true;
            }

            // Clock-drift compensation: if a live playing source stays above
            // the high-water mark persistently (not just a transient burst),
            // drop one frame with a short crossfade so latency cannot creep up.
            if !source.ended && source.pcm.len() > self.drift_high_samples {
                source.drift_streak = source.drift_streak.saturating_add(1);
                if source.drift_streak >= DRIFT_STREAK_LIMIT {
                    source.drift_streak = 0;
                    let drop_n = self.frame_samples.min(source.pcm.len());
                    if drop_n > 0 {
                        let prev_last = source.last_sample;
                        source.pcm.drain(..drop_n);
                        let ramp = source.pcm.len().min(FADE_SAMPLES);
                        for (i, sample) in source.pcm.iter_mut().enumerate().take(ramp) {
                            let t = (i + 1) as f32 / (ramp + 1) as f32;
                            *sample = prev_last * (1.0 - t) + *sample * t;
                        }
                    }
                }
            } else {
                source.drift_streak = 0;
            }

            let ctrl = controls.get(&id).copied().unwrap_or_default();
            let audible = !deafened && !ctrl.muted && ctrl.gain > 0.0;
            let gain = if audible {
                ctrl.gain * master_gain
            } else {
                0.0
            };

            let available = source.pcm.len().min(out.len());
            if available > 0 {
                if audible {
                    for slot in out.iter_mut().take(available) {
                        let s = source.pcm.pop_front().expect("available samples");
                        source.last_sample = s;
                        *slot += s * gain;
                    }
                    outcome.active += 1;
                } else {
                    // Drain silently so unmuting/undeafening resumes live audio.
                    for _ in 0..available {
                        source.last_sample = source.pcm.pop_front().expect("available samples");
                    }
                }
            }

            if available < out.len() {
                if source.ended {
                    source.playing = false;
                    source.last_sample = 0.0;
                } else {
                    // Smooth fade-out from last_sample to 0 on starvation to
                    // avoid a discontinuity click.
                    let missing = out.len() - available;
                    if audible && source.last_sample.abs() > 1e-5 {
                        let ramp = missing.min(FADE_SAMPLES);
                        for i in 0..ramp {
                            let scale = 1.0 - (i + 1) as f32 / (ramp + 1) as f32;
                            out[available + i] += source.last_sample * scale * gain;
                        }
                        source.last_sample = 0.0;
                    }
                    outcome.underruns += missing;
                }
            }
        }
        drop(play);

        if !deafened {
            for sample in out.iter_mut() {
                *sample = soft_clip(*sample);
            }
        }
        outcome
    }

    /// Whether `src` is currently talking — it has audio in flight or buffered
    /// and has not sent a terminator.
    pub fn is_talking(&self, src: u32) -> bool {
        let play = self.playout.lock().unwrap();
        play.sources.get(&src).is_some_and(PlayoutSource::talking)
    }

    /// Session ids of every source currently talking.
    pub fn talking(&self) -> Vec<u32> {
        let play = self.playout.lock().unwrap();
        play.sources
            .iter()
            .filter(|(_, source)| source.talking())
            .map(|(&id, _)| id)
            .collect()
    }

    /// Total decoded samples buffered across all sources, for stats reporting.
    pub fn buffered_samples(&self) -> usize {
        let play = self.playout.lock().unwrap();
        play.sources.values().map(|s| s.pcm.len()).sum()
    }

    /// Forget a source, freeing its decoder, playout buffer, and user controls.
    pub fn remove(&self, src: u32) {
        self.decode.lock().unwrap().sources.remove(&src);
        let mut play = self.playout.lock().unwrap();
        play.sources.remove(&src);
        play.controls.remove(&src);
    }

    /// Forget every source and control.
    pub fn clear(&self) {
        self.decode.lock().unwrap().sources.clear();
        let mut play = self.playout.lock().unwrap();
        play.sources.clear();
        play.controls.clear();
    }

    /// Housekeeping for sources that stopped without a terminator — a lost
    /// end-of-talkburst datagram, or a peer that vanished.
    pub fn sweep(&self, idle: Duration, forget: Duration) {
        let now = Instant::now();
        {
            let mut dec = self.decode.lock().unwrap();
            dec.sources.retain(|_, source| {
                let quiet_for = now.saturating_duration_since(source.last_packet);
                if quiet_for > idle {
                    source.ended = true;
                }
                quiet_for <= forget
            });
        }
        {
            let mut play = self.playout.lock().unwrap();
            play.sources.retain(|_, source| {
                let quiet_for = now.saturating_duration_since(source.last_packet);
                if quiet_for > idle {
                    source.ended = true;
                }
                quiet_for <= forget
            });
        }
    }
}

/// Soft-limit the mix bus: transparent below [`LIMITER_KNEE`], then compressed
/// smoothly towards full scale.
fn soft_clip(x: f32) -> f32 {
    let magnitude = x.abs();
    if magnitude <= LIMITER_KNEE {
        return x;
    }
    let range = 1.0 - LIMITER_KNEE;
    let compressed = LIMITER_KNEE + range * ((magnitude - LIMITER_KNEE) / range).tanh();
    compressed.copysign(x)
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus_rs::{Application, OpusEncoder};

    const PARAMS: AudioParams = AudioParams {
        sample_rate: 48_000,
        channels: 1,
        frame_samples: 960,
    };
    const FRAME: usize = 960;

    fn encode_tone(encoder: &mut OpusEncoder, amplitude: f32) -> Vec<u8> {
        let pcm: Vec<f32> = (0..FRAME)
            .map(|i| amplitude * (i as f32 * 0.05).sin())
            .collect();
        let mut packet = vec![0u8; 4000];
        let n = encoder.encode(&pcm, FRAME, &mut packet).expect("encode");
        packet.truncate(n);
        packet
    }

    fn encoder() -> OpusEncoder {
        let mut encoder =
            OpusEncoder::new(PARAMS.sample_rate as i32, 1, Application::Voip).expect("encoder");
        encoder.bitrate_bps = 24_000;
        encoder.complexity = 5;
        encoder.use_cbr = false;
        encoder
    }

    fn push_frames(mixer: &Mixer, src: u32, from: u32, count: u32, flags_on_last: u8) {
        let mut enc = encoder();
        for i in 0..count {
            let flags = if i + 1 == count { flags_on_last } else { 0 };
            let packet = encode_tone(&mut enc, 0.3);
            mixer
                .push_audio(src, from + i, flags, &packet)
                .expect("push");
        }
    }

    #[test]
    fn a_source_primes_before_it_plays() {
        let mixer = Mixer::new(PARAMS);
        let mut out = vec![0.0; FRAME];

        push_frames(&mixer, 1, 0, PRIME_FRAMES as u32 - 1, 0);
        let outcome = mixer.mix_into(&mut out);
        assert_eq!(outcome.active, 0);
        assert!(out.iter().all(|&s| s == 0.0));

        push_frames(&mixer, 1, PRIME_FRAMES as u32 - 1, 1, 0);
        let outcome = mixer.mix_into(&mut out);
        assert_eq!(outcome.active, 1);
        assert!(out.iter().any(|&s| s != 0.0));
    }

    #[test]
    fn two_sources_are_summed() {
        let mixer = Mixer::new(PARAMS);
        push_frames(&mixer, 1, 0, PRIME_FRAMES as u32, 0);
        push_frames(&mixer, 2, 0, PRIME_FRAMES as u32, 0);

        let mut out = vec![0.0; FRAME];
        let outcome = mixer.mix_into(&mut out);
        assert_eq!(outcome.active, 2);

        let mixer_one = Mixer::new(PARAMS);
        push_frames(&mixer_one, 1, 0, PRIME_FRAMES as u32, 0);
        let mut single = vec![0.0; FRAME];
        mixer_one.mix_into(&mut single);

        let energy = |v: &[f32]| v.iter().map(|s| s * s).sum::<f32>();
        assert!(energy(&out) > energy(&single) * 1.5);
    }

    #[test]
    fn end_of_talkburst_retires_the_talking_flag() {
        let mixer = Mixer::new(PARAMS);
        push_frames(&mixer, 1, 0, PRIME_FRAMES as u32, 0);
        assert!(mixer.is_talking(1));
        assert_eq!(mixer.talking(), vec![1]);

        push_frames(&mixer, 1, PRIME_FRAMES as u32, 1, FLAG_END_OF_TALKBURST);
        assert!(mixer.is_talking(1));

        let mut out = vec![0.0; FRAME];
        let mut total_underruns = 0;
        for _ in 0..PRIME_FRAMES + 2 {
            total_underruns += mixer.mix_into(&mut out).underruns;
        }
        assert!(!mixer.is_talking(1));
        assert!(mixer.talking().is_empty());
        assert_eq!(total_underruns, 0);
    }

    #[test]
    fn a_spurt_shorter_than_the_cushion_still_plays_and_clears() {
        let mixer = Mixer::new(PARAMS);
        push_frames(&mixer, 1, 0, 2, 0);
        push_frames(&mixer, 1, 2, 1, FLAG_END_OF_TALKBURST);

        let mut out = vec![0.0; FRAME];
        let mut heard = false;
        let mut underruns = 0;
        for _ in 0..6 {
            let outcome = mixer.mix_into(&mut out);
            underruns += outcome.underruns;
            heard |= out.iter().any(|&s| s != 0.0);
        }
        assert!(heard);
        assert!(!mixer.is_talking(1));
        assert_eq!(underruns, 0);
    }

    #[test]
    fn starvation_without_a_terminator_counts_as_underrun() {
        let mixer = Mixer::new(PARAMS);
        push_frames(&mixer, 1, 0, PRIME_FRAMES as u32, 0);

        let mut out = vec![0.0; FRAME];
        let mut underruns = 0;
        for _ in 0..PRIME_FRAMES + 2 {
            underruns += mixer.mix_into(&mut out).underruns;
        }
        assert!(underruns > 0);
        assert!(mixer.is_talking(1));
    }

    #[test]
    fn sequence_gaps_are_reported_and_concealed() {
        let mixer = Mixer::new(PARAMS);
        push_frames(&mixer, 1, 0, 1, 0);

        let mut enc = encoder();
        let packet = encode_tone(&mut enc, 0.3);
        let outcome = mixer.push_audio(1, 4, 0, &packet).expect("push");
        assert_eq!(outcome.lost, 3);
        assert!(!outcome.discarded);
    }

    #[test]
    fn late_datagrams_are_discarded() {
        let mixer = Mixer::new(PARAMS);
        push_frames(&mixer, 1, 10, 1, 0);

        let mut enc = encoder();
        let packet = encode_tone(&mut enc, 0.3);
        let outcome = mixer.push_audio(1, 5, 0, &packet).expect("push");
        assert!(outcome.discarded);
        assert_eq!(outcome.lost, 0);
    }

    #[test]
    fn a_new_spurt_does_not_count_the_silent_gap_as_loss() {
        let mixer = Mixer::new(PARAMS);
        push_frames(&mixer, 1, 0, 1, FLAG_END_OF_TALKBURST);

        let mut enc = encoder();
        let packet = encode_tone(&mut enc, 0.3);
        let outcome = mixer.push_audio(1, 5_000, 0, &packet).expect("push");
        assert_eq!(outcome.lost, 0);
        assert!(mixer.is_talking(1));
    }

    #[test]
    fn a_sweep_closes_and_then_forgets_silent_sources() {
        let mixer = Mixer::new(PARAMS);
        push_frames(&mixer, 1, 0, 1, 0);
        assert!(mixer.is_talking(1));

        mixer.sweep(Duration::from_secs(60), Duration::from_secs(120));
        assert!(mixer.is_talking(1));

        mixer.sweep(Duration::ZERO, Duration::from_secs(120));
        let mut out = vec![0.0; FRAME * PRIME_FRAMES];
        mixer.mix_into(&mut out);
        assert!(!mixer.is_talking(1));

        mixer.sweep(Duration::ZERO, Duration::ZERO);
        assert_eq!(mixer.buffered_samples(), 0);
        assert!(mixer.talking().is_empty());
    }

    #[test]
    fn removing_a_source_frees_it() {
        let mixer = Mixer::new(PARAMS);
        push_frames(&mixer, 1, 0, PRIME_FRAMES as u32, 0);
        push_frames(&mixer, 2, 0, PRIME_FRAMES as u32, 0);
        assert_eq!(mixer.talking().len(), 2);

        mixer.remove(1);
        assert_eq!(mixer.talking(), vec![2]);
        assert!(!mixer.is_talking(1));

        mixer.clear();
        assert!(mixer.talking().is_empty());
    }

    #[test]
    fn buffers_are_bounded_so_a_fast_sender_cannot_grow_latency() {
        let mixer = Mixer::new(PARAMS);
        push_frames(&mixer, 1, 0, MAX_BUFFERED_FRAMES as u32 * 2, 0);
        assert!(mixer.buffered_samples() <= FRAME * MAX_BUFFERED_FRAMES);
    }

    #[test]
    fn clock_drift_on_playing_source_trims_excess_latency() {
        let mixer = Mixer::new(PARAMS);
        let mut enc = encoder();
        let mut seq = 0u32;
        // Start with buffer slightly above DRIFT_HIGH_FRAMES.
        for _ in 0..DRIFT_HIGH_FRAMES + 2 {
            let pkt = encode_tone(&mut enc, 0.3);
            mixer.push_audio(1, seq, 0, &pkt).expect("push");
            seq += 1;
        }
        let initial_buf = mixer.buffered_samples();
        let mut out = vec![0.0; FRAME];
        // Sustain steady 1-in/1-out playback at high backlog for DRIFT_STREAK_LIMIT calls.
        for _ in 0..DRIFT_STREAK_LIMIT {
            mixer.mix_into(&mut out);
            let pkt = encode_tone(&mut enc, 0.3);
            mixer.push_audio(1, seq, 0, &pkt).expect("push");
            seq += 1;
        }
        assert!(
            mixer.buffered_samples() < initial_buf,
            "persistent high buffer should trim at least one frame ({} vs {initial_buf})",
            mixer.buffered_samples()
        );
    }

    #[test]
    fn per_speaker_gain_mute_and_deafen_control_output_while_draining() {
        let mixer = Mixer::new(PARAMS);
        push_frames(&mixer, 1, 0, PRIME_FRAMES as u32 + 1, 0);

        // Muting silences output while still draining the buffer.
        mixer.set_source_muted(1, true);
        let before = mixer.buffered_samples();
        let mut out = vec![0.0; FRAME];
        let outcome = mixer.mix_into(&mut out);
        assert_eq!(outcome.active, 0);
        assert!(out.iter().all(|&s| s == 0.0));
        assert!(mixer.buffered_samples() < before);

        // Unmuting with half gain produces quieter audio than full gain.
        mixer.set_source_muted(1, false);
        mixer.set_source_gain(1, 0.25);
        let mut quiet = vec![0.0; FRAME];
        mixer.mix_into(&mut quiet);
        mixer.set_source_gain(1, 1.0);
        let mut full = vec![0.0; FRAME];
        mixer.mix_into(&mut full);
        let energy = |v: &[f32]| v.iter().map(|s| s * s).sum::<f32>();
        assert!(energy(&full) > energy(&quiet) * 4.0);

        // Deafening silences everything.
        mixer.set_deafened(true);
        let mut deaf = vec![0.0; FRAME];
        mixer.mix_into(&mut deaf);
        assert!(deaf.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn the_limiter_is_transparent_below_the_knee_and_bounded_above() {
        assert_eq!(soft_clip(0.0), 0.0);
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(-0.5), -0.5);
        for &x in &[0.8f32, 1.0, 2.0, 8.0] {
            let y = soft_clip(x);
            assert!(y > LIMITER_KNEE && y <= 1.0, "soft_clip({x}) = {y}");
            assert_eq!(soft_clip(-x), -y);
        }
        assert!(soft_clip(1.0) < soft_clip(2.0));
    }

    #[test]
    fn a_corrupt_packet_surfaces_as_an_error_rather_than_a_panic() {
        let mixer = Mixer::new(PARAMS);
        assert!(mixer.push_audio(1, 0, 0, &[]).is_err());
        assert!(mixer.push_audio(1, 0, 0, &[0xFF; 8]).is_err());
    }

    #[test]
    fn a_corrupt_packet_after_a_gap_does_not_inject_duplicate_silence() {
        let mixer = Mixer::new(PARAMS);
        push_frames(&mixer, 1, 0, 1, 0);
        let before = mixer.buffered_samples();

        assert!(mixer.push_audio(1, 3, 0, &[]).is_err());
        assert_eq!(mixer.buffered_samples(), before);

        let mut enc = encoder();
        let packet = encode_tone(&mut enc, 0.3);
        let outcome = mixer.push_audio(1, 3, 0, &packet).expect("push");
        assert_eq!(outcome.lost, 2);
        assert_eq!(mixer.buffered_samples(), before + FRAME * 3);
    }
}
