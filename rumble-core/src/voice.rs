//! Noise suppression and voice-activity gating for the capture path.
//!
//! Each frame is run through RNNoise ([`nnnoiseless`], a pure-Rust port) which
//! removes non-speech noise (keyboard, fans, hum) and reports a voice
//! probability. That probability drives a gate with hangover so that only
//! speech is transmitted — silence and typing-only moments send nothing.
//!
//! [`TalkburstGate`] then turns that per-frame decision into *talk spurts*, so
//! the final frame of each can be flagged on the wire. Whatever closes the gate —
//! the voice detector, or a push-to-talk key — the receiving side gets one
//! unambiguous marker for "they stopped talking".

use nnnoiseless::DenoiseState;

use crate::session::FLAG_END_OF_TALKBURST;

/// RNNoise processes exactly this many samples (10 ms @ 48 kHz) per call.
const SUB_FRAME: usize = DenoiseState::FRAME_SIZE; // 480
/// RNNoise works on `f32`s scaled to the 16-bit integer range.
const I16_SCALE: f32 = 32768.0;
/// First-order high-pass coefficient for ~80 Hz cutoff at 48 kHz:
/// `rc / (rc + dt)` where `rc = 1 / (2 * pi * 80)` and `dt = 1 / 48000`.
const HPF_ALPHA: f32 = 0.9896;

/// Compute the normalized RMS level (`0.0..=1.0`) of a mono PCM frame, useful
/// for driving a microphone VU meter.
pub fn rms_level(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = frame.iter().map(|&s| s * s).sum();
    (sum_sq / frame.len() as f32).sqrt().clamp(0.0, 1.0)
}

pub struct VoiceProcessor {
    /// `None` when denoising is disabled (then everything is passed through).
    denoiser: Option<Box<DenoiseState<'static>>>,
    /// Voice probability needed to open the gate. `<= 0` disables the gate.
    threshold: f32,
    /// Frames to keep transmitting after voice drops (avoids clipping endings).
    hangover_frames: u32,
    hangover_left: u32,
    /// Optional input gain multiplier (default `1.0`).
    input_gain: f32,
    /// First-order 80 Hz high-pass filter state to remove DC offset and desk rumble.
    hpf_prev_in: f32,
    hpf_prev_out: f32,
    /// Last processed frame's RMS level (`0.0..=1.0`), for UI level meters.
    last_level: f32,
    scratch_in: [f32; SUB_FRAME],
    scratch_out: [f32; SUB_FRAME],
}

impl VoiceProcessor {
    pub fn new(denoise: bool, threshold: f32, hangover_frames: u32) -> Self {
        Self {
            denoiser: denoise.then(DenoiseState::new),
            threshold,
            hangover_frames,
            hangover_left: 0,
            input_gain: 1.0,
            hpf_prev_in: 0.0,
            hpf_prev_out: 0.0,
            last_level: 0.0,
            scratch_in: [0.0; SUB_FRAME],
            scratch_out: [0.0; SUB_FRAME],
        }
    }

    /// Update the input gain multiplier (`0.0..=4.0`, clamped).
    pub fn set_input_gain(&mut self, gain: f32) {
        self.input_gain = gain.clamp(0.0, 4.0);
    }

    /// Update the VAD gate threshold (`0.0..=1.0`, `<= 0.0` disables gating).
    pub fn set_threshold(&mut self, threshold: f32) {
        self.threshold = threshold.clamp(0.0, 1.0);
    }

    /// Last processed frame's RMS level (`0.0..=1.0`) for driving a VU meter.
    pub fn last_level(&self) -> f32 {
        self.last_level
    }

    /// Denoise `frame` in place (if enabled) and decide whether to transmit it.
    /// Returns `true` if the frame should be sent. `frame.len()` must be a
    /// multiple of [`SUB_FRAME`] (guaranteed for all supported Opus frame sizes
    /// at 48 kHz).
    pub fn process(&mut self, frame: &mut [f32]) -> bool {
        if (self.input_gain - 1.0).abs() > f32::EPSILON {
            for s in frame.iter_mut() {
                *s = (*s * self.input_gain).clamp(-1.0, 1.0);
            }
        }

        let Some(denoiser) = self.denoiser.as_mut() else {
            self.last_level = rms_level(frame);
            // No denoiser → no voice probability → pass everything through.
            return true;
        };

        // Strip DC offset and sub-80 Hz rumble before RNNoise/Opus.
        for s in frame.iter_mut() {
            let x = *s;
            let y = HPF_ALPHA * (self.hpf_prev_out + x - self.hpf_prev_in);
            self.hpf_prev_in = x;
            self.hpf_prev_out = y;
            *s = y.clamp(-1.0, 1.0);
        }

        let mut voice_prob = 0.0f32;
        for chunk in frame.chunks_mut(SUB_FRAME) {
            let n = chunk.len();
            for i in 0..n {
                self.scratch_in[i] = chunk[i] * I16_SCALE;
            }
            for slot in self.scratch_in[n..].iter_mut() {
                *slot = 0.0;
            }
            let vad = denoiser.process_frame(&mut self.scratch_out, &self.scratch_in);
            voice_prob = voice_prob.max(vad);
            for i in 0..n {
                chunk[i] = self.scratch_out[i] / I16_SCALE;
            }
        }

        self.last_level = rms_level(frame);

        if self.threshold <= 0.0 {
            true
        } else if voice_prob >= self.threshold {
            self.hangover_left = self.hangover_frames;
            true
        } else if self.hangover_left > 0 {
            self.hangover_left -= 1;
            true
        } else {
            false
        }
    }
}

