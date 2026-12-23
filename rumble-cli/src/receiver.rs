//! Receiver: wait for audio from a sender, decode the Opus stream, and play it.

use anyhow::{bail, Context, Result};
use cpal::traits::StreamTrait;
use opus_rs::OpusDecoder;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio;
use crate::stats::{self, Role, Stats};
use crate::Transport;
use rumble_core::buffer::AudioBuffer;
use rumble_core::protocol::{StreamHeader, UdpPacket};
use rumble_proto::recv::{TcpAudioListener, TcpConnection, UdpAudioSocket};

/// Resources backing one playback session, shared by both transports.
struct Playback {
    /// The cpal output stream, kept alive for the session (never `Send`).
    _stream: cpal::Stream,
    buffer: Arc<AudioBuffer>,
    stats: Arc<Stats>,
    active: Arc<AtomicBool>,
    reporter: Option<JoinHandle<()>>,
    rate: u32,
}

impl Playback {
    /// Configure the output device and start playing from a fresh buffer.
    fn start(header: &StreamHeader, device_sel: Option<&str>) -> Result<Self> {
        let rate = header.sample_rate;
        let frame_samples = header.frame_samples as usize;
        if !matches!(rate, 8000 | 12000 | 16000 | 24000 | 48000) {
            bail!("sender sample rate {rate} Hz is not a valid Opus rate");
        }
        if header.channels != 1 {
            bail!(
                "sender channel count {} is not supported (expected mono)",
                header.channels
            );
        }
        let max_frame_samples = (rate * 120 / 1000) as usize;
        if frame_samples == 0 || frame_samples > max_frame_samples {
            bail!("sender frame size {frame_samples} samples is invalid for {rate} Hz");
        }
        println!(
            "Stream       : {} Hz, {} ch, {} samples/frame ({} ms)",
            rate,
            header.channels,
            frame_samples,
            frame_samples as u32 * 1000 / rate
        );

        let device = audio::resolve_output_device(device_sel)?;
        let supported = audio::pick_output_config(&device, rate)?;
        let sample_format = supported.sample_format();
        let out_channels = supported.channels() as usize;
        let device_rate = supported.sample_rate();
        let config: cpal::StreamConfig = supported.config();
        println!("Output device: {}", audio::device_name(&device));
        println!(
            "Playback     : {} Hz, {} ch, {:?}{}\n",
            config.sample_rate,
            out_channels,
            sample_format,
            if device_rate == rate {
                ""
            } else {
                " (resampled)"
            }
        );

        // ~2 seconds of playback buffering; start once ~4 frames are queued.
        let buffer = Arc::new(AudioBuffer::new(rate as usize * 2));
        let stats = Arc::new(Stats::default());
        let started = Arc::new(AtomicBool::new(false));
        let prebuffer = frame_samples * 4;

        let stream = rumble_app::audio::build_buffer_playback_stream(
            &device,
            config,
            sample_format,
            out_channels,
            device_rate,
            rate,
            frame_samples,
            buffer.clone(),
            stats.underruns.clone(),
            started,
            prebuffer,
        )?;
        stream.play().context("failed to start playback")?;

        let active = Arc::new(AtomicBool::new(true));
        let reporter = stats::spawn_reporter(
            stats.clone(),
            Some(buffer.clone()),
            active.clone(),
            Role::Receiver,
            rate,
        );

        Ok(Self {
            _stream: stream,
            buffer,
            stats,
            active,
            reporter: Some(reporter),
            rate,
        })
    }

    fn stop(mut self) {
        self.active.store(false, Ordering::Relaxed);
        if let Some(h) = self.reporter.take() {
            let _ = h.join();
        }
        // `_stream` is dropped here, stopping playback.
    }
}

pub fn run(
    bind: &str,
    device: Option<&str>,
    transport: Transport,
    running: Arc<AtomicBool>,
) -> Result<()> {
    match transport {
        Transport::Tcp => run_tcp(bind, device, &running),
        Transport::Udp => run_udp(bind, device, &running),
    }
}

