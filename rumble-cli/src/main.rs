//! rumble — forward microphone audio from one machine to another over the
//! network, encoded with a pure-Rust Opus codec.

mod audio;
mod party;
mod receiver;
mod sender;
mod stats;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Network transport for the audio stream (defined by the transport crate).
pub use rumble_proto::Transport;

/// Command-line spelling of [`Transport`]. Kept local to the CLI so the
/// transport crate needn't depend on clap; converts via [`From`].
#[derive(Copy, Clone, ValueEnum)]
enum TransportArg {
    Tcp,
    Udp,
}

impl From<TransportArg> for Transport {
    fn from(arg: TransportArg) -> Self {
        match arg {
            TransportArg::Tcp => Transport::Tcp,
            TransportArg::Udp => Transport::Udp,
        }
    }
}

#[derive(Parser)]
#[command(
    name = "rumble",
    version,
    about = "Forward microphone audio between machines using the Opus codec (pure Rust)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

/// Audio and voice-processing options shared by `serve` and `join`, which run
/// the same duplex pipeline.
#[derive(clap::Args)]
struct PartyAudioArgs {
    /// Input device: index from `rumble devices`, or a name substring.
    #[arg(short, long)]
    input: Option<String>,
    /// Output device: index from `rumble devices`, or a name substring.
    #[arg(short, long)]
    output: Option<String>,
    /// Join or host without opening a microphone (receive audio only).
    #[arg(long)]
    listen_only: bool,
    /// Extract one 0-based input channel instead of averaging all capture
    /// channels (useful for multi-channel USB audio interfaces).
    #[arg(long)]
    input_channel: Option<usize>,
    /// Target Opus bitrate in bits/s.
    #[arg(short, long, default_value_t = 24_000)]
    bitrate: i32,
    /// Opus complexity, 0 (fastest) to 10 (best quality).
    #[arg(short, long, default_value_t = 10)]
    complexity: i32,
    /// Disable RNNoise noise suppression (enabled by default).
    #[arg(long)]
    no_denoise: bool,
    /// Voice-activity gate: only send frames whose voice probability is at
    /// least this (0.0-1.0). 0 disables the gate. Requires denoising.
    #[arg(long, default_value_t = 0.5)]
    vad_threshold: f32,
    /// Optional room password (or set `RUMBLE_PASSWORD` in the environment).
    #[arg(long, env = "RUMBLE_PASSWORD")]
    password: Option<String>,
    /// Keep transmitting for this many ms after voice drops (avoids clipping
    /// the ends of words).
    #[arg(long, default_value_t = 300)]
    vad_hangover_ms: u32,
}

impl PartyAudioArgs {
    /// Build the shared options, borrowing from `self` and the given address and
    /// name.
    fn opts<'a>(&'a self, addr: &'a str, name: &'a str) -> party::PartyOpts<'a> {
        party::PartyOpts {
            addr,
            name,
            password: self.password.as_deref(),
            input: self.input.as_deref(),
            output: self.output.as_deref(),
            listen_only: self.listen_only,
            input_channel: self.input_channel,
            bitrate: self.bitrate,
            complexity: self.complexity,
            denoise: !self.no_denoise,
            vad_threshold: self.vad_threshold,
            vad_hangover_ms: self.vad_hangover_ms,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// List audio input/output devices and their supported configs.
    Devices,

    /// Loop captured microphone audio back to the output device through Opus.
    TestMic {
        /// Input device: index from `rumble devices`, or a name substring.
        #[arg(short, long)]
        input: Option<String>,
        /// Output device: index from `rumble devices`, or a name substring.
        #[arg(short, long)]
        output: Option<String>,
        /// Extract one 0-based input channel instead of averaging all capture channels.
        #[arg(long)]
        input_channel: Option<usize>,
        /// Disable RNNoise noise suppression (enabled by default).
        #[arg(long)]
        no_denoise: bool,
        /// Voice-activity gate threshold (0.0 disables the gate).
        #[arg(long, default_value_t = 0.0)]
        vad_threshold: f32,
    },

    /// Scan the local network for active rumble sessions.
    Discover {
        /// How many seconds to listen for LAN beacons.
        #[arg(short, long, default_value_t = 3)]
        seconds: u64,
    },

    /// Host a multi-party session and take part in it (or relay only with `--headless`).
    Serve {
        /// Address to listen on, for both control (TCP) and audio (UDP).
        // No short flag: `-b` belongs to `--bitrate` in the shared audio args.
        #[arg(long, default_value = "0.0.0.0:4000")]
        bind: String,
        /// Display name shown to the other participants.
        #[arg(short, long, default_value = "host")]
        name: String,
        /// Run as a dedicated relay server with no audio hardware required.
        #[arg(long)]
        headless: bool,
        #[command(flatten)]
        audio: PartyAudioArgs,
    },

    /// Join a multi-party session hosted elsewhere.
    Join {
        /// Server address, e.g. 192.168.1.10:4000
        addr: String,
        /// Display name shown to the other participants.
        #[arg(short, long, default_value = "guest")]
        name: String,
        #[command(flatten)]
        audio: PartyAudioArgs,
    },

    /// Wait for a connection and play the audio received from it (the receiver).
    Play {
        /// Address to listen on.
        #[arg(short, long, default_value = "0.0.0.0:4000")]
        bind: String,
        /// Output device: index from `rumble devices`, or a name substring.
        #[arg(short, long)]
        device: Option<String>,
        /// Network transport (must match the sender).
        #[arg(short, long, value_enum, default_value_t = TransportArg::Tcp)]
        transport: TransportArg,
    },

    /// Capture the microphone, encode with Opus, and send it (the sender).
    Send {
        /// Receiver address, e.g. 192.168.1.10:4000
        addr: String,
        /// Input device: index from `rumble devices`, or a name substring.
        #[arg(short, long)]
        device: Option<String>,
        /// Extract one 0-based input channel instead of averaging all capture channels.
        #[arg(long)]
        input_channel: Option<usize>,
        /// Target Opus bitrate in bits/s.
        #[arg(short, long, default_value_t = 24_000)]
        bitrate: i32,
        /// Opus frame size in ms (10, 20, 40 or 60).
        #[arg(short, long, default_value_t = 20)]
        frame_ms: u32,
        /// Opus complexity, 0 (fastest) to 10 (best quality).
        #[arg(short, long, default_value_t = 10)]
        complexity: i32,
        /// Network transport (must match the receiver).
        #[arg(short, long, value_enum, default_value_t = TransportArg::Tcp)]
        transport: TransportArg,
        /// Disable RNNoise noise suppression (enabled by default).
        #[arg(long)]
        no_denoise: bool,
        /// Voice-activity gate: only send frames whose voice probability is at
        /// least this (0.0-1.0). 0 disables the gate. Requires denoising.
        #[arg(long, default_value_t = 0.5)]
        vad_threshold: f32,
        /// Keep transmitting for this many ms after voice drops (avoids
        /// clipping the ends of words).
        #[arg(long, default_value_t = 300)]
        vad_hangover_ms: u32,
    },
}

