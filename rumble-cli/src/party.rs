//! Multi-party session: host one with `serve` (or `serve --headless`), or take
//! part in one with `join`.
//!
//! Both participating ends share `rumble_app::audio` and `rumble_app::devices`
//! with the GUIs, resolve audio devices *before* connecting so broken devices
//! never flash in peers' rosters, and support `--listen-only` mode when no
//! microphone is attached.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use cpal::traits::StreamTrait;
use cpal::{Device, SupportedStreamConfig};
use opus_rs::{Application, OpusEncoder};

use rumble_core::buffer::AudioBuffer;
use rumble_core::mixer::Mixer;
use rumble_core::session::{AudioParams, Participant};
use rumble_core::voice::{TalkburstGate, VoiceProcessor};
use rumble_proto::client::{ClientConfig, SessionClient};
use rumble_proto::server::{ServerConfig, SessionServer};
use rumble_proto::SessionEvent;

use crate::audio;

/// Opus frame size for a session.
const FRAME_MS: u32 = 20;

pub struct PartyOpts<'a> {
    /// Address to bind (`serve`) or to connect to (`join`).
    pub addr: &'a str,
    /// Display name shown to the other participants.
    pub name: &'a str,
    /// Optional room password.
    pub password: Option<&'a str>,
    pub input: Option<&'a str>,
    pub output: Option<&'a str>,
    pub listen_only: bool,
    pub input_channel: Option<usize>,
    pub bitrate: i32,
    pub complexity: i32,
    pub denoise: bool,
    pub vad_threshold: f32,
    pub vad_hangover_ms: u32,
}

enum Link {
    Server(SessionServer),
    Client(SessionClient),
}

impl Link {
    fn local_id(&self) -> u32 {
        match self {
            Link::Server(server) => server.local_id(),
            Link::Client(client) => client.local_id(),
        }
    }

    fn params(&self) -> AudioParams {
        match self {
            Link::Server(server) => server.params(),
            Link::Client(client) => client.params(),
        }
    }

    fn roster(&self) -> Vec<Participant> {
        match self {
            Link::Server(server) => server.roster(),
            Link::Client(client) => client.roster(),
        }
    }

    fn is_live(&self) -> bool {
        match self {
            Link::Server(_) => true,
            Link::Client(client) => client.is_connected(),
        }
    }

    fn send_audio(&self, seq: u32, flags: u8, opus: &[u8]) {
        match self {
            Link::Server(server) => server.broadcast_local_audio(seq, flags, opus),
            Link::Client(client) => client.send_audio(seq, flags, opus),
        }
    }
}

/// Scan the local network for active rumble sessions for `seconds` seconds.
pub fn discover(seconds: u64, running: Arc<AtomicBool>) -> Result<()> {
    let Some(scanner) = rumble_app::LanScanner::start() else {
        bail!(
            "could not bind UDP discovery port {}",
            rumble_app::discovery::DISCOVERY_PORT
        );
    };
    let wait = Duration::from_secs(seconds.max(1));
    println!(
        "Scanning LAN for rumble sessions ({} s) ...",
        wait.as_secs()
    );
    let start = Instant::now();
    while running.load(Ordering::Relaxed) && start.elapsed() < wait {
        thread::sleep(Duration::from_millis(100));
    }
    let found = scanner.discovered();
    if found.is_empty() {
        println!("No active rumble sessions discovered on the LAN.");
    } else {
        println!("Discovered {} session(s):", found.len());
        for s in found {
            let lock = if s.auth_required { " [password]" } else { "" };
            println!("  {} — {} {lock}", s.address(), s.name);
        }
    }
    Ok(())
}

