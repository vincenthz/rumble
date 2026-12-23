//! The duplex session pipeline: capture, denoise, encode, and send the
//! microphone while receiving, decoding, mixing, and playing everyone else.
//!
//! A [`Session`] is one live membership, built via [`Session::host`] /
//! [`Session::join`] (or [`Session::host_with_options`] /
//! [`Session::join_with_options`]). Audio devices are resolved *before* joining
//! the network so a missing or unsupported device never causes a ghost join/leave
//! in other participants' rosters. When no microphone is present (or
//! `listen_only` is requested), the session runs cleanly in listen-only mode.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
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
use crate::devices::{self, device_name, PIPELINE_SAMPLE_RATE};
use crate::discovery::LanAnnouncer;

/// Opus frame size in milliseconds.
const FRAME_MS: u32 = 20;
/// Target Opus bitrate (bits/s, VBR).
pub const DEFAULT_BITRATE: i32 = 24_000;
/// Opus complexity (0 fastest … 10 best).
const COMPLEXITY: i32 = 10;

/// The audio configuration this build uses for sessions.
pub fn session_params() -> AudioParams {
    AudioParams {
        sample_rate: PIPELINE_SAMPLE_RATE,
        channels: 1,
        frame_samples: (PIPELINE_SAMPLE_RATE / 1000 * FRAME_MS) as u16,
    }
}

/// Optional settings for hosting or joining a [`Session`].
#[derive(Debug, Clone)]
pub struct SessionOptions {
    /// Optional room password.
    pub password: Option<String>,
    /// Join without opening a microphone.
    pub listen_only: bool,
    /// Optional 0-based input channel index for multi-channel interfaces.
    pub input_channel: Option<usize>,
    /// Enable RNNoise noise suppression (default `true`).
    pub denoise: bool,
    /// Voice-activity gate threshold (`0.0` disables VAD; `0.0..=1.0`).
    pub vad_threshold: f32,
    /// Keep sending this many ms after voice drops when VAD is enabled.
    pub vad_hangover_ms: u32,
    /// Target Opus bitrate in bit/s.
    pub bitrate: i32,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            password: None,
            listen_only: false,
            input_channel: None,
            denoise: true,
            vad_threshold: 0.0,
            vad_hangover_ms: 300,
            bitrate: DEFAULT_BITRATE,
        }
    }
}

/// Which end of the session this process is.
pub enum Link {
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

/// Delay before reopening an invalidated audio stream so CoreAudio/Bluetooth
/// finishes switching profiles (e.g. AirPods A2DP → HFP) before we query the
/// new default format.
const STREAM_REOPEN_SETTLE: Duration = Duration::from_millis(200);
/// Backoff before retrying if reopening an invalidated stream fails while the
/// device is still transitioning.
const STREAM_REOPEN_RETRY: Duration = Duration::from_millis(500);

/// Pre-resolved audio devices validated on the UI/main thread before binding
/// network sockets.
struct ResolvedDevices {
    input_selector: Option<String>,
    output_selector: Option<String>,
    input: Option<(Device, SupportedStreamConfig)>,
    output: (Device, SupportedStreamConfig),
}

impl ResolvedDevices {
    fn open(input: Option<&str>, output: Option<&str>, listen_only: bool) -> Result<Self> {
        let out_device = devices::resolve_output_device(output)?;
        let out_supported = devices::pick_output_config(&out_device, PIPELINE_SAMPLE_RATE)?;

        let in_pair = if listen_only {
            None
        } else {
            match devices::resolve_input_device(input) {
                Ok(dev) => {
                    let cfg = devices::pick_input_config(&dev, PIPELINE_SAMPLE_RATE)?;
                    Some((dev, cfg))
                }
                // If no explicit input device was requested and the machine has
                // no default microphone, degrade gracefully to listen-only.
                Err(_) if input.is_none() => None,
                Err(e) => return Err(e),
            }
        };

        Ok(Self {
            input_selector: input.map(str::to_string),
            output_selector: output.map(str::to_string),
            input: in_pair,
            output: (out_device, out_supported),
        })
    }
}

/// Managed capture + playback streams with automatic recovery when CoreAudio or
/// WASAPI invalidates a stream (for example, when AirPods switch from 48 kHz
/// A2DP to 24/16 kHz HFP after the microphone starts, causing cpal to pause the
/// playback AudioUnit on `kAudioDevicePropertyNominalSampleRate`).
struct AudioStreams {
    playback: Mutex<Option<cpal::Stream>>,
    playback_invalidated: Arc<AtomicBool>,
    playback_retry_after: Mutex<Option<Instant>>,
    output_selector: Option<String>,
    output_label: Mutex<String>,
    mixer: Arc<Mixer>,
    frame_samples: usize,