fn main() -> Result<()> {
    rumble_app::logging::init_cli();
    let cli = Cli::parse();

    let running = Arc::new(AtomicBool::new(true));
    {
        let r = running.clone();
        let _ = ctrlc::set_handler(move || r.store(false, Ordering::Relaxed));
    }

    match cli.cmd {
        Command::Devices => audio::list_devices(),
        Command::TestMic {
            input,
            output,
            input_channel,
            no_denoise,
            vad_threshold,
        } => run_mic_test(
            input.as_deref(),
            output.as_deref(),
            input_channel,
            !no_denoise,
            vad_threshold,
            running,
        ),
        Command::Discover { seconds } => party::discover(seconds, running),
        Command::Serve {
            bind,
            name,
            headless,
            audio,
        } => {
            if headless {
                party::serve_headless(&bind, audio.password.as_deref(), running)
            } else {
                party::serve(audio.opts(&bind, &name), running)
            }
        }
        Command::Join { addr, name, audio } => party::join(audio.opts(&addr, &name), running),
        Command::Play {
            bind,
            device,
            transport,
        } => receiver::run(&bind, device.as_deref(), transport.into(), running),
        Command::Send {
            addr,
            device,
            input_channel,
            bitrate,
            frame_ms,
            complexity,
            transport,
            no_denoise,
            vad_threshold,
            vad_hangover_ms,
        } => sender::run(
            sender::SendOpts {
                addr: &addr,
                device: device.as_deref(),
                input_channel,
                bitrate,
                frame_ms,
                complexity,
                transport: transport.into(),
                denoise: !no_denoise,
                vad_threshold,
                vad_hangover_ms,
            },
            running,
        ),
    }
}

fn run_mic_test(
    input: Option<&str>,
    output: Option<&str>,
    input_channel: Option<usize>,
    denoise: bool,
    vad_threshold: f32,
    running: Arc<AtomicBool>,
) -> Result<()> {
    let options = rumble_app::SessionOptions {
        input_channel,
        denoise,
        vad_threshold: vad_threshold.clamp(0.0, 0.99),
        ..rumble_app::SessionOptions::default()
    };
    let test = rumble_app::MicTest::start(input, output, options)?;
    println!("Input:  {}", test.input_label());
    println!("Output: {}", test.output_label());
    println!("Looping microphone back to output. Press Ctrl+C to stop.");

    while running.load(Ordering::Relaxed) && test.is_live() {
        let filled = ((test.mic_level() * 60.0).min(20.0)).round() as usize;
        let state = if test.is_talking() { "TX" } else { "  " };
        print!(
            "\r[{state}] [{}{}]",
            "#".repeat(filled),
            " ".repeat(20 - filled)
        );
        let _ = std::io::stdout().flush();
        std::thread::sleep(Duration::from_millis(100));
    }
    println!();
    Ok(())
}