/// Run a dedicated headless relay server requiring no audio hardware.
pub fn serve_headless(bind: &str, password: Option<&str>, running: Arc<AtomicBool>) -> Result<()> {
    let params = session_params();
    let auth_required = password.is_some_and(|p| !p.is_empty());
    let config = ServerConfig {
        password: password.map(str::to_string),
        ..ServerConfig::default()
    };
    let (server, events) = SessionServer::start_headless(bind, params, config)
        .with_context(|| format!("failed to bind {bind}"))?;
    let _announcer =
        rumble_app::LanAnnouncer::start(server.local_addr().port(), auth_required, "relay");

    let join_addr = display_join_addr(server.local_addr());
    println!(
        "Hosting a headless relay on {} (Ctrl-C to stop)",
        server.local_addr()
    );
    println!("Others join with: rumble join {join_addr} --name <name>");

    let start = Instant::now();
    let mut last_report = Instant::now();
    while running.load(Ordering::Relaxed) {
        for event in events.try_iter() {
            report(&event);
        }
        if last_report.elapsed() >= Duration::from_secs(5) {
            let roster = server.roster();
            let names: Vec<&str> = roster.iter().map(|p| p.name.as_str()).collect();
            println!(
                "[{:>4}s] {} connected{}",
                start.elapsed().as_secs(),
                roster.len(),
                if names.is_empty() {
                    String::new()
                } else {
                    format!(" | {}", names.join(", "))
                }
            );
            last_report = Instant::now();
        }
        thread::sleep(Duration::from_millis(50));
    }
    for event in events.try_iter() {
        report(&event);
    }
    drop(server);
    println!("\nStopped headless relay.");
    Ok(())
}

/// Host a session on `opts.addr` and take part in it.
pub fn serve(opts: PartyOpts, running: Arc<AtomicBool>) -> Result<()> {
    validate_opts(&opts)?;
    let params = session_params();
    let devices = resolve_devices(&opts, params.sample_rate)?;

    let mixer = Arc::new(Mixer::new(params));
    let auth_required = opts.password.is_some_and(|p| !p.is_empty());
    let config = ServerConfig {
        password: opts.password.map(str::to_string),
        ..ServerConfig::default()
    };
    let (server, events) =
        SessionServer::start_with_config(opts.addr, opts.name, mixer.clone(), config)
            .with_context(|| format!("failed to bind {}", opts.addr))?;
    let _announcer =
        rumble_app::LanAnnouncer::start(server.local_addr().port(), auth_required, opts.name);

    let join_addr = display_join_addr(server.local_addr());
    println!(
        "Hosting a session on {} (Ctrl-C to stop)",
        server.local_addr()
    );
    println!("Others join with: rumble join {join_addr} --name <name>");
    run(Link::Server(server), events, mixer, devices, opts, running)
}

/// Join the session hosted at `opts.addr`.
pub fn join(opts: PartyOpts, running: Arc<AtomicBool>) -> Result<()> {
    validate_opts(&opts)?;
    let expected = session_params();
    // Resolve local audio devices BEFORE joining so a broken device does not
    // flash a ghost join/leave in everyone's roster.
    let devices = resolve_devices(&opts, expected.sample_rate)?;

    let mixer = Arc::new(Mixer::new(expected));
    println!("Connecting to {} ...", opts.addr);
    let config = ClientConfig {
        password: opts.password.map(str::to_string),
        ..ClientConfig::default()
    };
    let (client, events) =
        SessionClient::connect_with_config(opts.addr, opts.name, mixer.clone(), config)
            .with_context(|| format!("failed to join {}", opts.addr))?;

    let params = client.params();
    if params != mixer.params() {
        bail!(
            "server runs {} Hz with {} ms frames, which this build does not support",
            params.sample_rate,
            params.frame_ms()
        );
    }

    println!(
        "Joined as '{}' (session {}). Ctrl-C to leave.",
        opts.name,
        client.local_id()
    );
    run(Link::Client(client), events, mixer, devices, opts, running)
}

fn validate_opts(opts: &PartyOpts) -> Result<()> {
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
    Ok(())
}

struct ResolvedDevices {
    input: Option<(Device, SupportedStreamConfig)>,
    output: (Device, SupportedStreamConfig),
}

fn resolve_devices(opts: &PartyOpts, target_rate: u32) -> Result<ResolvedDevices> {
    let out_device = audio::resolve_output_device(opts.output)?;
    let out_supported = audio::pick_output_config(&out_device, target_rate)?;

    let input = if opts.listen_only {
        None
    } else {
        match audio::resolve_input_device(opts.input) {
            Ok(dev) => {
                let cfg = audio::pick_input_config(&dev, target_rate)?;
                Some((dev, cfg))
            }
            Err(_) if opts.input.is_none() => {
                eprintln!("note: no microphone found; running in listen-only mode.");
                None
            }
            Err(e) => return Err(e),
        }
    };

    Ok(ResolvedDevices {
        input,
        output: (out_device, out_supported),
    })
}

