//! Sample-rate conversion at the audio-device boundary.
//!
//! The pipeline runs at one rate throughout — 48 kHz, which is what Opus works at
//! natively and the only rate RNNoise is trained for — but audio devices do not
//! all agree. AirPods capture and play at 24 kHz (or 8/16 kHz in HFP mode);
//! plenty of hardware runs at 44.1 kHz. Rather than push those rates into the
//! pipeline, they are converted here at the edge.
//!
//! Interpolation uses a **precomputed polyphase windowed-sinc table** whose
//! cutoff follows the lower of the two rates and whose tap count scales with
//! `1 / cutoff` so even steep downsampling ratios (like 48 kHz → 8 kHz) keep
//! full anti-aliasing stopband rejection — with zero `sin`/`cos` calls and
//! zero heap allocations in steady-state audio callbacks.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::buffer::{self, AudioBuffer};

/// Base half-width of the sinc kernel (in output-band zero-crossings).
const BASE_HALF_TAPS: usize = 8;
/// Cap half-width so extreme rate ratios remain fast on real-time callbacks.
const MAX_HALF_TAPS: usize = 48;
/// Number of fractional phase bins in the polyphase table (linearly
/// interpolated between adjacent phases for > -100 dB SNR).
const PHASE_STEPS: usize = 256;

/// Streaming sample-rate converter for one mono channel.
pub struct Resampler {
    /// Input samples consumed per output sample.
    step: f64,
    /// Where the next output sample sits, in input samples, within `window`.
    position: f64,
    /// Contiguous input history buffer (slid in-place, pre-allocated).
    window: Vec<f32>,
    /// Half-width of the kernel in input samples (`taps = 2 * half_taps`).
    half_taps: usize,
    /// Flat polyphase table of `(PHASE_STEPS + 1)` rows × `2 * half_taps` f32
    /// pre-normalized weights. Empty when `passthrough` is true.
    table: Vec<f32>,
    /// Both rates agree, so there is nothing to do.
    passthrough: bool,
}

impl Resampler {
    /// Convert from `input_rate` to `output_rate`. Equal rates give a passthrough.
    pub fn new(input_rate: u32, output_rate: u32) -> Self {
        let input_rate = input_rate.max(1);
        let output_rate = output_rate.max(1);
        let passthrough = input_rate == output_rate;
        let step = input_rate as f64 / output_rate as f64;
        if passthrough {
            return Self {
                step: 1.0,
                position: 0.0,
                window: Vec::new(),
                half_taps: 0,
                table: Vec::new(),
                passthrough: true,
            };
        }

        // Downsampling has to band-limit to the output's Nyquist; upsampling
        // keeps everything the input had. Scale `half_taps` by `1 / cutoff` so
        // steep downsampling ratios (e.g. 48 kHz -> 8 kHz Bluetooth HFP) keep
        // the full number of sinc zero crossings inside the window.
        let cutoff = (output_rate as f64 / input_rate as f64).min(1.0);
        let half_taps =
            ((BASE_HALF_TAPS as f64 / cutoff).ceil() as usize).clamp(BASE_HALF_TAPS, MAX_HALF_TAPS);
        let table = build_polyphase_table(half_taps, cutoff);

        let mut window = Vec::with_capacity(4096 + half_taps * 4);
        window.resize(half_taps, 0.0);

        Self {
            step,
            position: half_taps as f64,
            window,
            half_taps,
            table,
            passthrough: false,
        }
    }

    /// Whether this converter is a no-op.
    pub fn is_passthrough(&self) -> bool {
        self.passthrough
    }

    /// Half-width of the active sinc kernel in input samples (`0` if passthrough).
    pub fn half_taps(&self) -> usize {
        self.half_taps
    }

    /// Roughly how many output samples `frames` input samples will produce.
    pub fn output_estimate(&self, frames: usize) -> usize {
        if self.passthrough {
            return frames;
        }
        (frames as f64 / self.step).ceil() as usize + 1
    }