    has_input: bool,
    capture: Mutex<Option<cpal::Stream>>,
    capture_invalidated: Arc<AtomicBool>,
    capture_retry_after: Mutex<Option<Instant>>,
    input_selector: Option<String>,
    input_label: Mutex<String>,
    capture_buffer: Option<Arc<AudioBuffer>>,
    input_channel: Option<usize>,
}

impl AudioStreams {
    /// Open capture first (so Bluetooth headsets like AirPods start switching
    /// to HFP before playback queries the output rate), then open playback.
    fn start(
        resolved: ResolvedDevices,
        mixer: Arc<Mixer>,
        frame_samples: usize,
        input_channel: Option<usize>,
    ) -> Result<(Self, Option<Arc<AudioBuffer>>)> {
        let ResolvedDevices {
            input_selector,
            output_selector,
            input,
            output: (out_device, initial_out_supported),
        } = resolved;

        let capture_invalidated = Arc::new(AtomicBool::new(false));
        let (has_input, capture, capture_buffer, input_label) = match input {
            Some((in_device, in_supported)) => {
                tracing::info!(
                    device = %device_name(&in_device),
                    rate = in_supported.sample_rate(),
                    channels = in_supported.channels(),
                    format = ?in_supported.sample_format(),
                    "opening capture stream"
                );
                let buffer = Arc::new(AudioBuffer::new(PIPELINE_SAMPLE_RATE as usize));
                let stream = audio::build_capture_stream_monitored(
                    &in_device,
                    in_supported.config(),
                    in_supported.sample_format(),
                    in_supported.channels() as usize,
                    in_supported.sample_rate(),
                    PIPELINE_SAMPLE_RATE,
                    input_channel,
                    buffer.clone(),
                    None,
                    Some(capture_invalidated.clone()),
                )?;
                stream.play().context("failed to start capture")?;
                let label = describe_device(&in_device, in_supported.sample_rate());
                (true, Some(stream), Some(buffer), label)
            }
            None => (false, None, None, "none (listen-only)".to_string()),
        };

        // Re-query the output config after capture has started, in case the
        // device already switched sample rate (e.g. Bluetooth HFP).
        let out_supported = devices::pick_output_config(&out_device, PIPELINE_SAMPLE_RATE)
            .unwrap_or(initial_out_supported);
        tracing::info!(
            device = %device_name(&out_device),
            rate = out_supported.sample_rate(),
            channels = out_supported.channels(),
            format = ?out_supported.sample_format(),
            "opening playback stream"
        );
        let playback_invalidated = Arc::new(AtomicBool::new(false));
        let playback = audio::build_mixer_playback_stream_monitored(
            &out_device,
            out_supported.config(),
            out_supported.sample_format(),
            out_supported.channels() as usize,
            out_supported.sample_rate(),
            PIPELINE_SAMPLE_RATE,
            frame_samples,
            mixer.clone(),
            None,
            Some(playback_invalidated.clone()),
        )?;
        playback.play().context("failed to start playback")?;
        let output_label = describe_device(&out_device, out_supported.sample_rate());

        let streams = Self {
            playback: Mutex::new(Some(playback)),
            playback_invalidated,
            playback_retry_after: Mutex::new(None),
            output_selector,
            output_label: Mutex::new(output_label),
            mixer,
            frame_samples,
            has_input,
            capture: Mutex::new(capture),
            capture_invalidated,
            capture_retry_after: Mutex::new(None),
            input_selector,
            input_label: Mutex::new(input_label),
            capture_buffer: capture_buffer.clone(),
            input_channel,
        };
        Ok((streams, capture_buffer))
    }

    fn input_label(&self) -> String {
        self.input_label.lock().unwrap().clone()
    }

    fn output_label(&self) -> String {
        self.output_label.lock().unwrap().clone()
    }

    fn has_input(&self) -> bool {
        self.has_input
    }