// ---------------------------------------------------------------------------
// TCP
// ---------------------------------------------------------------------------

fn run_tcp(bind: &str, device: Option<&str>, running: &Arc<AtomicBool>) -> Result<()> {
    let listener =
        TcpAudioListener::bind(bind).with_context(|| format!("failed to bind {bind}"))?;
    println!(
        "Listening on {} over TCP (Ctrl-C to stop) ...",
        listener.local_addr()?
    );

    while running.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok(Some(conn)) => {
                println!("\nConnection from {}", conn.peer());
                if let Err(e) = handle_tcp_connection(conn, device, running) {
                    eprintln!("connection error: {e}");
                }
                if running.load(Ordering::Relaxed) {
                    println!("Connection closed. Waiting for next connection ...");
                }
            }
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn handle_tcp_connection(
    mut conn: TcpConnection,
    device_sel: Option<&str>,
    running: &Arc<AtomicBool>,
) -> Result<()> {
    let header = conn.read_header().context("failed to read stream header")?;
    let frame_samples = header.frame_samples as usize;
    let play = Playback::start(&header, device_sel)?;

    // Decoder thread: read packets, decode, push to the buffer. The shutdown
    // handle unblocks its blocking read when we stop.
    let (mut reader, shutdown) = conn.split().context("failed to split connection")?;
    let dec_running = running.clone();
    let dec_active = play.active.clone();
    let dec_buffer = play.buffer.clone();
    let dec_stats = play.stats.clone();
    let rate = play.rate;
    let worker = thread::spawn(move || {
        let mut decoder = match OpusDecoder::new(rate as i32, 1) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("failed to create Opus decoder: {e}");
                dec_active.store(false, Ordering::Relaxed);
                return;
            }
        };
        let mut pcm = vec![0f32; frame_samples * 6];
        let mut packet = Vec::with_capacity(4000);

        while dec_running.load(Ordering::Relaxed) {
            match reader.read(&mut packet) {
                Ok(_) => match decoder.decode(&packet, frame_samples, &mut pcm) {
                    Ok(samples) => {
                        let samples = samples.min(pcm.len());
                        let dropped = dec_buffer.push_mono(&pcm[..samples]);
                        dec_stats.packets.fetch_add(1, Ordering::Relaxed);
                        dec_stats
                            .bytes
                            .fetch_add(packet.len() as u64, Ordering::Relaxed);
                        if dropped > 0 {
                            dec_stats
                                .dropped
                                .fetch_add(dropped as u64, Ordering::Relaxed);
                        }
                    }
                    Err(e) => eprintln!("decode error: {e}"),
                },
                Err(_) => break, // EOF or socket shut down
            }
        }
        dec_active.store(false, Ordering::Relaxed);
    });

    while running.load(Ordering::Relaxed) && play.active.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(100));
    }

    play.active.store(false, Ordering::Relaxed);
    shutdown.shutdown();
    let _ = worker.join();
    play.stop();
    Ok(())
}

// ---------------------------------------------------------------------------
// UDP
// ---------------------------------------------------------------------------

/// How long without a datagram before we consider the current sender gone.
const UDP_IDLE_TIMEOUT: Duration = Duration::from_secs(2);
/// Cap on silence frames inserted for a single loss burst.
const MAX_CONCEAL_FRAMES: u32 = 50;