    /// Convert `input`, appending the result to `out`.
    ///
    /// Output length varies from call to call: the fractional read position is
    /// carried across calls, so a stream converted in arbitrary chunks gives the
    /// same result as converting it whole.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.passthrough {
            out.extend_from_slice(input);
            return;
        }
        if input.is_empty() {
            return;
        }
        self.window.extend_from_slice(input);

        let half = self.half_taps;
        let limit = self.window.len().saturating_sub(1 + half);
        while self.window.len() > half && self.position <= limit as f64 {
            out.push(self.sample_at(self.position));
            self.position += self.step;
        }

        // Slide history in place (no reallocation) dropping samples no future
        // output sample can reach.
        let keep_from = (self.position.floor() as usize).saturating_sub(half - 1);
        if keep_from > 0 {
            let drop_n = keep_from.min(self.window.len());
            let remaining = self.window.len() - drop_n;
            self.window.copy_within(drop_n.., 0);
            self.window.truncate(remaining);
            self.position -= drop_n as f64;
        }
    }

    /// Interpolate one output sample at `position` (in input samples) using the
    /// precomputed polyphase table.
    #[inline]
    fn sample_at(&self, position: f64) -> f32 {
        let center = position.floor() as isize;
        let frac = position - center as f64;
        let phase_f = frac * PHASE_STEPS as f64;
        let p0 = (phase_f.floor() as usize).min(PHASE_STEPS - 1);
        let alpha = (phase_f - p0 as f64) as f32;
        let beta = 1.0 - alpha;

        let taps = self.half_taps * 2;
        let start = (center + 1 - self.half_taps as isize) as usize;
        let samples = &self.window[start..start + taps];
        let row0 = &self.table[p0 * taps..(p0 + 1) * taps];
        let row1 = &self.table[(p0 + 1) * taps..(p0 + 2) * taps];

        let mut total = 0.0f32;
        for k in 0..taps {
            total += samples[k] * (row0[k] * beta + row1[k] * alpha);
        }
        total
    }
}

/// Build the `(PHASE_STEPS + 1) * (2 * half_taps)` normalized Blackman-windowed
/// sinc table once at setup time.
fn build_polyphase_table(half_taps: usize, cutoff: f64) -> Vec<f32> {
    let taps = half_taps * 2;
    let mut table = vec![0.0f32; (PHASE_STEPS + 1) * taps];
    let mut scratch = vec![0.0f64; taps];

    for p in 0..=PHASE_STEPS {
        let frac = p as f64 / PHASE_STEPS as f64;
        let mut weight_sum = 0.0f64;
        for (k, slot) in scratch.iter_mut().enumerate() {
            let offset = (k as isize) + 1 - (half_taps as isize);
            let w = kernel(offset as f64 - frac, half_taps, cutoff);
            *slot = w;
            weight_sum += w;
        }
        let inv = if weight_sum.abs() < f64::EPSILON {
            0.0
        } else {
            1.0 / weight_sum
        };
        let row = &mut table[p * taps..(p + 1) * taps];
        for (dst, &w) in row.iter_mut().zip(scratch.iter()) {
            *dst = (w * inv) as f32;
        }
    }
    table
}

/// Windowed sinc, `distance` measured in input samples from the interpolation
/// point, band-limited to `cutoff` of the input Nyquist frequency.
fn kernel(distance: f64, half_taps: usize, cutoff: f64) -> f64 {
    let magnitude = distance.abs();
    if magnitude >= half_taps as f64 {
        return 0.0;
    }
    let scaled = std::f64::consts::PI * cutoff * distance;
    let sinc = if magnitude < 1e-9 {
        1.0
    } else {
        scaled.sin() / scaled
    };
    let phase = std::f64::consts::PI * distance / half_taps as f64;
    let window = 0.42 + 0.5 * phase.cos() + 0.08 * (2.0 * phase).cos();
    sinc * window
}

/// Feeds a device running at one rate from a source running at another.
pub struct Playout {
    resampler: Resampler,
    /// Converted samples not yet handed to the device.
    pending: VecDeque<f32>,
    /// Source-rate scratch, pre-allocated and reused between calls.
    scratch: Vec<f32>,
    /// Converted scratch, pre-allocated and reused between calls.
    converted: Vec<f32>,
    /// How much source audio to pull at a time.
    block: usize,
}

impl Playout {
    /// Convert from `source_rate` to `device_rate`, pulling `block` source samples
    /// at a time.
    pub fn new(source_rate: u32, device_rate: u32, block: usize) -> Self {
        let block = block.max(1);
        let resampler = Resampler::new(source_rate, device_rate);
        let est = resampler.output_estimate(block).max(block);
        Self {
            resampler,
            pending: VecDeque::with_capacity(est * 4 + 1024),
            scratch: vec![0.0; block],
            converted: Vec::with_capacity(est * 2 + 256),
            block,
        }
    }