fn display_join_addr(local: SocketAddr) -> String {
    if local.ip().is_unspecified() {
        if let Some(lan) = rumble_app::devices::detect_lan_ip() {
            return format!("{lan}:{}", local.port());
        }
    }
    local.to_string()
}

fn session_params() -> AudioParams {
    AudioParams {
        sample_rate: audio::OPUS_SAMPLE_RATE,
        channels: 1,
        frame_samples: (audio::OPUS_SAMPLE_RATE / 1000 * FRAME_MS) as u16,
    }
}

#[derive(Default)]
struct Counters {
    sent: AtomicU64,
    bytes: AtomicU64,
    underruns: Arc<AtomicU64>,
    talking: AtomicBool,
}

fn run(
    link: Link,
    events: Receiver<SessionEvent>,
    mixer: Arc<Mixer>,
    devices: ResolvedDevices,
    opts: PartyOpts,
    running: Arc<AtomicBool>,
) -> Result<()> {
    let params = link.params();
    let frame_samples = params.frame_samples as usize;
    let local_id = link.local_id();

    let (out_device, out_supported) = devices.output;
    println!(
        "Output device: {} ({} Hz{})",
        audio::device_name(&out_device),
        out_supported.sample_rate(),
        rate_note(out_supported.sample_rate(), params.sample_rate)
    );

    let counters = Arc::new(Counters::default());
    let link = Arc::new(link);

    let playback = rumble_app::audio::build_mixer_playback_stream(
        &out_device,
        out_supported.config(),
        out_supported.sample_format(),
        out_supported.channels() as usize,
        out_supported.sample_rate(),
        params.sample_rate,
        frame_samples,
        mixer.clone(),
        Some(counters.underruns.clone()),
    )?;
    playback.play().context("failed to start playback")?;

    let (capture, worker) = match devices.input {
        Some((in_device, in_supported)) => {
            println!(
                "Input device : {} ({} Hz{})",
                audio::device_name(&in_device),
                in_supported.sample_rate(),
                rate_note(in_supported.sample_rate(), params.sample_rate)
            );
            println!(
                "Opus         : {} Hz mono, {} ms frames, {} bit/s VBR, complexity {}",
                params.sample_rate,
                params.frame_ms(),
                opts.bitrate,
                opts.complexity
            );

            let gate_active = opts.denoise && opts.vad_threshold > 0.0;
            if opts.vad_threshold > 0.0 && !opts.denoise {
                eprintln!(
                    "note: --vad-threshold requires denoising; gate is disabled (--no-denoise set)."
                );
            }
            let hangover_frames = opts.vad_hangover_ms / params.frame_ms().max(1);
            println!(
                "Voice        : denoise {}, gate {}\n",
                if opts.denoise { "on" } else { "off" },
                if gate_active {
                    format!(
                        ">= {:.2} (hangover {} ms)",
                        opts.vad_threshold,
                        hangover_frames * params.frame_ms()
                    )
                } else {
                    "off".to_string()
                }
            );

            let capture_buffer = Arc::new(AudioBuffer::new(params.sample_rate as usize));
            let capture = rumble_app::audio::build_capture_stream(
                &in_device,
                in_supported.config(),
                in_supported.sample_format(),
                in_supported.channels() as usize,
                in_supported.sample_rate(),
                params.sample_rate,
                opts.input_channel,
                capture_buffer.clone(),
                None,
            )?;
            capture.play().context("failed to start capture")?;

            let worker = {
                let running = running.clone();
                let link = link.clone();
                let counters = counters.clone();
                let bitrate = opts.bitrate;
                let complexity = opts.complexity;
                let denoise = opts.denoise;
                let threshold = opts.vad_threshold;
                let rate = params.sample_rate;
                thread::spawn(move || {
                    let mut encoder = match OpusEncoder::new(rate as i32, 1, Application::Voip) {
                        Ok(e) => e,
                        Err(e) => {
                            eprintln!("failed to create Opus encoder: {e}");
                            running.store(false, Ordering::Relaxed);
                            return;
                        }
                    };
                    encoder.bitrate_bps = bitrate;
                    encoder.complexity = complexity;
                    encoder.use_cbr = false;

                    let mut voice = VoiceProcessor::new(denoise, threshold, hangover_frames);
                    let mut spurt = TalkburstGate::new();
                    let mut frame = vec![0f32; frame_samples];
                    let mut packet = vec![0u8; 4000];
                    let mut seq = 0u32;

                    while running.load(Ordering::Relaxed) {
                        if !capture_buffer.wait_for(frame_samples, Duration::from_millis(50)) {
                            continue;
                        }
                        capture_buffer.pop_into(&mut frame);

                        let verdict = spurt.step(voice.process(&mut frame));
                        counters.talking.store(spurt.is_open(), Ordering::Relaxed);
                        if !verdict.should_send() {
                            continue;
                        }

                        match encoder.encode(&frame, frame_samples, &mut packet) {
                            Ok(bytes) => {
                                link.send_audio(seq, verdict.flags(), &packet[..bytes]);
                                seq = seq.wrapping_add(1);
                                counters.sent.fetch_add(1, Ordering::Relaxed);
                                counters.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
                            }
                            Err(e) => eprintln!("encode error: {e}"),
                        }
                    }
                })
            };
            (Some(capture), Some(worker))
        }
        None => {
            println!("Input device : none (listen-only)\n");
            (None, None)
        }
    };

    let start = Instant::now();
    let mut last_report = Instant::now();
    let mut last_bytes = 0u64;

    while running.load(Ordering::Relaxed) {
        if !link.is_live() {
            break;
        }
        for event in events.try_iter() {
            report(&event);
        }
        if last_report.elapsed() >= Duration::from_secs(1) {
            let dt = last_report.elapsed().as_secs_f64().max(1e-3);
            let bytes = counters.bytes.load(Ordering::Relaxed);
            print_roster(
                start.elapsed().as_secs(),
                &link.roster(),
                local_id,
                &mixer,
                &counters,
                (bytes - last_bytes) as f64 * 8.0 / 1000.0 / dt,
            );
            last_bytes = bytes;
            last_report = Instant::now();
        }
        thread::sleep(Duration::from_millis(50));
    }

    for event in events.try_iter() {
        report(&event);
    }

    running.store(false, Ordering::Relaxed);
    drop(capture);
    drop(playback);
    if let Some(worker) = worker {
        let _ = worker.join();
    }
    drop(link);

    println!(
        "\nStopped. Sent {} packets, {} bytes, {} playback underruns.",
        counters.sent.load(Ordering::Relaxed),
        counters.bytes.load(Ordering::Relaxed),
        counters.underruns.load(Ordering::Relaxed)
    );
    Ok(())
}