fn run_udp(bind: &str, device: Option<&str>, running: &Arc<AtomicBool>) -> Result<()> {
    let socket = UdpAudioSocket::bind(bind).with_context(|| format!("failed to bind {bind}"))?;
    println!(
        "Listening on {} over UDP (Ctrl-C to stop) ...",
        socket.local_addr()?
    );

    let mut recv_buf = vec![0u8; 4096];
    let mut session: Option<UdpSession> = None;

    while running.load(Ordering::Relaxed) {
        // Drop an idle sender's session so a new one can take over cleanly.
        if session
            .as_ref()
            .is_some_and(|s| s.last_activity.elapsed() > UDP_IDLE_TIMEOUT)
        {
            println!("Sender idle; waiting for a new stream ...");
            session.take().unwrap().stop();
        }

        let Some((peer, packet)) = (match socket.recv(&mut recv_buf) {
            Ok(pkt) => pkt,
            Err(e) => {
                if running.load(Ordering::Relaxed) {
                    eprintln!("UDP receive error: {e}");
                    thread::sleep(Duration::from_millis(10));
                }
                continue;
            }
        }) else {
            continue;
        };

        match packet {
            UdpPacket::Hello(header) => match session.as_mut() {
                None => {
                    println!("\nStream from {peer}");
                    match UdpSession::start(&header, device, peer) {
                        Ok(s) => session = Some(s),
                        Err(e) => eprintln!("failed to start playback: {e}"),
                    }
                }
                Some(s) if s.peer == peer => {
                    // Keepalive from the active sender: refresh the idle timer so
                    // gated silence does not tear the session down.
                    s.last_activity = Instant::now();
                }
                Some(_) => {
                    // Follow one sender at a time until it goes idle.
                }
            },
            UdpPacket::Audio { seq, opus } => {
                if let Some(s) = session.as_mut() {
                    if s.peer == peer {
                        s.handle_audio(seq, opus);
                    }
                }
            }
        }
    }

    if let Some(s) = session.take() {
        s.stop();
    }
    Ok(())
}

/// A UDP playback session: one sender's stream, decoded inline on the receive
/// thread and fed to the shared [`Playback`].
struct UdpSession {
    play: Playback,
    peer: SocketAddr,
    decoder: OpusDecoder,
    frame_samples: usize,
    pcm: Vec<f32>,
    silence: Vec<f32>,
    expected_seq: Option<u32>,
    last_activity: Instant,
}

impl UdpSession {
    fn start(header: &StreamHeader, device_sel: Option<&str>, peer: SocketAddr) -> Result<Self> {
        let frame_samples = header.frame_samples as usize;
        let play = Playback::start(header, device_sel)?;
        let decoder = OpusDecoder::new(play.rate as i32, 1).map_err(|e| anyhow::anyhow!(e))?;
        Ok(Self {
            play,
            peer,
            decoder,
            frame_samples,
            pcm: vec![0f32; frame_samples * 6],
            silence: vec![0f32; frame_samples],
            expected_seq: None,
            last_activity: Instant::now(),
        })
    }

    fn handle_audio(&mut self, seq: u32, opus: &[u8]) {
        self.last_activity = Instant::now();
        self.play.stats.packets.fetch_add(1, Ordering::Relaxed);
        self.play
            .stats
            .bytes
            .fetch_add(opus.len() as u64, Ordering::Relaxed);

        match self.expected_seq {
            None => {
                self.decode_push(opus);
            }
            Some(expected) => {
                let diff = seq.wrapping_sub(expected);
                if diff >= 0x8000_0000 {
                    // Behind the expected sequence: a late or duplicate
                    // datagram. Drop it rather than play it out of order.
                    return;
                }
                if diff > 0 {
                    // `diff` datagrams were lost: conceal with silence so the
                    // playout clock stays aligned.
                    let conceal = diff.min(MAX_CONCEAL_FRAMES);
                    for _ in 0..conceal {
                        self.play.buffer.push_mono(&self.silence);
                    }
                    self.play
                        .stats
                        .lost
                        .fetch_add(diff as u64, Ordering::Relaxed);
                }
                self.decode_push(opus);
            }
        }
        self.expected_seq = Some(seq.wrapping_add(1));
    }

    fn decode_push(&mut self, opus: &[u8]) {
        match self.decoder.decode(opus, self.frame_samples, &mut self.pcm) {
            Ok(samples) => {
                let samples = samples.min(self.pcm.len());
                let dropped = self.play.buffer.push_mono(&self.pcm[..samples]);
                if dropped > 0 {
                    self.play
                        .stats
                        .dropped
                        .fetch_add(dropped as u64, Ordering::Relaxed);
                }
            }
            Err(e) => eprintln!("decode error: {e}"),
        }
    }

    fn stop(self) {
        self.play.stop();
    }
}