    /// Whether the rates agree, so `fill` passes audio straight through.
    pub fn is_passthrough(&self) -> bool {
        self.resampler.is_passthrough()
    }

    /// Fill `out` at the device rate, calling `source` to produce source-rate
    /// audio whenever more is needed.
    pub fn fill(&mut self, out: &mut [f32], mut source: impl FnMut(&mut [f32])) {
        if self.resampler.is_passthrough() {
            source(out);
            return;
        }

        while self.pending.len() < out.len() {
            self.scratch.resize(self.block, 0.0);
            source(&mut self.scratch);

            self.converted.clear();
            self.resampler.process(&self.scratch, &mut self.converted);
            self.pending.extend(self.converted.iter().copied());
        }

        for slot in out.iter_mut() {
            *slot = self.pending.pop_front().unwrap_or(0.0);
        }
    }
}

/// The capture side of the device boundary: downmix to mono (or extract one
/// channel), convert to the pipeline rate, and hand the result to the lock-free
/// [`AudioBuffer`] the encoder reads from.
pub struct CaptureConvert {
    resampler: Resampler,
    buffer: Arc<AudioBuffer>,
    /// Optional single channel index to extract instead of averaging all channels.
    channel: Option<usize>,
    mono: Vec<f32>,
    converted: Vec<f32>,
}

impl CaptureConvert {
    /// Convert from `device_rate` to `pipeline_rate`, feeding `buffer`.
    pub fn new(device_rate: u32, pipeline_rate: u32, buffer: Arc<AudioBuffer>) -> Self {
        Self::with_channel(device_rate, pipeline_rate, None, buffer)
    }

    /// Like [`CaptureConvert::new`], optionally selecting a single input channel
    /// instead of averaging all channels.
    pub fn with_channel(
        device_rate: u32,
        pipeline_rate: u32,
        channel: Option<usize>,
        buffer: Arc<AudioBuffer>,
    ) -> Self {
        let resampler = Resampler::new(device_rate, pipeline_rate);
        let converted_cap = resampler.output_estimate(4096).max(4096);
        Self {
            resampler,
            buffer,
            channel,
            mono: Vec::with_capacity(4096),
            converted: Vec::with_capacity(converted_cap),
        }
    }

    /// Whether the device already runs at the pipeline rate.
    pub fn is_passthrough(&self) -> bool {
        self.resampler.is_passthrough()
    }

    /// Push interleaved `f32` frames. Returns samples dropped to buffer overflow.
    pub fn push_f32(&mut self, data: &[f32], channels: usize) -> usize {
        buffer::downmix_f32_channel(data, channels, self.channel, &mut self.mono);
        self.emit()
    }

    /// Push interleaved `i16` frames. Returns samples dropped to buffer overflow.
    pub fn push_i16(&mut self, data: &[i16], channels: usize) -> usize {
        buffer::downmix_i16_channel(data, channels, self.channel, &mut self.mono);
        self.emit()
    }

    /// Push interleaved `i32` frames. Returns samples dropped to buffer overflow.
    pub fn push_i32(&mut self, data: &[i32], channels: usize) -> usize {
        buffer::downmix_i32_channel(data, channels, self.channel, &mut self.mono);
        self.emit()
    }

    /// Push interleaved `u16` frames. Returns samples dropped to buffer overflow.
    pub fn push_u16(&mut self, data: &[u16], channels: usize) -> usize {
        buffer::downmix_u16_channel(data, channels, self.channel, &mut self.mono);
        self.emit()
    }

    fn emit(&mut self) -> usize {
        if self.resampler.is_passthrough() {
            return self.buffer.push_mono(&self.mono);
        }
        self.converted.clear();
        self.resampler.process(&self.mono, &mut self.converted);
        self.buffer.push_mono(&self.converted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f64, rate: u32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| (2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64).sin() as f32)
            .collect()
    }

    fn peak(samples: &[f32], skip: usize) -> f32 {
        if samples.len() <= 2 * skip {
            return 0.0;
        }
        samples[skip..samples.len() - skip]
            .iter()
            .fold(0.0f32, |acc, s| acc.max(s.abs()))
    }