fn report(event: &SessionEvent) {
    match event {
        SessionEvent::Joined(p) => println!("  + {} joined (session {})", p.name, p.id),
        SessionEvent::Left(p) => println!("  - {} left (session {})", p.name, p.id),
        SessionEvent::Disconnected { reason } => println!("  ! session ended: {reason}"),
    }
}

fn print_roster(
    elapsed: u64,
    roster: &[Participant],
    local_id: u32,
    mixer: &Mixer,
    counters: &Counters,
    kbps: f64,
) {
    let people: Vec<String> = roster
        .iter()
        .map(|participant| {
            let talking = if participant.id == local_id {
                counters.talking.load(Ordering::Relaxed)
            } else {
                mixer.is_talking(participant.id)
            };
            let marker = if talking { "[*]" } else { "[ ]" };
            let you = if participant.id == local_id {
                " (you)"
            } else {
                ""
            };
            format!("{marker} {}{you}", participant.name)
        })
        .collect();

    println!(
        "[{elapsed:>4}s] {} in session | up {kbps:>5.1} kbit/s | {}",
        roster.len(),
        people.join("  ")
    );
}

fn rate_note(device_rate: u32, pipeline_rate: u32) -> &'static str {
    if device_rate == pipeline_rate {
        ""
    } else {
        ", resampled"
    }
}
