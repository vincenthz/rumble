//! Shared cpal capture and playback stream builders.
//!
//! Supports `F32`, `I16`, `I32`, and `U16` sample formats, pre-allocates
//! callback scratch buffers to avoid audio-thread heap allocations, and hooks
//! into [`CaptureConvert`] / [`Playout`] for transparent sample-rate conversion.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{bail, Result};
use cpal::traits::DeviceTrait;
use cpal::{Device, SampleFormat, Stream, StreamConfig};

use rumble_core::buffer::AudioBuffer;
use rumble_core::mixer::Mixer;
use rumble_core::resample::{CaptureConvert, Playout};

/// Pre-allocated playback scratch length in device frames (covers callbacks up
/// to ~85 ms at 48 kHz without reallocating).
const INITIAL_SCRATCH_FRAMES: usize = 4096;

/// Build a capture stream converting `device_rate` → `pipeline_rate` into
/// `buffer`.
#[allow(clippy::too_many_arguments)]
pub fn build_capture_stream(
    device: &Device,
    config: StreamConfig,
    format: SampleFormat,
    channels: usize,
    device_rate: u32,
    pipeline_rate: u32,
    input_channel: Option<usize>,
    buffer: Arc<AudioBuffer>,
    dropped_counter: Option<Arc<AtomicU64>>,
) -> Result<Stream> {
    build_capture_stream_monitored(
        device,
        config,
        format,
        channels,
        device_rate,
        pipeline_rate,
        input_channel,
        buffer,
        dropped_counter,
        None,
    )
}

/// Like [`build_capture_stream`], setting `invalidated` whenever cpal reports a
/// stream error (such as a CoreAudio Bluetooth HFP/A2DP sample-rate switch) so
/// the caller can reopen the stream at the device's new live config.
#[allow(clippy::too_many_arguments)]
pub fn build_capture_stream_monitored(
    device: &Device,
    config: StreamConfig,
    format: SampleFormat,
    channels: usize,
    device_rate: u32,
    pipeline_rate: u32,
    input_channel: Option<usize>,
    buffer: Arc<AudioBuffer>,
    dropped_counter: Option<Arc<AtomicU64>>,
    invalidated: Option<Arc<AtomicBool>>,
) -> Result<Stream> {
    let on_err = move |err: cpal::Error| {
        tracing::warn!(error = %err, kind = ?err.kind(), "capture stream error");
        if let Some(flag) = &invalidated {
            flag.store(true, Ordering::Release);
        }
    };
    let stream = match format {
        SampleFormat::F32 => {
            let mut convert =
                CaptureConvert::with_channel(device_rate, pipeline_rate, input_channel, buffer);
            device.build_input_stream(
                config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    let dropped = convert.push_f32(data, channels);
                    if dropped > 0 {
                        if let Some(counter) = &dropped_counter {
                            counter.fetch_add(dropped as u64, Ordering::Relaxed);
                        }
                    }
                },
                on_err,
                None,
            )?
        }
        SampleFormat::I16 => {
            let mut convert =
                CaptureConvert::with_channel(device_rate, pipeline_rate, input_channel, buffer);
            device.build_input_stream(
                config,
                move |data: &[i16], _: &cpal::InputCallbackInfo| {
                    let dropped = convert.push_i16(data, channels);
                    if dropped > 0 {
                        if let Some(counter) = &dropped_counter {
                            counter.fetch_add(dropped as u64, Ordering::Relaxed);
                        }
                    }
                },
                on_err,
                None,
            )?
        }
        SampleFormat::I32 => {
            let mut convert =
                CaptureConvert::with_channel(device_rate, pipeline_rate, input_channel, buffer);
            device.build_input_stream(
                config,
                move |data: &[i32], _: &cpal::InputCallbackInfo| {
                    let dropped = convert.push_i32(data, channels);
                    if dropped > 0 {
                        if let Some(counter) = &dropped_counter {
                            counter.fetch_add(dropped as u64, Ordering::Relaxed);
                        }
                    }
                },
                on_err,
                None,
            )?
        }
        SampleFormat::U16 => {
            let mut convert =
                CaptureConvert::with_channel(device_rate, pipeline_rate, input_channel, buffer);
            device.build_input_stream(
                config,
                move |data: &[u16], _: &cpal::InputCallbackInfo| {
                    let dropped = convert.push_u16(data, channels);
                    if dropped > 0 {
                        if let Some(counter) = &dropped_counter {
                            counter.fetch_add(dropped as u64, Ordering::Relaxed);
                        }
                    }
                },
                on_err,
                None,
            )?
        }
        other => bail!("unsupported capture sample format {other:?}"),
    };
    Ok(stream)
}

/// Build a playback stream pulling mixed audio from `mixer` and converting
/// `pipeline_rate` → `device_rate`.
#[allow(clippy::too_many_arguments)]
pub fn build_mixer_playback_stream(
    device: &Device,
    config: StreamConfig,
    format: SampleFormat,
    channels: usize,
    device_rate: u32,
    pipeline_rate: u32,
    frame_samples: usize,
    mixer: Arc<Mixer>,
    underruns: Option<Arc<AtomicU64>>,
) -> Result<Stream> {
    build_mixer_playback_stream_monitored(
        device,
        config,
        format,
        channels,
        device_rate,
        pipeline_rate,
        frame_samples,
        mixer,
        underruns,
        None,
    )
}