    fn energy_at(samples: &[f32], freq: f64, rate: u32) -> f64 {
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for (i, &s) in samples.iter().enumerate() {
            let phase = 2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64;
            re += s as f64 * phase.cos();
            im += s as f64 * phase.sin();
        }
        2.0 * (re * re + im * im).sqrt() / samples.len() as f64
    }

    fn convert(input: &[f32], from: u32, to: u32) -> Vec<f32> {
        let mut resampler = Resampler::new(from, to);
        let mut out = Vec::new();
        resampler.process(input, &mut out);
        out
    }

    fn lookahead_slack(from: u32, to: u32) -> usize {
        let half = Resampler::new(from, to).half_taps();
        (2 * half) * to as usize / from as usize + 2
    }

    fn assert_count(out: &[f32], input_len: usize, from: u32, to: u32) {
        let expected = input_len * to as usize / from as usize;
        let slack = lookahead_slack(from, to);
        assert!(
            out.len() <= expected && expected - out.len() <= slack,
            "expected {expected} samples (within {slack}), got {}",
            out.len()
        );
    }

    #[test]
    fn equal_rates_pass_straight_through() {
        let input = sine(1000.0, 48_000, 512);
        let mut resampler = Resampler::new(48_000, 48_000);
        assert!(resampler.is_passthrough());
        let mut out = Vec::new();
        resampler.process(&input, &mut out);
        assert_eq!(out, input, "a no-op conversion must not touch the samples");
    }

    #[test]
    fn upsampling_doubles_the_sample_count() {
        let out = convert(&sine(1000.0, 24_000, 2400), 24_000, 48_000);
        assert_count(&out, 2400, 24_000, 48_000);
    }

    #[test]
    fn downsampling_halves_the_sample_count() {
        let out = convert(&sine(1000.0, 48_000, 4800), 48_000, 24_000);
        assert_count(&out, 4800, 48_000, 24_000);
    }

    #[test]
    fn a_tone_keeps_its_frequency_and_amplitude_when_upsampled() {
        let out = convert(&sine(1000.0, 24_000, 4800), 24_000, 48_000);
        let amplitude = peak(&out, 64);
        assert!(
            (amplitude - 1.0).abs() < 0.05,
            "amplitude drifted to {amplitude}"
        );
        let body = &out[64..out.len() - 64];
        let at_tone = energy_at(body, 1000.0, 48_000);
        let elsewhere = energy_at(body, 5000.0, 48_000);
        assert!(at_tone > 0.9, "tone lost, energy {at_tone}");
        assert!(elsewhere < 0.05, "energy leaked: {elsewhere}");
    }

    #[test]
    fn a_tone_keeps_its_frequency_and_amplitude_when_downsampled() {
        let out = convert(&sine(5000.0, 48_000, 9600), 48_000, 24_000);
        let body = &out[64..out.len() - 64];
        let at_tone = energy_at(body, 5000.0, 24_000);
        assert!(at_tone > 0.85, "tone lost, energy {at_tone}");
        let amplitude = peak(&out, 64);
        assert!(
            (amplitude - 1.0).abs() < 0.1,
            "amplitude drifted to {amplitude}"
        );
    }

    #[test]
    fn downsampling_rejects_content_that_would_alias() {
        let out = convert(&sine(20_000.0, 48_000, 9600), 48_000, 24_000);
        let body = &out[128..out.len() - 128];
        let alias = energy_at(body, 4000.0, 24_000);
        assert!(alias < 0.05, "20 kHz folded down to 4 kHz: {alias}");
        let residual = peak(&out, 128);
        assert!(residual < 0.05, "out-of-band peak was {residual}");
    }

    #[test]
    fn steep_bluetooth_hfp_downsampling_rejects_aliasing() {
        // 48 kHz -> 8 kHz (6:1 ratio, Nyquist 4 kHz). A 6 kHz tone would fold
        // down to 2 kHz without scaled anti-aliasing taps.
        let out = convert(&sine(6_000.0, 48_000, 12_000), 48_000, 8_000);
        let body = &out[64..out.len() - 64];
        let alias = energy_at(body, 2000.0, 8_000);
        assert!(
            alias < 0.02,
            "6 kHz folded down to 2 kHz at 8 kHz output with energy {alias}"
        );
        // Meanwhile a 1 kHz speech tone passes cleanly.
        let speech = convert(&sine(1_000.0, 48_000, 12_000), 48_000, 8_000);
        let at_1k = energy_at(&speech[64..speech.len() - 64], 1000.0, 8_000);
        assert!(at_1k > 0.9, "1 kHz tone lost at 8 kHz: {at_1k}");
    }

