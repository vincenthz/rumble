//! Audio device enumeration, config selection, and LAN IP discovery via cpal.
//!
//! Shared by both `rumble-cli` and the GUIs (`rumble-win`, `rumble-gpui`) so
//! device discovery behavior — including the WASAPI headset-mic workaround and
//! multi-format (`F32`, `I16`, `I32`, `U16`) support — stays identical
//! everywhere.

use std::net::{IpAddr, UdpSocket};

use anyhow::{anyhow, bail, Result};
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{Device, SampleFormat, SupportedStreamConfig};

/// Opus works natively at 48 kHz; the whole pipeline runs there, mono.
pub const PIPELINE_SAMPLE_RATE: u32 = 48_000;

/// Sample formats we can convert to and from `f32`, in order of preference.
pub const PREFERRED_FORMATS: [SampleFormat; 4] = [
    SampleFormat::F32,
    SampleFormat::I16,
    SampleFormat::I32,
    SampleFormat::U16,
];

/// Best-effort human-readable name for a device.
pub fn device_name(dev: &Device) -> String {
    dev.description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "<unknown>".into())
}

/// Whether `dev` can be used for capture. Checks the default-config path as well
/// as the supported-configs path, since on WASAPI headset mics may report one
/// without the other.
fn supports_input(dev: &Device) -> bool {
    dev.default_input_config().is_ok()
        || dev
            .supported_input_configs()
            .map(|mut cfgs| cfgs.next().is_some())
            .unwrap_or(false)
}

/// Whether `dev` can be used for playback. See [`supports_input`].
fn supports_output(dev: &Device) -> bool {
    dev.default_output_config().is_ok()
        || dev
            .supported_output_configs()
            .map(|mut cfgs| cfgs.next().is_some())
            .unwrap_or(false)
}

/// All active input-capable devices.
pub fn input_devices() -> Vec<Device> {
    devices_where(supports_input)
}

/// All active output-capable devices.
pub fn output_devices() -> Vec<Device> {
    devices_where(supports_output)
}

/// Names of all input devices (deduplicated, order preserved).
pub fn input_device_names() -> Vec<String> {
    dedup(input_devices().iter().map(device_name).collect())
}

/// Names of all output devices (deduplicated, order preserved).
pub fn output_device_names() -> Vec<String> {
    dedup(output_devices().iter().map(device_name).collect())
}

/// Which row a capture selector should start on, given the names it is showing.
pub fn default_input_row(names: &[String]) -> Option<usize> {
    row_for(names, cpal::default_host().default_input_device())
}

/// Which row a playback selector should start on.
pub fn default_output_row(names: &[String]) -> Option<usize> {
    row_for(names, cpal::default_host().default_output_device())
}

/// Resolve an input device from an optional selector (exact name, numeric index,
/// or case-insensitive substring).
pub fn resolve_input_device(selector: Option<&str>) -> Result<Device> {
    let default = cpal::default_host().default_input_device();
    resolve(default, input_devices(), selector, "input")
}

/// Resolve an output device from an optional selector (exact name, numeric
/// index, or case-insensitive substring).
pub fn resolve_output_device(selector: Option<&str>) -> Result<Device> {
    let default = cpal::default_host().default_output_device();
    resolve(default, output_devices(), selector, "output")
}

/// Pick an input stream config, preferring the device's live default config
/// whenever its sample format is convertible (`F32`, `I16`, `I32`, `U16`).
///
/// Keeping the device's current sample rate avoids forcing hardware clock
/// switches on CoreAudio (which disrupts Bluetooth A2DP/HFP profiles like
/// AirPods and invalidates active streams); `CaptureConvert` resamples to
/// [`PIPELINE_SAMPLE_RATE`] transparently.
pub fn pick_input_config(device: &Device, target: u32) -> Result<SupportedStreamConfig> {
    pick_config(device, target, true)
}

/// Pick an output stream config, preferring the device's live default config.
/// See [`pick_input_config`].
pub fn pick_output_config(device: &Device, target: u32) -> Result<SupportedStreamConfig> {
    pick_config(device, target, false)
}