    /// Reopen playback or capture if cpal reported an invalidation/rate change.
    /// Fast-paths to two atomic loads when both streams are healthy.
    fn poll(&self) {
        if self.playback_invalidated.load(Ordering::Acquire) {
            self.recover_playback();
        }
        if self.has_input && self.capture_invalidated.load(Ordering::Acquire) {
            self.recover_capture();
        }
    }

    fn recover_playback(&self) {
        let now = Instant::now();
        {
            let mut retry = self.playback_retry_after.lock().unwrap();
            match *retry {
                None => {
                    // Drop the paused stream first and give CoreAudio/Bluetooth a
                    // moment to finish its profile/rate switch before reopening.
                    *self.playback.lock().unwrap() = None;
                    *retry = Some(now + STREAM_REOPEN_SETTLE);
                    return;
                }
                Some(when) if now < when => return,
                Some(_) => {}
            }
        }

        // Clear the flag before opening so any subsequent invalidation on the
        // new stream is observed.
        self.playback_invalidated.store(false, Ordering::Release);
        match self.open_playback_stream() {
            Ok((stream, label)) => {
                *self.playback.lock().unwrap() = Some(stream);
                *self.output_label.lock().unwrap() = label;
                *self.playback_retry_after.lock().unwrap() = None;
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to reopen playback stream; will retry");
                self.playback_invalidated.store(true, Ordering::Release);
                *self.playback_retry_after.lock().unwrap() = Some(now + STREAM_REOPEN_RETRY);
            }
        }
    }

    fn open_playback_stream(&self) -> Result<(cpal::Stream, String)> {
        let device = devices::resolve_output_device(self.output_selector.as_deref())?;
        let supported = devices::pick_output_config(&device, PIPELINE_SAMPLE_RATE)?;
        tracing::info!(
            device = %device_name(&device),
            rate = supported.sample_rate(),
            channels = supported.channels(),
            format = ?supported.sample_format(),
            "reopening playback stream"
        );
        let stream = audio::build_mixer_playback_stream_monitored(
            &device,
            supported.config(),
            supported.sample_format(),
            supported.channels() as usize,
            supported.sample_rate(),
            PIPELINE_SAMPLE_RATE,
            self.frame_samples,
            self.mixer.clone(),
            None,
            Some(self.playback_invalidated.clone()),
        )?;
        stream.play().context("failed to restart playback")?;
        let label = describe_device(&device, supported.sample_rate());
        Ok((stream, label))
    }

    fn recover_capture(&self) {
        let Some(buffer) = &self.capture_buffer else {
            return;
        };
        let now = Instant::now();
        {
            let mut retry = self.capture_retry_after.lock().unwrap();
            match *retry {
                None => {
                    *self.capture.lock().unwrap() = None;
                    *retry = Some(now + STREAM_REOPEN_SETTLE);
                    return;
                }
                Some(when) if now < when => return,
                Some(_) => {}
            }
        }

        self.capture_invalidated.store(false, Ordering::Release);
        match self.open_capture_stream(buffer.clone()) {
            Ok((stream, label)) => {
                *self.capture.lock().unwrap() = Some(stream);
                *self.input_label.lock().unwrap() = label;
                *self.capture_retry_after.lock().unwrap() = None;
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to reopen capture stream; will retry");
                self.capture_invalidated.store(true, Ordering::Release);
                *self.capture_retry_after.lock().unwrap() = Some(now + STREAM_REOPEN_RETRY);
            }
        }
    }

