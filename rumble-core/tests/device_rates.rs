//! End-to-end checks for a device that does not run at the pipeline rate.
//!
//! The unit tests in `resample` cover the converter itself. These cover the two
//! *compositions* the audio callbacks actually perform, which is where a mistake
//! would otherwise only show up as pitch-shifted or aliased audio on real
//! hardware:
//!
//! * capture — device samples, downmixed, converted up, landing in the buffer the
//!   encoder reads frames from;
//! * playback — Opus frames, decoded and mixed at the pipeline rate, converted
//!   down to what the device wants.
//!
//! 24 kHz is used throughout because that is what AirPods report.

use std::sync::Arc;

use opus_rs::{Application, OpusEncoder};
use rumble_core::buffer::AudioBuffer;
use rumble_core::mixer::Mixer;
use rumble_core::resample::{CaptureConvert, Playout};
use rumble_core::session::AudioParams;

const PIPELINE_RATE: u32 = 48_000;
const DEVICE_RATE: u32 = 24_000;
const FRAME: usize = 960; // 20 ms at the pipeline rate
const TONE: f64 = 1000.0;

const PARAMS: AudioParams = AudioParams {
    sample_rate: PIPELINE_RATE,
    channels: 1,
    frame_samples: FRAME as u16,
};

/// A tone at `freq`, sampled at `rate`, starting from sample `offset`.
fn tone(freq: f64, rate: u32, offset: usize, len: usize) -> Vec<f32> {
    (offset..offset + len)
        .map(|i| (2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64).sin() as f32)
        .collect()
}

/// Energy at `freq`, normalized so a full-scale sine reads about 1.0.
fn energy_at(samples: &[f32], freq: f64, rate: u32) -> f64 {
    let (mut re, mut im) = (0.0f64, 0.0f64);
    for (i, &s) in samples.iter().enumerate() {
        let phase = 2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64;
        re += s as f64 * phase.cos();
        im += s as f64 * phase.sin();
    }
    2.0 * (re * re + im * im).sqrt() / samples.len() as f64
}

/// Interleave a mono signal up to `channels`, as a multi-channel device would
/// present it.
fn interleave(mono: &[f32], channels: usize) -> Vec<f32> {
    mono.iter()
        .flat_map(|&s| std::iter::repeat_n(s, channels))
        .collect()
}

#[test]
fn a_24k_capture_device_feeds_the_48k_pipeline() {
    let buffer = Arc::new(AudioBuffer::new(PIPELINE_RATE as usize * 2));
    let mut convert = CaptureConvert::new(DEVICE_RATE, PIPELINE_RATE, buffer.clone());
    assert!(
        !convert.is_passthrough(),
        "a 24 kHz device must actually be converted"
    );

    // Feed a second of tone in ragged callback-sized chunks, as cpal would.
    let mut offset = 0usize;
    for chunk in [240usize, 120, 480, 96, 240].iter().cycle().take(40) {
        let block = tone(TONE, DEVICE_RATE, offset, *chunk);
        convert.push_f32(&block, 1);
        offset += chunk;
    }

    // Roughly twice as many samples came out as went in.
    let produced = buffer.len();
    let expected = offset * 2;
    assert!(
        produced.abs_diff(expected) < 64,
        "expected about {expected} pipeline samples from {offset} device samples, got {produced}"
    );

    // And what the encoder will read is still a 1 kHz tone, now at 48 kHz.
    let mut popped = vec![0.0f32; FRAME * 8];
    let got = buffer.pop_into(&mut popped);
    assert_eq!(got, popped.len());
    let body = &popped[128..];
    let at_tone = energy_at(body, TONE, PIPELINE_RATE);
    assert!(
        at_tone > 0.85,
        "the tone should survive capture conversion, energy {at_tone}"
    );
    // Nothing should have appeared at the pre-conversion frequency.
    let at_double = energy_at(body, TONE * 2.0, PIPELINE_RATE);
    assert!(
        at_double < 0.1,
        "pitch should not have shifted; energy at 2 kHz was {at_double}"
    );
}