/// Like [`build_mixer_playback_stream`], setting `invalidated` whenever cpal
/// reports a stream error (such as a CoreAudio Bluetooth A2DP→HFP sample-rate
/// switch that pauses the AudioUnit) so the caller can reopen playback.
#[allow(clippy::too_many_arguments)]
pub fn build_mixer_playback_stream_monitored(
    device: &Device,
    config: StreamConfig,
    format: SampleFormat,
    channels: usize,
    device_rate: u32,
    pipeline_rate: u32,
    frame_samples: usize,
    mixer: Arc<Mixer>,
    underruns: Option<Arc<AtomicU64>>,
    invalidated: Option<Arc<AtomicBool>>,
) -> Result<Stream> {
    build_playback_stream_with(
        device,
        config,
        format,
        channels,
        device_rate,
        pipeline_rate,
        frame_samples,
        move |block| {
            let outcome = mixer.mix_into(block);
            if outcome.underruns > 0 {
                if let Some(counter) = &underruns {
                    counter.fetch_add(outcome.underruns as u64, Ordering::Relaxed);
                }
            }
        },
        || true,
        invalidated,
    )
}

/// Build a playback stream pulling mono samples from a single [`AudioBuffer`]
/// (used by one-to-one `rumble play`) with a prebuffer cushion.
#[allow(clippy::too_many_arguments)]
pub fn build_buffer_playback_stream(
    device: &Device,
    config: StreamConfig,
    format: SampleFormat,
    channels: usize,
    device_rate: u32,
    stream_rate: u32,
    frame_samples: usize,
    buffer: Arc<AudioBuffer>,
    underruns: Arc<AtomicU64>,
    started: Arc<AtomicBool>,
    prebuffer: usize,
) -> Result<Stream> {
    let gate_buf = buffer.clone();
    build_playback_stream_with(
        device,
        config,
        format,
        channels,
        device_rate,
        stream_rate,
        frame_samples,
        move |block| {
            let got = buffer.pop_into(block);
            if got < block.len() {
                block[got..].fill(0.0);
                underruns.fetch_add((block.len() - got) as u64, Ordering::Relaxed);
            }
        },
        move || {
            if started.load(Ordering::Acquire) {
                return true;
            }
            if gate_buf.len() >= prebuffer {
                started.store(true, Ordering::Release);
                true
            } else {
                false
            }
        },
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_playback_stream_with<F, G>(
    device: &Device,
    config: StreamConfig,
    format: SampleFormat,
    channels: usize,
    device_rate: u32,
    source_rate: u32,
    frame_samples: usize,
    mut fill_source: F,
    ready: G,
    invalidated: Option<Arc<AtomicBool>>,
) -> Result<Stream>
where
    F: FnMut(&mut [f32]) + Send + 'static,
    G: Fn() -> bool + Send + 'static,
{
    let chans = channels.max(1);
    let mut playout = Playout::new(source_rate, device_rate, frame_samples);
    let mut scratch = vec![0.0f32; INITIAL_SCRATCH_FRAMES];
    let on_err = move |err: cpal::Error| {
        tracing::warn!(error = %err, kind = ?err.kind(), "playback stream error");
        if let Some(flag) = &invalidated {
            flag.store(true, Ordering::Release);
        }
    };

    let stream = match format {
        SampleFormat::F32 => device.build_output_stream(
            config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                if !ready() {
                    data.fill(0.0);
                    return;
                }
                let frames = data.len() / chans;
                if scratch.len() < frames {
                    scratch.resize(frames, 0.0);
                }
                playout.fill(&mut scratch[..frames], &mut fill_source);
                for (index, chunk) in data.chunks_mut(chans).enumerate() {
                    chunk.fill(scratch[index]);
                }
            },
            on_err,
            None,
        )?,
        SampleFormat::I16 => device.build_output_stream(
            config,
            move |data: &mut [i16], _: &cpal::OutputCallbackInfo| {
                if !ready() {
                    data.fill(0);
                    return;
                }
                let frames = data.len() / chans;
                if scratch.len() < frames {
                    scratch.resize(frames, 0.0);
                }
                playout.fill(&mut scratch[..frames], &mut fill_source);
                for (index, chunk) in data.chunks_mut(chans).enumerate() {
                    let v = (scratch[index].clamp(-1.0, 1.0) * 32767.0) as i16;
                    chunk.fill(v);
                }
            },
            on_err,
            None,
        )?,
        SampleFormat::I32 => device.build_output_stream(
            config,
            move |data: &mut [i32], _: &cpal::OutputCallbackInfo| {
                if !ready() {
                    data.fill(0);
                    return;
                }
                let frames = data.len() / chans;
                if scratch.len() < frames {
                    scratch.resize(frames, 0.0);
                }
                playout.fill(&mut scratch[..frames], &mut fill_source);
                for (index, chunk) in data.chunks_mut(chans).enumerate() {
                    let v = (scratch[index].clamp(-1.0, 1.0) as f64 * 2_147_483_647.0) as i32;
                    chunk.fill(v);
                }
            },
            on_err,
            None,
        )?,
        SampleFormat::U16 => device.build_output_stream(
            config,
            move |data: &mut [u16], _: &cpal::OutputCallbackInfo| {
                if !ready() {
                    data.fill(32768);
                    return;
                }
                let frames = data.len() / chans;
                if scratch.len() < frames {
                    scratch.resize(frames, 0.0);
                }
                playout.fill(&mut scratch[..frames], &mut fill_source);
                for (index, chunk) in data.chunks_mut(chans).enumerate() {
                    let v = ((scratch[index].clamp(-1.0, 1.0) * 32767.0) as i32 + 32768) as u16;
                    chunk.fill(v);
                }
            },
            on_err,
            None,
        )?,
        other => bail!("unsupported playback sample format {other:?}"),
    };
    Ok(stream)
}