    fn open_capture_stream(&self, buffer: Arc<AudioBuffer>) -> Result<(cpal::Stream, String)> {
        let device = devices::resolve_input_device(self.input_selector.as_deref())?;
        let supported = devices::pick_input_config(&device, PIPELINE_SAMPLE_RATE)?;
        tracing::info!(
            device = %device_name(&device),
            rate = supported.sample_rate(),
            channels = supported.channels(),
            format = ?supported.sample_format(),
            "reopening capture stream"
        );
        let stream = audio::build_capture_stream_monitored(
            &device,
            supported.config(),
            supported.sample_format(),
            supported.channels() as usize,
            supported.sample_rate(),
            PIPELINE_SAMPLE_RATE,
            self.input_channel,
            buffer,
            None,
            Some(self.capture_invalidated.clone()),
        )?;
        stream.play().context("failed to restart capture")?;
        let label = describe_device(&device, supported.sample_rate());
        Ok((stream, label))
    }
}

/// A network-connected session handle that is `Send` and can be created on a
/// background thread before attaching `!Send` cpal streams on the UI thread.
pub struct ConnectedLink {
    link: Link,
    events: Receiver<SessionEvent>,
    mixer: Arc<Mixer>,
    label: String,
    announcer: Option<LanAnnouncer>,
}

impl ConnectedLink {
    /// Connect to a remote server on any thread (blocking TCP handshake +
    /// X25519 key exchange).
    pub fn connect(addr: &str, name: &str, password: Option<String>) -> Result<Self> {
        let mixer = Arc::new(Mixer::new(session_params()));
        let config = ClientConfig {
            password,
            ..ClientConfig::default()
        };
        let (client, events) =
            SessionClient::connect_with_config(addr, name, mixer.clone(), config)
                .with_context(|| format!("failed to join {addr}"))?;

        if client.params() != mixer.params() {
            bail!(
                "the server runs {} Hz with {} ms frames, which this build does not support",
                client.params().sample_rate,
                client.params().frame_ms()
            );
        }

        Ok(Self {
            link: Link::Client(client),
            events,
            mixer,
            label: format!("connected to {addr}"),
            announcer: None,
        })
    }

    /// Start hosting a session on `port` on any thread.
    pub fn host(port: u16, name: &str, password: Option<String>) -> Result<Self> {
        let mixer = Arc::new(Mixer::new(session_params()));
        let bind = format!("0.0.0.0:{port}");
        let auth_required = password.as_deref().is_some_and(|p| !p.is_empty());
        let config = ServerConfig {
            password,
            ..ServerConfig::default()
        };
        let (server, events) = SessionServer::start_with_config(&bind, name, mixer.clone(), config)
            .with_context(|| format!("failed to host a session on {bind}"))?;
        let actual_port = server.local_addr().port();
        let announcer = LanAnnouncer::start(actual_port, auth_required, name);
        let label = match devices::detect_lan_ip() {
            Some(ip) => format!("hosting on {ip}:{actual_port}"),
            None => format!("hosting on port {actual_port}"),
        };
        Ok(Self {
            link: Link::Server(server),
            events,
            mixer,
            label,
            announcer,
        })
    }
}

/// One row of the participant list, ready to render.
pub struct RosterEntry {
    pub id: u32,
    pub name: String,
    /// Whether this participant is currently talking.
    pub talking: bool,
    /// Whether this row is the local user.
    pub is_you: bool,
    /// Local mute state for remote participants (`false` for yourself).
    pub muted: bool,
    /// Local playback gain (`0.0..=2.0`, `1.0` for yourself).
    pub gain: f32,
}

/// One live session, hosted or joined.
pub struct Session {
    streams: AudioStreams,
    /// Shared with the encoder thread.
    link: Arc<Link>,
    mixer: Arc<Mixer>,
    running: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    events: Receiver<SessionEvent>,
    /// Whether our own talk spurt is open.
    local_talking: Arc<AtomicBool>,
    /// Last captured RMS mic level (`f32::to_bits`), `0.0..=1.0`.
    mic_level: Arc<AtomicU32>,
    /// What to show as the session's address in the window.
    label: String,
    /// Keeps LAN discovery beacons broadcasting while hosting.
    _announcer: Option<LanAnnouncer>,
}

impl Session {
    /// Host a session on `port` and take part in it (default options).
    pub fn host(
        input: Option<&str>,
        output: Option<&str>,
        port: u16,
        name: &str,
        transmit: Arc<AtomicBool>,
    ) -> Result<Self> {
        Self::host_with_options(
            input,
            output,
            port,
            name,
            transmit,
            SessionOptions::default(),
        )
    }

    /// Host a session on `port` with explicit [`SessionOptions`].
    pub fn host_with_options(
        input: Option<&str>,
        output: Option<&str>,
        port: u16,
        name: &str,
        transmit: Arc<AtomicBool>,
        options: SessionOptions,
    ) -> Result<Self> {
        // Resolve audio devices BEFORE binding the network port so a broken
        // device never starts/tears down a server.
        let resolved = ResolvedDevices::open(input, output, options.listen_only)?;
        let connected = ConnectedLink::host(port, name, options.password.clone())?;
        Self::attach(connected, resolved, transmit, options)
    }

