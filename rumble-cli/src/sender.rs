//! Sender: capture the microphone, suppress noise, gate on voice, encode with
//! Opus, and stream to a receiver.

use anyhow::{bail, Context, Result};
use cpal::traits::StreamTrait;
use opus_rs::{Application, OpusEncoder};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::audio;
use crate::stats::{self, Role, Stats};
use crate::Transport;
use rumble_core::buffer::AudioBuffer;
use rumble_core::protocol::StreamHeader;
use rumble_core::voice::VoiceProcessor;
use rumble_proto::send;

pub struct SendOpts<'a> {
    pub addr: &'a str,
    pub device: Option<&'a str>,
    pub input_channel: Option<usize>,
    pub bitrate: i32,
    pub frame_ms: u32,
    pub complexity: i32,
    pub transport: Transport,
    pub denoise: bool,
    pub vad_threshold: f32,
    pub vad_hangover_ms: u32,
}

pub fn run(opts: SendOpts, running: Arc<AtomicBool>) -> Result<()> {
    let sample_rate = audio::OPUS_SAMPLE_RATE;
    validate_frame_ms(opts.frame_ms)?;
    if !(0.0..=1.0).contains(&opts.vad_threshold) {
        bail!(
            "--vad-threshold must be between 0.0 and 1.0 (got {})",
            opts.vad_threshold
        );
    }
    if !(6_000..=510_000).contains(&opts.bitrate) {
        bail!(
            "--bitrate must be between 6000 and 510000 bit/s (got {})",
            opts.bitrate
        );
    }
    if !(0..=10).contains(&opts.complexity) {
        bail!(
            "--complexity must be between 0 and 10 (got {})",
            opts.complexity
        );
    }
    let frame_samples = (sample_rate / 1000 * opts.frame_ms) as usize;

    let device = audio::resolve_input_device(opts.device)?;
    let supported = audio::pick_input_config(&device, sample_rate)?;
    let sample_format = supported.sample_format();
    let channels = supported.channels() as usize;
    let capture_rate = supported.sample_rate();
    let config: cpal::StreamConfig = supported.config();

    println!("Input device : {}", audio::device_name(&device));
    println!(
        "Capture      : {} Hz, {} ch, {:?}{}",
        config.sample_rate,
        channels,
        sample_format,
        if capture_rate == sample_rate {
            ""
        } else {
            " (resampled)"
        }
    );
    println!(
        "Opus         : {} Hz mono, {} ms frames ({} samples), {} bit/s VBR, complexity {}",
        sample_rate, opts.frame_ms, frame_samples, opts.bitrate, opts.complexity
    );
    println!("Transport    : {:?}", opts.transport);

    // Noise reduction / voice gate configuration.
    let gate_active = opts.denoise && opts.vad_threshold > 0.0;
    if opts.vad_threshold > 0.0 && !opts.denoise {
        eprintln!("note: --vad-threshold requires denoising; gate is disabled (--no-denoise set).");
    }
    let hangover_frames = opts.vad_hangover_ms / opts.frame_ms;
    print!(
        "Noise reduc. : denoise {}",
        if opts.denoise { "on" } else { "off" }
    );
    if gate_active {
        println!(
            ", voice gate >= {:.2} (hangover {} ms)",
            opts.vad_threshold,
            hangover_frames * opts.frame_ms
        );
    } else {
        println!(", voice gate off");
    }

    let header = StreamHeader {
        sample_rate,
        channels: 1,
        frame_samples: frame_samples as u16,
    };

    // Open the transport. `sink` moves onto the encoder thread; `shutdown` stays
    // here to interrupt a blocking send when we stop (TCP only).
    match opts.transport {
        Transport::Tcp => println!("Connecting to {} ...", opts.addr),
        Transport::Udp => {}
    }
    let (mut sink, shutdown) = send::connect(opts.transport, opts.addr, header)
        .with_context(|| format!("failed to reach {}", opts.addr))?;
    match opts.transport {
        Transport::Tcp => println!("Connected. Streaming (Ctrl-C to stop).\n"),
        Transport::Udp => println!(
            "Streaming to {} over UDP (Ctrl-C to stop). No connection is \
             established; audio is sent whether or not a receiver is up.\n",
            opts.addr
        ),
    }

    sink.start().context("failed to announce stream")?;

    // ~1 second of capture buffering between the audio callback and encoder.
    let buffer = Arc::new(AudioBuffer::new(sample_rate as usize));
    let stats = Arc::new(Stats::default());

    // The capture stream's callback runs on the audio thread; keep it alive on
    // this (main) thread for the duration.
    let dropped_counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let capture = rumble_app::audio::build_capture_stream(
        &device,
        config,
        sample_format,
        channels,
        capture_rate,
        sample_rate,
        opts.input_channel,
        buffer.clone(),
        Some(dropped_counter.clone()),
    )?;
    capture.play().context("failed to start capture")?;

    // Encoder + network thread.
    let bitrate = opts.bitrate;
    let complexity = opts.complexity;
    let denoise = opts.denoise;
    let vad_threshold = opts.vad_threshold;
    let net_running = running.clone();
    let net_buffer = buffer.clone();
    let net_stats = stats.clone();
    let worker = thread::spawn(move || {
        let mut encoder = match OpusEncoder::new(sample_rate as i32, 1, Application::Voip) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("failed to create Opus encoder: {e}");
                net_running.store(false, Ordering::Relaxed);
                return;
            }
        };
        encoder.bitrate_bps = bitrate;
        encoder.complexity = complexity;
        encoder.use_cbr = false;

        let mut voice = VoiceProcessor::new(denoise, vad_threshold, hangover_frames);
        let mut frame = vec![0f32; frame_samples];
        let mut packet = vec![0u8; 4000];

        while net_running.load(Ordering::Relaxed) {
            let dropped = dropped_counter.swap(0, Ordering::Relaxed);
            if dropped > 0 {
                net_stats.dropped.fetch_add(dropped, Ordering::Relaxed);
            }
            if !net_buffer.wait_for(frame_samples, Duration::from_millis(50)) {
                continue;
            }
            net_buffer.pop_into(&mut frame);

            let send = voice.process(&mut frame);
            // Keepalive every frame so UDP receivers survive gated silence.
            sink.keepalive();
            if !send {
                net_stats.gated.fetch_add(1, Ordering::Relaxed);
                continue;
            }

            match encoder.encode(&frame, frame_samples, &mut packet) {
                Ok(bytes) => {
                    if let Err(e) = sink.send_audio(&packet[..bytes]) {
                        if net_running.load(Ordering::Relaxed) {
                            eprintln!("send error: {e}");
                        }
                        break;
                    }
                    net_stats.packets.fetch_add(1, Ordering::Relaxed);
                    net_stats.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
                }
                Err(e) => eprintln!("encode error: {e}"),
            }
        }
        net_running.store(false, Ordering::Relaxed);
    });

    let reporter = stats::spawn_reporter(
        stats.clone(),
        None,
        running.clone(),
        Role::Sender,
        sample_rate,
    );

    // Wait until interrupted or the worker stops (e.g. peer disconnected).
    while running.load(Ordering::Relaxed) && !worker.is_finished() {
        thread::sleep(Duration::from_millis(100));
    }

    running.store(false, Ordering::Relaxed);
    shutdown.shutdown();
    drop(capture);
    let _ = worker.join();
    let _ = reporter.join();

    println!(
        "\nStopped. Sent {} packets, {} bytes ({} frames gated).",
        stats.packets.load(Ordering::Relaxed),
        stats.bytes.load(Ordering::Relaxed),
        stats.gated.load(Ordering::Relaxed)
    );
    Ok(())
}

fn validate_frame_ms(ms: u32) -> Result<()> {
    if matches!(ms, 10 | 20 | 40 | 60) {
        Ok(())
    } else {
        bail!("--frame-ms must be one of 10, 20, 40, 60 (got {ms})")
    }
}
