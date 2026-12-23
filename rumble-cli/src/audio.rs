//! Audio device listing for `rumble devices`, backed by `rumble-app::devices`
//! so the CLI uses the exact same permissive enumeration (including the WASAPI
//! headset-mic fix) as the GUIs.

use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::Device;

pub use rumble_app::devices::{
    device_name, pick_input_config, pick_output_config, resolve_input_device,
    resolve_output_device, PIPELINE_SAMPLE_RATE as OPUS_SAMPLE_RATE,
};

/// Print all input and output devices with their default and supported configs.
pub fn list_devices() -> Result<()> {
    let host = cpal::default_host();

    let default_in = host.default_input_device().map(|d| device_name(&d));
    let default_out = host.default_output_device().map(|d| device_name(&d));

    println!("Input devices:");
    for (i, dev) in rumble_app::devices::input_devices().iter().enumerate() {
        print_device(i, dev, default_in.as_deref(), true);
    }

    println!("\nOutput devices:");
    for (i, dev) in rumble_app::devices::output_devices().iter().enumerate() {
        print_device(i, dev, default_out.as_deref(), false);
    }

    println!(
        "\nSelect a device with `--device <index>` or `--device <name substring>`.\n\
         Streaming uses {OPUS_SAMPLE_RATE} Hz mono internally."
    );
    Ok(())
}

fn print_device(index: usize, dev: &Device, default_name: Option<&str>, input: bool) {
    let name = device_name(dev);
    let marker = if default_name == Some(name.as_str()) {
        " (default)"
    } else {
        ""
    };
    println!("  [{index}] {name}{marker}");

    let default_cfg = if input {
        dev.default_input_config()
    } else {
        dev.default_output_config()
    };
    match default_cfg {
        Ok(c) => println!(
            "        default : {} Hz, {} ch, {:?}",
            c.sample_rate(),
            c.channels(),
            c.sample_format()
        ),
        Err(e) => println!("        default : <unavailable: {e}>"),
    }

    let ranges = if input {
        dev.supported_input_configs()
            .map(|it| it.collect::<Vec<_>>())
    } else {
        dev.supported_output_configs()
            .map(|it| it.collect::<Vec<_>>())
    };
    if let Ok(ranges) = ranges {
        for r in ranges {
            println!(
                "        supports: {}-{} Hz, {} ch, {:?}",
                r.min_sample_rate(),
                r.max_sample_rate(),
                r.channels(),
                r.sample_format()
            );
        }
    }
}