/// What to do with the current frame, once the gate has been consulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Talkburst {
    /// The microphone is closed and already was: send nothing at all.
    Silent,
    /// Send this frame; the talk spurt continues.
    Send,
    /// Send this frame flagged as the last of the spurt.
    Final,
}

impl Talkburst {
    /// Whether this frame goes on the wire.
    pub fn should_send(self) -> bool {
        !matches!(self, Talkburst::Silent)
    }

    /// The datagram flags to send this frame with.
    pub fn flags(self) -> u8 {
        match self {
            Talkburst::Final => FLAG_END_OF_TALKBURST,
            _ => 0,
        }
    }
}

/// Groups consecutive transmitted frames into talk spurts so the last one can be
/// marked.
///
/// Feed it the gate's verdict for each captured frame. When the gate closes, the
/// frame that closed it is still transmitted — flagged as
/// [`Talkburst::Final`] — because there is no way to go back and mark the frame
/// already sent. One extra frame of (denoised, near-silent) audio is a cheap
/// price for an unambiguous terminator, and it fades the spurt out rather than
/// cutting it dead.
#[derive(Debug, Default)]
pub struct TalkburstGate {
    open: bool,
}

impl TalkburstGate {
    pub fn new() -> Self {
        Self { open: false }
    }

    /// Advance by one frame. `transmit` is whether the gate is open for it —
    /// from [`VoiceProcessor::process`], a mute toggle, or both.
    pub fn step(&mut self, transmit: bool) -> Talkburst {
        match (self.open, transmit) {
            (_, true) => {
                self.open = true;
                Talkburst::Send
            }
            (true, false) => {
                self.open = false;
                Talkburst::Final
            }
            (false, false) => Talkburst::Silent,
        }
    }

    /// Whether a talk spurt is currently open. Drives a local talking indicator,
    /// since a participant never receives their own audio back.
    pub fn is_open(&self) -> bool {
        self.open
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collect the verdicts for a run of gate decisions.
    fn spurts(decisions: &[bool]) -> Vec<Talkburst> {
        let mut gate = TalkburstGate::new();
        decisions.iter().map(|&open| gate.step(open)).collect()
    }

    #[test]
    fn silence_sends_nothing() {
        assert_eq!(
            spurts(&[false, false, false]),
            vec![Talkburst::Silent; 3],
            "a closed gate that never opened has no spurt to terminate"
        );
    }

    #[test]
    fn a_spurt_is_terminated_exactly_once() {
        assert_eq!(
            spurts(&[false, true, true, false, false, false]),
            vec![
                Talkburst::Silent,
                Talkburst::Send,
                Talkburst::Send,
                Talkburst::Final,
                Talkburst::Silent,
                Talkburst::Silent,
            ]
        );
    }

    #[test]
    fn each_spurt_gets_its_own_terminator() {
        let verdicts = spurts(&[true, false, true, false]);
        assert_eq!(
            verdicts,
            vec![
                Talkburst::Send,
                Talkburst::Final,
                Talkburst::Send,
                Talkburst::Final,
            ]
        );
        let terminators = verdicts.iter().filter(|v| **v == Talkburst::Final).count();
        assert_eq!(terminators, 2);
    }

    #[test]
    fn a_single_frame_spurt_still_terminates() {
        // One frame open, then closed: the receiver must still be told it ended.
        assert_eq!(
            spurts(&[true, false]),
            vec![Talkburst::Send, Talkburst::Final]
        );
    }

    #[test]
    fn only_the_final_frame_carries_the_flag() {
        assert_eq!(Talkburst::Silent.flags(), 0);
        assert_eq!(Talkburst::Send.flags(), 0);
        assert_eq!(Talkburst::Final.flags(), FLAG_END_OF_TALKBURST);

        assert!(!Talkburst::Silent.should_send());
        assert!(Talkburst::Send.should_send());
        assert!(
            Talkburst::Final.should_send(),
            "the terminating frame is still transmitted"
        );
    }

    #[test]
    fn openness_tracks_the_spurt_for_a_local_indicator() {
        let mut gate = TalkburstGate::new();
        assert!(!gate.is_open());
        gate.step(true);
        assert!(gate.is_open());
        gate.step(true);
        assert!(gate.is_open());
        gate.step(false);
        assert!(
            !gate.is_open(),
            "closed as soon as the terminator is emitted"
        );
    }

    #[test]
    fn rms_level_and_dc_highpass_behave_as_expected() {
        assert_eq!(rms_level(&[]), 0.0);
        assert_eq!(rms_level(&[0.0; 10]), 0.0);
        assert!((rms_level(&[0.5; 10]) - 0.5).abs() < 1e-6);

        let mut vp = VoiceProcessor::new(false, 0.0, 0);
        vp.set_input_gain(2.0);
        let mut frame = vec![0.25; 960];
        assert!(vp.process(&mut frame));
        assert!((vp.last_level() - 0.5).abs() < 1e-5);
    }
}
