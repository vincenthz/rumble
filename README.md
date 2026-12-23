# rumble

Voice chat over a LAN, encoded with the [Opus](https://opus-codec.org/) codec.
The codec is [`opus-rs`](https://crates.io/crates/opus-rs) — a **pure-Rust**
reimplementation of libopus (no C bindings) — and audio I/O uses
[`cpal`](https://crates.io/crates/cpal).

There are two modes:

- **Multi-party sessions** (`serve` / `join`) — several named participants around
  one relay, with a live roster and an indication of who is talking.
- **One-to-one streams** (`play` / `send`) — forward one machine's microphone to
  one other machine. Simpler, and useful for testing an audio path.

The pipeline runs at **48 kHz mono, 20 ms frames**. Capture is downmixed to mono;
playback fans the mono mix out to the output device's channels.

## Device sample rates

Devices do not all run at 48 kHz — AirPods are 24 kHz, and plenty of hardware is
44.1 kHz — so rates are converted at the device boundary rather than refused.
Capture is brought up to 48 kHz on its way in and the mix is taken down to the
device's rate on its way out, which keeps one rate through the whole pipeline:

- **Opus** works natively at 48 kHz.
- **RNNoise** is only trained for 48 kHz, so denoising and the voice gate would
  misbehave at any other rate.
- The **wire format** stays fixed, so a participant on unusual hardware needs no
  negotiation with anyone else — everybody sends and receives the same 48 kHz
  stream regardless of what their own devices are doing.

Conversion uses a precomputed 256-phase polyphase windowed-sinc kernel whose
cutoff follows the lower of the two rates and whose tap count scales with
`1 / cutoff`, supplying clean interpolation when upsampling and full
anti-aliasing even on steep downsampling ratios (such as 48 kHz → 8 kHz
Bluetooth HFP). A device already at 48 kHz is a true passthrough — no conversion
and no added latency. `serve` and `join` print each device's rate and note when
it is being resampled:

```
Output device: AirPods Pro (24000 Hz, resampled)
Input device : AirPods Pro (24000 Hz, resampled)
```

A device is only rejected if it offers no `f32`, `i16`, `i32`, or `u16` format
at all: a rate can be converted, but an unsupported sample format cannot.

## Crates

```
rumble-core     sans-IO: wire protocol, X25519/ChaCha20-Poly1305 crypto,
                lock-free buffer, mixer, polyphase resampler, voice processing
rumble-proto    transport: encrypted TCP control + UDP audio, client and server
rumble-cli      the `rumble` command (serve/join/discover/send/play/devices)
rumble-app      shared application & audio layer: cpal devices/streams, session
                pipeline, LAN discovery, structured logging, persisted settings
rumble-win      Windows GUI (Win32, native-windows-gui)
rumble-gpui     macOS and Linux GUI (gpui)
```

The two GUIs share everything except the widgets. `rumble-app` holds the whole
running application — it opens the devices, drives the session, and owns the
settings and their config file — and knows nothing about windows. A front-end
renders that state, starts a session, and polls it. That is why there can be two
of them without either one being a port of the other, and why a protocol or audio
change lands in both at once.

Each GUI compiles to a stub `main` on the platform it does not serve, so
`cargo build --workspace` is green everywhere.

## Build

```sh
cargo build --release                  # CLI + Windows GUI (fast)
cargo build --release -p rumble-cli    # just the CLI
cargo build --release -p rumble-gpui   # the macOS/Linux GUI
cargo build --release --workspace      # everything
```

The CLI binary is `target/release/rumble`.

`rumble-gpui` is deliberately **not** in the workspace's `default-members`: gpui
is some 750 crates and a shader build, which is a long first compile to impose on
someone who only wants the CLI. Ask for it by name, or use `--workspace`.

Building it needs a GPU toolchain:

- **macOS** — Metal shaders are compiled at build time. On Xcode 16 and later the
  Metal compiler is a separate download; without it the build stops with
  `cannot execute tool 'metal'`. Install it once with
  `xcodebuild -downloadComponent MetalToolchain`.
- **Linux** — Vulkan, plus the X11 or Wayland development packages.

## Usage

### List audio devices

```sh
rumble devices
```

```
Input devices:
  [0] MacBook Pro Microphone (default)
        default : 48000 Hz, 1 ch, F32
        supports: 48000-48000 Hz, 1 ch, F32
Output devices:
  [0] MacBook Pro Speakers (default)
        default : 48000 Hz, 2 ch, F32
```

### Multi-party session

One participant hosts; the rest join. The host takes part like anyone else — it
has a name, a microphone, and plays what everyone else says.

```sh
# on the machine hosting (takes part in audio)
rumble serve --name vincent
rumble serve --bind 0.0.0.0:4000 --name vincent --password secret --input 0 --output "Speakers"

# or as a dedicated headless relay (no audio hardware needed)
rumble serve --headless --bind 0.0.0.0:4000 --password secret

# discover active sessions on the LAN
rumble discover

# on every other machine (add --listen-only if you have no microphone)
rumble join 192.168.1.10:4000 --name alice --password secret
```

Both print a roster line each second, marking whoever is currently talking with
`[*]`, and log arrivals and departures:

```
  + alice joined (session 2)
[  17s] 2 in session | up  25.4 kbit/s | [*] vincent (you)  [ ] alice
[  18s] 2 in session | up  25.4 kbit/s | [*] vincent (you)  [*] alice
  - alice left (session 2)
```

### One-to-one stream

```sh
# the machine that will play the sound
rumble play --bind 0.0.0.0:4000
rumble play --bind 0.0.0.0:4000 --device "Speakers" --transport udp

# the machine with the microphone
rumble send 192.168.1.10:4000
rumble send 192.168.1.10:4000 --device 0 --bitrate 32000 --transport udp
```

Both sides print the negotiated audio parameters and a live stats line each
second:

```
[   3s] sent    150 pkt |   50.0 pkt/s |   24.1 kbit/s | voice 100% | dropped 0
[   3s] recv    150 pkt |   50.0 pkt/s |   24.1 kbit/s | buffer  82.0 ms | lost 0 | underruns 0
```

`Ctrl-C` stops either side. The receiver keeps waiting and accepts a new stream
after one ends.

## How a session works

The server is a **relay, not a mixer**: it never decodes audio. It forwards each
participant's Opus frames to everyone else and lets the receivers mix, which
keeps its latency and CPU independent of how many people are present, and leaves
per-speaker handling to the clients.

A session has two planes, both on the same port number:

- **Control, over TCP** — the join handshake and roster events. The TCP
  connection *is* the session: while it is up the participant is present, and
  when it closes the participant is gone. That is what makes a departure
  immediate rather than a timeout.
- **Audio, over UDP** — one datagram per Opus frame. Low latency, and no
  head-of-line blocking behind a lost packet.

The handshake (session protocol v4):

```text
client -> server : JOIN         { version, name, client_pub }
server -> client : SERVER_HELLO { server_pub, auth_required }
client -> server : AUTH         { client_proof }
server -> client : AUTH         { server_proof }  (or REJECT { reason })
--- TCP control switches to directional ChaCha20-Poly1305 AEAD ---
server -> client : WELCOME      { session id, audio params, bind_token, audio_key }
server -> client : ROSTER       { everyone already present }
server -> others : JOINED       { the new participant }
```

Every session runs an ephemeral **X25519 + HKDF-SHA256** key exchange (binding
an optional room password into key derivation and mutual constant-time proofs),
encrypting all subsequent TCP control frames and all UDP audio datagrams with
**ChaCha20-Poly1305**. Each peer also receives a random 128-bit `bind_token` to
authenticate its UDP `BIND` datagrams even when multiple peers share a NAT IP.
On departure, `LEFT { session id }` is broadcast to everyone remaining. A server
that turns a client away — version mismatch, wrong password, session full —
sends `REJECT { reason }` and hangs up.

**Keepalive.** Between joins and departures the control channel has nothing to
say, and a silent TCP connection is fragile. The server sends `PING` every 2 s
and clients answer `PONG`, keeping the connection active in both directions.
Both sides detect silent peers: the server drops a client that stops answering
for 15 s, and a client disconnects if the server stops sending probes for 15 s.

**Version skew.** The version travels in `JOIN` and a mismatch is refused during
the handshake with a `REJECT` naming both versions, so two builds that disagree
say so immediately instead of failing in some confusing way once the session is
already up. Unrecognized control message types are skipped rather than treated as
a broken stream, so a newer peer adding messages does not break an older one.

**Session ids.** The server assigns every participant a `u32` id; the host takes
id 1 and clients are numbered from 2 up. Audio datagrams carry the id of whoever
spoke, which is what lets a receiver demultiplex several concurrent speakers. The
server stamps the authoritative id onto each datagram before relaying it, so a
client cannot forge another's id, and it only accepts a UDP endpoint claim from
the address that owns the matching control connection.

**Names** are chosen by the client and sent in `JOIN`. Control characters
(including ANSI escape sequences) are stripped, names are trimmed and capped at
32 bytes of UTF-8, and a blank one falls back to a default.

**Who is talking** is not a protocol message. A source is talking from its first
audio datagram until one arrives with the end-of-talkburst flag set — the sender
marks the frame on which its microphone closes. That gives a receiver an
unambiguous *"they stopped"* rather than a silence it cannot tell from packet
loss, which is what drives the speaker indicator, and it lets the receiver retire
the source and re-prime its jitter buffer immediately. If that final datagram is
itself lost, a short idle sweep closes the spurt instead.

**Mixing.** Opus decoder state is per-stream, so a receiver keeps one decoder and
one jitter buffer per source, running Opus decoding outside the playback lock so
real-time audio callbacks never stall on decoding. Lost frames and underruns
fade smoothly over 1 ms to prevent clicks, persistent clock drift trims excess
latency gently, per-speaker gain/mute and master deafen drain muted buffers
in-pace, and the summed bus is soft-limited rather than hard-clipped.

## Transport: TCP vs UDP

This applies to the one-to-one mode, where both sides must pass the same
`--transport` (default `tcp`). Sessions always use TCP for control and UDP for
audio.

- **`tcp`** — reliable and ordered. Simplest and glitch-free on a LAN, but a
  lost packet stalls everything behind it until it is retransmitted, which adds
  latency on a lossy link.
- **`udp`** — connectionless datagrams, one Opus frame each with a sequence
  number. Lower latency and no head-of-line blocking; lost or reordered frames
  are detected via the sequence numbers. A lost frame is concealed with a short
  silence (this codec does not expose Opus PLC), and late or duplicate frames are
  dropped. The sender transmits whether or not a receiver is listening; the
  receiver follows one sender at a time and returns to waiting after ~2 s of
  silence.

## Noise reduction & voice gate

By default the sender cleans up the microphone before encoding so that ideally
only speech is transmitted:

1. **Noise suppression** — every frame is run through RNNoise
   ([`nnnoiseless`](https://crates.io/crates/nnnoiseless), a pure-Rust port),
   which removes keyboard typing, fans, hum and other background noise while
   preserving voice.
2. **Voice-activity gate** — RNNoise also reports a per-frame voice probability.
   Frames below `--vad-threshold` are not sent at all, so silence and
   typing-only moments cost zero bandwidth. A hangover keeps the stream open
   briefly after you stop talking so word endings are not clipped.

In a session the gate is also what bounds bandwidth: because only one or two
people usually talk at once, a participant's downlink carries that many streams
rather than one per participant.

```sh
# defaults: denoise on, gate at 0.5
rumble join 192.168.1.10:4000 --name alice

# send everything (denoised) without gating
rumble join 192.168.1.10:4000 --name alice --vad-threshold 0

# stricter gate, longer hangover
rumble send 192.168.1.10:4000 --vad-threshold 0.7 --vad-hangover-ms 500

# disable noise processing entirely
rumble send 192.168.1.10:4000 --no-denoise
```

RNNoise reduces keyboard noise well when it is the *only* sound; while you are
also speaking it is attenuated but not perfectly removed. For even stronger
suppression, [DeepFilterNet](https://crates.io/crates/deep_filter) is a heavier
(neural, model-backed) alternative.

## Options

`serve` and `join` share their audio options:

| Option                  | Default | Meaning                                       |
|-------------------------|---------|-----------------------------------------------|
| `--name <name>`         | host/guest | Display name shown to other participants   |
| `--password <secret>`   | none    | Optional room password (or `RUMBLE_PASSWORD`) |
| `--input <sel>`         | default | Input device: index or name substring         |
| `--output <sel>`        | default | Output device: index or name substring        |
| `--listen-only`         | off     | Join or host without opening a microphone     |
| `--input-channel <ch>`  | all     | Extract one 0-based capture channel           |
| `--bitrate <bps>`       | 24000   | Target Opus bitrate (bits/s)                  |
| `--complexity <n>`      | 10      | Opus complexity 0 (fast) – 10 (best)          |
| `--no-denoise`          | off     | Disable RNNoise noise suppression             |
| `--vad-threshold <p>`   | 0.5     | Voice-gate threshold 0.0–1.0 (0 = send all)   |
| `--vad-hangover-ms <ms>`| 300     | Keep sending this long after voice stops      |

`serve` additionally takes `--bind <addr>` (default `0.0.0.0:4000`) and
`--headless` (dedicated relay requiring no audio hardware); `join` takes the
server address as its one positional argument. `rumble discover` listens for
LAN session beacons on UDP port `40001`.

`send`:

| Option                  | Default | Meaning                                       |
|-------------------------|---------|-----------------------------------------------|
| `--device <sel>`        | default | Input device: index or name substring         |
| `--bitrate <bps>`       | 24000   | Target Opus bitrate (bits/s)                  |
| `--frame-ms <ms>`       | 20      | Opus frame size: 10, 20, 40 or 60             |
| `--complexity <n>`      | 10      | Opus complexity 0 (fast) – 10 (best)          |
| `--transport <t>`       | tcp     | `tcp` or `udp` (must match receiver)          |
| `--no-denoise`          | off     | Disable RNNoise noise suppression             |
| `--vad-threshold <p>`   | 0.5     | Voice-gate threshold 0.0–1.0 (0 = send all)   |
| `--vad-hangover-ms <ms>`| 300     | Keep sending this long after voice stops      |

`play`:

| Option              | Default        | Meaning                             |
|---------------------|----------------|-------------------------------------|
| `--bind <addr>`     | `0.0.0.0:4000` | Address to listen on                |
| `--device <sel>`    | default        | Output device: index or name substring |
| `--transport <t>`   | tcp            | `tcp` or `udp` (must match sender)  |

## GUI

There are two, one per platform family, and they behave the same because they
share everything but their widgets (see [Crates](#crates)):

```sh
cargo run -p rumble-win    # Windows — Win32, native-windows-gui
cargo run -p rumble-gpui   # macOS and Linux — gpui
```

`rumble-win` is built on
[`native-windows-gui`](https://docs.rs/native-windows-gui); `rumble-gpui` on
[gpui](https://docs.rs/gpui), the framework Zed is built on, with widgets from
[gpui-component](https://docs.rs/gpui-component). Each is a stub `main` on the
other's platform.

Either speaks the session protocol, either end of it, and shows one of two screens
in the same window depending on whether a session is up.

**Setup**, when idle — everything you configure, and nothing you cannot yet use:

- Your display name (defaulting to `%USERNAME%` / `$USER`), shown to other participants.
- The port to listen on when hosting, and an optional per-session room password.
- Which input and output device to use (with a **Refresh** button for hot-plugged hardware), plus Noise Suppression and Voice-Activity Gate toggles.
- The servers you can connect to (with a row to add one), plus auto-discovered LAN sessions (`rumble-gpui`).
- The global recording hotkey, supporting both Toggle and Push-to-Talk (hold to transmit on macOS/Linux).
- **Connect** joins the selected server asynchronously (without freezing the UI); **Host a session** runs the relay on this machine and takes part in it.

Settings (name, host port, selected devices, audio toggles, servers, and hotkey) persist atomically to whichever of these the platform uses (room passwords are never written to disk):

| Platform | Config file                                          |
|----------|------------------------------------------------------|
| Windows  | `%APPDATA%\rumble\config.toml`                       |
| macOS    | `~/Library/Application Support/rumble/config.toml`   |
| Linux    | `$XDG_CONFIG_HOME/rumble/config.toml`, else `~/.config/rumble/config.toml` |

The file is the same format everywhere. The hotkey used to be stored as a Win32
virtual-key code; it is now stored by name (`key = "R"`), and a config in the old
form is read and migrated the next time it is saved.

**In call**, while connected or hosting — what the session settled on, and the
controls that act on it:

- The address, and the input and output devices actually opened, with their sample
  rates and whether they are being resampled. Read-outs, not controls: the audio
  streams are already open, so a different selection could not take effect until
  the next session.
- The **participant list**, showing everyone present with a 🔊 next to whoever is
  talking, duplicate-name `(#id)` disambiguation, and per-speaker local mute /
  volume controls.
- The big microphone button (and the global hotkey) is the mute toggle (or
  hold-to-talk in Push-to-Talk mode), accompanied by a live mic level meter.
- **Deafen** silences remote playback while keeping jitter buffers drained, and
  **Disconnect** (or **Stop hosting**) ends the session and returns to setup.

### The recording hotkey

The point of this hotkey is to work while rumble is *not* the focused window,
which means grabbing the combination from the whole desktop rather than binding a
key in the window. There is no portable way to do that, so each platform does its
own:

| Platform | How | Works |
|----------|-----|-------|
| Windows  | `RegisterHotKey` | yes |
| macOS    | `RegisterEventHotKey`, via [`global-hotkey`](https://docs.rs/global-hotkey) | yes, and needs no Accessibility permission |
| Linux/X11 | X11 passive grab, via the same crate | yes |
| Linux/Wayland | — | **no** |

Wayland has no protocol letting an ordinary client grab a key system-wide, and the
X11 grab only reaches XWayland clients. Rather than appear to work, the window says
the hotkey is unavailable and explains why; the microphone button still works. A
combination with no modifier is refused on every platform, since a bare key would
be taken from every other application on the machine.

Whichever key is pressed, it flips the same flag the encoder thread reads, so audio
starts and stops immediately; the button's colour catches up on the next refresh.

## Notes

- Sessions use one port number for both planes: TCP for control, UDP for audio.
  Both need to be reachable. LAN discovery beacons use UDP port `40001`.
- A server accepts up to 64 clients, caps concurrent pre-handshake connections,
  and refuses a client whose session protocol version differs from its own.
- On macOS the sender needs microphone permission (granted to the terminal or app
  running it) the first time it captures; see `packaging/macos/Info.plist` (and
  `packaging/macos/Rumble.icns` for `Contents/Resources/`) when packaging
  `rumble-gpui` as a `.app` bundle.
- Devices must offer an `f32`, `i16`, `i32`, or `u16` format. Any sample rate is
  supported via the boundary polyphase resampler (see [Device sample rates](#device-sample-rates)).
- Diagnostics use `tracing`: set `RUST_LOG=info` or `RUST_LOG=debug` for CLI
  output; GUIs write logs to `rumble.log` alongside `config.toml`.