    /// Join the session hosted at `addr` (default options).
    pub fn join(
        input: Option<&str>,
        output: Option<&str>,
        addr: &str,
        name: &str,
        transmit: Arc<AtomicBool>,
    ) -> Result<Self> {
        Self::join_with_options(
            input,
            output,
            addr,
            name,
            transmit,
            SessionOptions::default(),
        )
    }

    /// Join the session hosted at `addr` with explicit [`SessionOptions`].
    pub fn join_with_options(
        input: Option<&str>,
        output: Option<&str>,
        addr: &str,
        name: &str,
        transmit: Arc<AtomicBool>,
        options: SessionOptions,
    ) -> Result<Self> {
        // Resolve audio devices BEFORE joining so a broken mic/speaker does not
        // flash a ghost join/leave in every other participant's roster.
        let resolved = ResolvedDevices::open(input, output, options.listen_only)?;
        let connected = ConnectedLink::connect(addr, name, options.password.clone())?;
        Self::attach(connected, resolved, transmit, options)
    }

    /// Attach audio streams on the calling thread to an already-connected
    /// [`ConnectedLink`] (enables off-thread TCP connect in GUIs).
    pub fn attach_connected(
        connected: ConnectedLink,
        input: Option<&str>,
        output: Option<&str>,
        transmit: Arc<AtomicBool>,
        options: SessionOptions,
    ) -> Result<Self> {
        let resolved = ResolvedDevices::open(input, output, options.listen_only)?;
        Self::attach(connected, resolved, transmit, options)
    }

    /// Wire the audio streams around an established link and start the pipeline.
    fn attach(
        connected: ConnectedLink,
        resolved: ResolvedDevices,
        transmit: Arc<AtomicBool>,
        options: SessionOptions,
    ) -> Result<Self> {
        let ConnectedLink {
            link,
            events,
            mixer,
            label,
            announcer,
        } = connected;
        let params = mixer.params();
        let frame_samples = params.frame_samples as usize;

        let (streams, capture_buffer) = AudioStreams::start(
            resolved,
            mixer.clone(),
            frame_samples,
            options.input_channel,
        )?;

        let link = Arc::new(link);
        let running = Arc::new(AtomicBool::new(true));
        let local_talking = Arc::new(AtomicBool::new(false));
        let mic_level = Arc::new(AtomicU32::new(0.0f32.to_bits()));

        let worker = capture_buffer.map(|capture_buffer| {
            spawn_encoder_worker(
                capture_buffer,
                running.clone(),
                link.clone(),
                transmit,
                local_talking.clone(),
                mic_level.clone(),
                frame_samples,
                params.frame_ms(),
                options,
            )
        });

        Ok(Self {
            streams,
            link,
            mixer,
            running,
            worker,
            events,
            local_talking,
            mic_level,
            label,
            _announcer: announcer,
        })
    }

    /// What to show as the session's address.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The capture device in use, with its rate and whether it is being resampled.
    pub fn input_label(&self) -> String {
        self.streams.input_label()
    }

    /// The playback device in use.
    pub fn output_label(&self) -> String {
        self.streams.output_label()
    }

    /// Whether a microphone capture stream is open (`false` in listen-only mode).
    pub fn has_input(&self) -> bool {
        self.streams.has_input()
    }

    /// Direct handle to the session [`Mixer`] for per-speaker volume/mute and deafen.
    pub fn mixer(&self) -> &Arc<Mixer> {
        &self.mixer
    }

    /// Most recent captured microphone RMS level (`0.0..=1.0`).
    pub fn mic_level(&self) -> f32 {
        f32::from_bits(self.mic_level.load(Ordering::Relaxed))
    }

    /// Whether the session is still up. Goes false when the host disappears or
    /// the local audio worker fails. Also recovers any invalidated audio stream
    /// (e.g. Bluetooth A2DP → HFP rate changes on macOS).
    pub fn is_live(&self) -> bool {
        self.streams.poll();
        self.running.load(Ordering::Relaxed) && self.link.is_live()
    }

    /// Everyone in the session, ready to render, ordered by session id.
    pub fn roster(&self) -> Vec<RosterEntry> {
        let local_id = self.link.local_id();
        let local_talking = self.local_talking.load(Ordering::Relaxed);
        self.link
            .roster()
            .into_iter()
            .map(|participant| {
                let is_you = participant.id == local_id;
                RosterEntry {
                    id: participant.id,
                    name: participant.name,
                    talking: if is_you {
                        local_talking
                    } else {
                        self.mixer.is_talking(participant.id)
                    },
                    is_you,
                    muted: if is_you {
                        false
                    } else {
                        self.mixer.is_source_muted(participant.id)
                    },
                    gain: if is_you {
                        1.0
                    } else {
                        self.mixer.source_gain(participant.id)
                    },
                }
            })
            .collect()
    }