#[test]
fn a_stereo_24k_capture_device_is_downmixed_and_converted() {
    let buffer = Arc::new(AudioBuffer::new(PIPELINE_RATE as usize * 2));
    let mut convert = CaptureConvert::new(DEVICE_RATE, PIPELINE_RATE, buffer.clone());

    let mut offset = 0usize;
    for _ in 0..20 {
        let mono = tone(TONE, DEVICE_RATE, offset, 240);
        convert.push_f32(&interleave(&mono, 2), 2);
        offset += 240;
    }

    let mut popped = vec![0.0f32; FRAME * 8];
    let got = buffer.pop_into(&mut popped);
    assert_eq!(got, popped.len());
    let at_tone = energy_at(&popped[128..], TONE, PIPELINE_RATE);
    assert!(
        at_tone > 0.85,
        "downmix plus conversion should preserve the tone, energy {at_tone}"
    );
}

#[test]
fn the_mix_reaches_a_24k_playback_device_intact() {
    // Encode a tone the way a talking participant would.
    let mut encoder =
        OpusEncoder::new(PIPELINE_RATE as i32, 1, Application::Voip).expect("encoder");
    encoder.bitrate_bps = 24_000;
    encoder.complexity = 10;
    encoder.use_cbr = false;

    let mixer = Arc::new(Mixer::new(PARAMS));
    let mut packet = vec![0u8; 4000];
    let mut push_frame = |seq: u32, offset: usize| {
        let pcm = tone(TONE, PIPELINE_RATE, offset, FRAME);
        let n = encoder.encode(&pcm, FRAME, &mut packet).expect("encode");
        mixer.push_audio(1, seq, 0, &packet[..n]).expect("push");
    };
    for seq in 0..40u32 {
        push_frame(seq, seq as usize * FRAME);
    }

    // Pull it out the way the playback callback does: ragged device-sized asks,
    // each satisfied from 48 kHz mix blocks converted down to 24 kHz.
    let mut playout = Playout::new(PIPELINE_RATE, DEVICE_RATE, FRAME);
    assert!(!playout.is_passthrough());

    let mut played = Vec::new();
    for size in [128usize, 240, 96, 480, 200].iter().cycle().take(30) {
        let mut out = vec![0.0f32; *size];
        playout.fill(&mut out, |block| {
            mixer.mix_into(block);
        });
        played.extend_from_slice(&out);
    }

    // The tone comes out at 1 kHz against the device's 24 kHz clock — so it plays
    // at the right pitch and speed, not half or double.
    let body = &played[512..played.len() - 256];
    let at_tone = energy_at(body, TONE, DEVICE_RATE);
    assert!(
        at_tone > 0.6,
        "the tone should reach a 24 kHz device, energy {at_tone}"
    );
    let at_half = energy_at(body, TONE / 2.0, DEVICE_RATE);
    let at_double = energy_at(body, TONE * 2.0, DEVICE_RATE);
    assert!(
        at_half < at_tone / 3.0 && at_double < at_tone / 3.0,
        "pitch should not have shifted: 500 Hz {at_half}, 1 kHz {at_tone}, 2 kHz {at_double}"
    );
}

#[test]
fn a_48k_device_is_left_alone_on_both_sides() {
    // The common case must stay a true passthrough: no conversion, no latency.
    let buffer = Arc::new(AudioBuffer::new(PIPELINE_RATE as usize));
    let mut convert = CaptureConvert::new(PIPELINE_RATE, PIPELINE_RATE, buffer.clone());
    assert!(convert.is_passthrough());

    let block = tone(TONE, PIPELINE_RATE, 0, 480);
    convert.push_f32(&block, 1);
    assert_eq!(
        buffer.len(),
        block.len(),
        "a matching device must not gain or lose samples"
    );
    let mut popped = vec![0.0f32; block.len()];
    buffer.pop_into(&mut popped);
    for (a, b) in popped.iter().zip(block.iter()) {
        assert!((a - b).abs() < 1e-6, "samples must pass through untouched");
    }

    let playout = Playout::new(PIPELINE_RATE, PIPELINE_RATE, FRAME);
    assert!(playout.is_passthrough());
}