/// Best-effort discovery of this machine's primary non-loopback LAN IP address
/// (without sending any packets). Useful for showing others what address to
/// connect to when hosting on `0.0.0.0`.
pub fn detect_lan_ip() -> Option<IpAddr> {
    // Connecting a UDP socket to a routable address asks the OS routing table
    // which local interface would be used without transmitting anything.
    for probe in ["192.0.2.1:80", "10.255.255.1:80", "8.8.8.8:80"] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(probe).is_ok() {
                if let Ok(local) = sock.local_addr() {
                    if !local.ip().is_loopback() && !local.ip().is_unspecified() {
                        return Some(local.ip());
                    }
                }
            }
        }
    }
    None
}

fn resolve(
    default: Option<Device>,
    devices: Vec<Device>,
    selector: Option<&str>,
    kind: &str,
) -> Result<Device> {
    match selector {
        None => default.ok_or_else(|| anyhow!("no default {kind} device found")),
        Some(sel) => {
            // 1. Exact name match first so a GUI selection like "AirPods Pro"
            // never accidentally matches "AirPods Pro Hands-Free".
            if let Some(pos) = devices.iter().position(|d| device_name(d) == sel) {
                return Ok(devices.into_iter().nth(pos).unwrap());
            }
            // 2. Numeric index from `rumble devices`.
            if let Ok(idx) = sel.parse::<usize>() {
                return devices
                    .into_iter()
                    .nth(idx)
                    .ok_or_else(|| anyhow!("{kind} device index {idx} out of range"));
            }
            // 3. Case-insensitive substring fallback.
            let needle = sel.to_lowercase();
            devices
                .into_iter()
                .find(|d| device_name(d).to_lowercase().contains(&needle))
                .ok_or_else(|| anyhow!("no {kind} device matching '{sel}'"))
        }
    }
}

fn pick_config(device: &Device, target: u32, input: bool) -> Result<SupportedStreamConfig> {
    let default = if input {
        device.default_input_config()
    } else {
        device.default_output_config()
    };
    // Prefer the device's current live format whenever we can convert its
    // sample type: changing a hardware sample rate on CoreAudio fights
    // Bluetooth HFP/A2DP devices (like AirPods) and invalidates sibling streams,
    // while our polyphase resampler handles arbitrary device rates cleanly.
    if let Ok(cfg) = &default {
        if PREFERRED_FORMATS.contains(&cfg.sample_format()) {
            return Ok(*cfg);
        }
    }

    let preferred_rate = default
        .as_ref()
        .map(SupportedStreamConfig::sample_rate)
        .unwrap_or(target);

    let ranges: Vec<_> = if input {
        device
            .supported_input_configs()
            .map(|it| it.collect())
            .unwrap_or_default()
    } else {
        device
            .supported_output_configs()
            .map(|it| it.collect())
            .unwrap_or_default()
    };
    for fmt in PREFERRED_FORMATS {
        let mut best: Option<(u32, SupportedStreamConfig)> = None;
        for r in ranges.iter().filter(|r| r.sample_format() == fmt) {
            let rate = preferred_rate.clamp(r.min_sample_rate(), r.max_sample_rate());
            let distance = rate.abs_diff(preferred_rate);
            if best.as_ref().is_none_or(|(best, _)| distance < *best) {
                best = Some((distance, (*r).with_sample_rate(rate)));
            }
        }
        if let Some((_, cfg)) = best {
            return Ok(cfg);
        }
    }

    let kind = if input { "input" } else { "output" };
    let name = device_name(device);
    bail!("{kind} device '{name}' offers no f32, i16, i32, or u16 format that rumble can use");
}

fn row_for(names: &[String], default: Option<Device>) -> Option<usize> {
    if names.is_empty() {
        return None;
    }
    let default = default.as_ref().map(device_name);
    let row = default
        .and_then(|name| names.iter().position(|candidate| *candidate == name))
        .unwrap_or(0);
    Some(row)
}

fn devices_where(predicate: fn(&Device) -> bool) -> Vec<Device> {
    let host = cpal::default_host();
    match host.devices() {
        Ok(devices) => devices.filter(predicate).collect(),
        Err(e) => {
            tracing::warn!(error = %e, "failed to enumerate audio devices");
            Vec::new()
        }
    }
}

fn dedup(names: Vec<String>) -> Vec<String> {
    let mut unique: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        if !unique.contains(&name) {
            unique.push(name);
        }
    }
    unique
}