    /// Take whatever membership changes have arrived since the last call.
    pub fn drain_events(&self) -> Vec<SessionEvent> {
        self.events.try_iter().collect()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Local microphone-to-speaker loopback test.
///
/// Runs captured audio through the exact same pipeline as a live [`Session`] —
/// resample, RNNoise/VAD [`VoiceProcessor`], [`TalkburstGate`], Opus encode,
/// Opus decode in [`Mixer`], and playback — without touching the network.
pub struct MicTest {
    streams: AudioStreams,
    running: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    talking: Arc<AtomicBool>,
    mic_level: Arc<AtomicU32>,
}

impl MicTest {
    /// Open `input` and `output` and loop captured audio back through Opus and
    /// the mixer until this handle is dropped.
    pub fn start(
        input: Option<&str>,
        output: Option<&str>,
        options: SessionOptions,
    ) -> Result<Self> {
        let in_device = devices::resolve_input_device(input)?;
        let in_supported = devices::pick_input_config(&in_device, PIPELINE_SAMPLE_RATE)?;
        let out_device = devices::resolve_output_device(output)?;
        let out_supported = devices::pick_output_config(&out_device, PIPELINE_SAMPLE_RATE)?;

        let resolved = ResolvedDevices {
            input_selector: input.map(str::to_string),
            output_selector: output.map(str::to_string),
            input: Some((in_device, in_supported)),
            output: (out_device, out_supported),
        };

        let params = session_params();
        let frame_samples = params.frame_samples as usize;
        let mixer = Arc::new(Mixer::new(params));

        let (streams, capture_buffer) = AudioStreams::start(
            resolved,
            mixer.clone(),
            frame_samples,
            options.input_channel,
        )?;
        let capture_buffer = capture_buffer.expect("MicTest always opens capture");

        let running = Arc::new(AtomicBool::new(true));
        let talking = Arc::new(AtomicBool::new(false));
        let mic_level = Arc::new(AtomicU32::new(0.0f32.to_bits()));

        let worker = spawn_loopback_worker(
            capture_buffer,
            running.clone(),
            mixer,
            talking.clone(),
            mic_level.clone(),
            frame_samples,
            params.frame_ms(),
            options,
        );

        Ok(Self {
            streams,
            running,
            worker: Some(worker),
            talking,
            mic_level,
        })
    }

    /// Capture device in use.
    pub fn input_label(&self) -> String {
        self.streams.input_label()
    }

    /// Playback device in use.
    pub fn output_label(&self) -> String {
        self.streams.output_label()
    }

    /// Most recent captured microphone RMS level (`0.0..=1.0`).
    pub fn mic_level(&self) -> f32 {
        f32::from_bits(self.mic_level.load(Ordering::Relaxed))
    }

    /// Whether the voice gate is currently passing audio to playback.
    pub fn is_talking(&self) -> bool {
        self.talking.load(Ordering::Relaxed)
    }

    /// Whether the loopback worker thread is still running. Also recovers any
    /// invalidated audio stream (e.g. Bluetooth A2DP → HFP rate changes).
    pub fn is_live(&self) -> bool {
        self.streams.poll();
        self.running.load(Ordering::Relaxed)
    }
}

impl Drop for MicTest {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_loopback_worker(
    capture_buffer: Arc<AudioBuffer>,
    running: Arc<AtomicBool>,
    mixer: Arc<Mixer>,
    talking: Arc<AtomicBool>,
    mic_level: Arc<AtomicU32>,
    frame_samples: usize,
    frame_ms: u32,
    options: SessionOptions,
) -> JoinHandle<()> {
    const LOOPBACK_SRC_ID: u32 = 1;
    thread::spawn(move || {
        let mut encoder = match OpusEncoder::new(PIPELINE_SAMPLE_RATE as i32, 1, Application::Voip)
        {
            Ok(e) => e,
            Err(e) => {
                tracing::error!(error = %e, "failed to create Opus encoder for mic test");
                running.store(false, Ordering::Relaxed);
                return;
            }
        };
        encoder.bitrate_bps = options.bitrate.clamp(6_000, 510_000);
        encoder.complexity = COMPLEXITY;
        encoder.use_cbr = false;

        let hangover_frames = options.vad_hangover_ms / frame_ms.max(1);
        let mut voice =
            VoiceProcessor::new(options.denoise, options.vad_threshold, hangover_frames);
        let mut spurt = TalkburstGate::new();
        let mut frame = vec![0f32; frame_samples];
        let mut packet = vec![0u8; 4000];
        let mut seq = 0u32;

        while running.load(Ordering::Relaxed) {
            if !capture_buffer.wait_for(frame_samples, Duration::from_millis(50)) {
                continue;
            }
            capture_buffer.pop_into(&mut frame);

            let voice_active = voice.process(&mut frame);
            mic_level.store(voice.last_level().to_bits(), Ordering::Relaxed);

            let verdict = spurt.step(voice_active);
            talking.store(spurt.is_open(), Ordering::Relaxed);
            if !verdict.should_send() {
                continue;
            }

            match encoder.encode(&frame, frame_samples, &mut packet) {
                Ok(bytes) => {
                    if let Err(e) =
                        mixer.push_audio(LOOPBACK_SRC_ID, seq, verdict.flags(), &packet[..bytes])
                    {
                        tracing::warn!(error = %e, "mic test decode error");
                    }
                    seq = seq.wrapping_add(1);
                }
                Err(e) => tracing::warn!(error = %e, "mic test encode error"),
            }
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn spawn_encoder_worker(
    capture_buffer: Arc<AudioBuffer>,
    running: Arc<AtomicBool>,
    link: Arc<Link>,
    transmit: Arc<AtomicBool>,
    local_talking: Arc<AtomicBool>,
    mic_level: Arc<AtomicU32>,
    frame_samples: usize,
    frame_ms: u32,
    options: SessionOptions,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut encoder = match OpusEncoder::new(PIPELINE_SAMPLE_RATE as i32, 1, Application::Voip)
        {
            Ok(e) => e,
            Err(e) => {
                tracing::error!(error = %e, "failed to create Opus encoder");
                running.store(false, Ordering::Relaxed);
                return;
            }
        };
        encoder.bitrate_bps = options.bitrate.clamp(6_000, 510_000);
        encoder.complexity = COMPLEXITY;
        encoder.use_cbr = false;

        let hangover_frames = options.vad_hangover_ms / frame_ms.max(1);
        let mut voice =
            VoiceProcessor::new(options.denoise, options.vad_threshold, hangover_frames);
        let mut spurt = TalkburstGate::new();
        let mut frame = vec![0f32; frame_samples];
        let mut packet = vec![0u8; 4000];
        let mut seq = 0u32;

        while running.load(Ordering::Relaxed) {
            if !capture_buffer.wait_for(frame_samples, Duration::from_millis(50)) {
                continue;
            }
            capture_buffer.pop_into(&mut frame);

            let mic_open = transmit.load(Ordering::Relaxed);
            // Only burn RNNoise CPU when unmuted or closing a live talk spurt;
            // still update the RMS meter cheaply while muted if needed.
            let voice_active = if mic_open || spurt.is_open() {
                let active = voice.process(&mut frame);
                mic_level.store(voice.last_level().to_bits(), Ordering::Relaxed);
                active
            } else {
                mic_level.store(
                    rumble_core::voice::rms_level(&frame).to_bits(),
                    Ordering::Relaxed,
                );
                false
            };

            let verdict = spurt.step(mic_open && voice_active);
            local_talking.store(spurt.is_open(), Ordering::Relaxed);
            if !verdict.should_send() {
                continue;
            }

            match encoder.encode(&frame, frame_samples, &mut packet) {
                Ok(bytes) => {
                    link.send_audio(seq, verdict.flags(), &packet[..bytes]);
                    seq = seq.wrapping_add(1);
                }
                Err(e) => tracing::warn!(error = %e, "encode error"),
            }
        }
    })
}

/// `Name (48000 Hz)`, noting when the device's rate is being converted.
fn describe_device(device: &Device, rate: u32) -> String {
    let converted = if rate == PIPELINE_SAMPLE_RATE {
        ""
    } else {
        ", resampled"
    };
    format!("{} ({rate} Hz{converted})", device_name(device))
}