    #[test]
    fn converting_in_chunks_matches_converting_whole() {
        let input = sine(1200.0, 24_000, 3000);
        let whole = convert(&input, 24_000, 48_000);

        let mut resampler = Resampler::new(24_000, 48_000);
        let mut chunked = Vec::new();
        let mut offset = 0;
        for size in [1usize, 7, 64, 300, 13, 512].iter().cycle() {
            if offset >= input.len() {
                break;
            }
            let end = (offset + size).min(input.len());
            resampler.process(&input[offset..end], &mut chunked);
            offset = end;
        }

        assert_eq!(whole.len(), chunked.len());
        for (i, (a, b)) in whole.iter().zip(chunked.iter()).enumerate() {
            assert!((a - b).abs() < 1e-6, "sample {i} differs: {a} vs {b}");
        }
    }

    #[test]
    fn odd_ratios_are_handled() {
        let out = convert(&sine(1000.0, 48_000, 4800), 48_000, 44_100);
        assert_count(&out, 4800, 48_000, 44_100);
        let at_tone = energy_at(&out[64..out.len() - 64], 1000.0, 44_100);
        assert!(at_tone > 0.9, "tone lost, energy {at_tone}");
    }

    #[test]
    fn empty_and_tiny_inputs_do_not_panic() {
        let mut resampler = Resampler::new(24_000, 48_000);
        let mut out = Vec::new();
        resampler.process(&[], &mut out);
        resampler.process(&[0.5], &mut out);
        resampler.process(&[], &mut out);
        for _ in 0..200 {
            resampler.process(&[0.25], &mut out);
        }
        assert!(!out.is_empty());
    }

    #[test]
    fn history_does_not_grow_without_bound() {
        let mut resampler = Resampler::new(48_000, 24_000);
        let mut out = Vec::new();
        let block = sine(1000.0, 48_000, 480);
        for _ in 0..200 {
            out.clear();
            resampler.process(&block, &mut out);
        }
        assert!(
            resampler.window.len() < 4 * resampler.half_taps + 480,
            "history should be trimmed, holds {}",
            resampler.window.len()
        );
    }

    #[test]
    fn playout_fills_exactly_what_the_device_asks_for() {
        let mut playout = Playout::new(48_000, 24_000, 480);
        let mut phase = 0usize;
        for _ in 0..20 {
            let mut out = vec![0.0f32; 256];
            playout.fill(&mut out, |buf| {
                for slot in buf.iter_mut() {
                    *slot = (2.0 * std::f64::consts::PI * 1000.0 * phase as f64 / 48_000.0).sin()
                        as f32;
                    phase += 1;
                }
            });
            assert_eq!(out.len(), 256);
        }
    }

    #[test]
    fn playout_preserves_a_tone_across_many_callbacks() {
        let mut playout = Playout::new(48_000, 24_000, 480);
        let mut phase = 0usize;
        let mut collected = Vec::new();
        for size in [128usize, 256, 100, 512, 64, 480, 333]
            .iter()
            .cycle()
            .take(40)
        {
            let mut out = vec![0.0f32; *size];
            playout.fill(&mut out, |buf| {
                for slot in buf.iter_mut() {
                    *slot = (2.0 * std::f64::consts::PI * 1000.0 * phase as f64 / 48_000.0).sin()
                        as f32;
                    phase += 1;
                }
            });
            collected.extend_from_slice(&out);
        }

        let body = &collected[256..collected.len() - 256];
        let at_tone = energy_at(body, 1000.0, 24_000);
        assert!(at_tone > 0.85, "energy {at_tone}");
    }

    #[test]
    fn playout_is_transparent_at_matching_rates() {
        let mut playout = Playout::new(48_000, 48_000, 480);
        assert!(playout.is_passthrough());
        let mut out = vec![0.0f32; 64];
        playout.fill(&mut out, |buf| buf.fill(0.75));
        assert!(out.iter().all(|&s| s == 0.75));
    }

    #[test]
    fn playout_yields_silence_from_a_silent_source() {
        let mut playout = Playout::new(48_000, 24_000, 480);
        let mut out = vec![1.0f32; 128];
        playout.fill(&mut out, |buf| buf.fill(0.0));
        assert!(out.iter().all(|&s| s.abs() < 1e-6));
    }
}
