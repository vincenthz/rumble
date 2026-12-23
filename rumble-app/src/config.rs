//! Persisting the settings (servers, selection, name, hotkey) to a config file.
//!
//! Each platform has its own conventional place for this, and the Windows one is
//! kept exactly as the Win32-only build had it so an existing install keeps its
//! settings:
//!
//! - Windows: `%APPDATA%\rumble\config.toml`
//! - macOS: `~/Library/Application Support/rumble/config.toml`
//! - Linux: `$XDG_CONFIG_HOME/rumble/config.toml`, or `~/.config/rumble/config.toml`
//!
//! Loading is best-effort: a missing or unparseable file falls back to defaults
//! so a broken config never stops the app from starting, and saving logs failures
//! rather than surfacing them.

use std::fs;
use std::path::PathBuf;

use crate::state::AppState;

/// The directory rumble keeps its settings in, or `None` if the environment does
/// not say where the user's data lives.
pub(crate) fn config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        // Roaming application data, which is where a Windows app's settings
        // belong and where the Win32-only build already wrote them.
        Some(PathBuf::from(std::env::var_os("APPDATA")?).join("rumble"))
    }

    #[cfg(target_os = "macos")]
    {
        Some(
            PathBuf::from(std::env::var_os("HOME")?)
                .join("Library")
                .join("Application Support")
                .join("rumble"),
        )
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        // XDG: an absolute `XDG_CONFIG_HOME` wins, otherwise the spec's default.
        // A relative value is required to be ignored rather than resolved.
        let xdg = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let base = match xdg {
            Some(path) => path,
            None => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
        };
        Some(base.join("rumble"))
    }
}

/// The config file, or `None` if [`config_dir`] could not be determined.
pub fn config_path() -> Option<PathBuf> {
    Some(config_dir()?.join("config.toml"))
}

/// Load the persisted settings, or defaults if the file is missing or invalid.
pub fn load() -> AppState {
    let Some(path) = config_path() else {
        return AppState::default();
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return AppState::default();
    };
    let mut state: AppState = match toml::from_str(&text) {
        Ok(state) => state,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "ignoring invalid config");
            return AppState::default();
        }
    };
    // A hand-edited or stale file may point `selected` past the list.
    state.selected = state.selected.filter(|&i| i < state.servers.len());
    state
}

/// Write the settings atomically to the config file (write to a sibling temp
/// file, then rename into place), creating the directory if needed.
pub fn save(state: &AppState) {
    let Some(path) = config_path() else {
        return;
    };
    save_to(&path, state);
}

fn save_to(path: &std::path::Path, state: &AppState) {
    let text = match toml::to_string(state) {
        Ok(text) => text,
        Err(e) => {
            tracing::warn!(error = %e, "failed to serialize config");
            return;
        }
    };
    if let Some(parent) = path.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            tracing::warn!(dir = %parent.display(), error = %e, "failed to create config dir");
            return;
        }
    }
    let tmp = path.with_extension(format!("toml.tmp.{}", std::process::id()));
    if let Err(e) = fs::write(&tmp, &text) {
        tracing::warn!(path = %tmp.display(), error = %e, "failed to write temp config");
        return;
    }
    if fs::rename(&tmp, path).is_err() {
        // On Windows `rename` fails if the destination exists; fall back cleanly.
        let _ = fs::remove_file(path);
        if let Err(e) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            tracing::warn!(path = %path.display(), error = %e, "failed to replace config");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Key, Server};

    /// The whole state, through TOML and back. Guards the field ordering the
    /// `AppState` comment describes: a root scalar written after `servers` would
    /// land inside the last `[[servers]]` table and fail to load.
    #[test]
    fn app_state_round_trips_through_toml() {
        let state = AppState {
            selected: Some(1),
            name: "vincent".to_string(),
            host_port: 4321,
            input_device: Some("USB Mic".to_string()),
            output_device: Some("Headphones".to_string()),
            push_to_talk: true,
            denoise: true,
            vad_enabled: true,
            vad_threshold: 0.65,
            hotkey: Default::default(),
            servers: vec![
                Server {
                    host: "192.168.1.10".to_string(),
                    port: 4000,
                },
                Server {
                    host: "host.local".to_string(),
                    port: 4001,
                },
            ],
        };

        let text = toml::to_string(&state).unwrap();
        let back: AppState = toml::from_str(&text).unwrap();

        assert_eq!(back.selected, Some(1));
        assert_eq!(back.name, "vincent");
        assert_eq!(back.host_port, 4321);
        assert_eq!(back.input_device.as_deref(), Some("USB Mic"));
        assert_eq!(back.output_device.as_deref(), Some("Headphones"));
        assert!(back.push_to_talk);
        assert!(back.vad_enabled);
        assert!((back.vad_threshold - 0.65).abs() < 1e-6);
        assert_eq!(back.hotkey.key, Key::Letter(b'R'));
        assert_eq!(back.servers.len(), 2);
        assert_eq!(
            back.selected_server().map(Server::label).as_deref(),
            Some("host.local:4001")
        );
    }

    /// The config lands in this platform's conventional place. Worth pinning:
    /// a wrong path fails silently — settings simply never come back — and the
    /// Windows one has to keep matching what the Win32-only build wrote.
    #[test]
    fn config_path_is_the_platform_convention() {
        let path = config_path().expect("HOME or APPDATA should be set");
        assert!(path.ends_with("rumble/config.toml"), "{}", path.display());

        let text = path.to_string_lossy();
        #[cfg(windows)]
        assert!(text.contains("AppData"), "{text}");
        #[cfg(target_os = "macos")]
        assert!(text.contains("Library/Application Support"), "{text}");
        #[cfg(not(any(windows, target_os = "macos")))]
        assert!(path.is_absolute(), "{text}");
    }

    /// An empty file is valid TOML, and must give the same thing as no file.
    #[test]
    fn an_empty_config_is_all_defaults() {
        let state: AppState = toml::from_str("").unwrap();
        assert_eq!(state.host_port, crate::state::DEFAULT_PORT);
        assert_eq!(state.hotkey, Default::default());
        assert!(state.denoise);
        assert!(!state.push_to_talk);
        assert!(!state.vad_enabled);
        assert!(state.input_device.is_none());
        assert!(state.output_device.is_none());
        assert!(state.servers.is_empty());
        assert!(state.selected.is_none());
    }

    #[test]
    fn atomic_save_replaces_existing_file_cleanly() {
        let dir = std::env::temp_dir().join(format!("rumble_cfg_test_{}", std::process::id()));
        let path = dir.join("config.toml");
        let s1 = AppState {
            name: "first".into(),
            ..AppState::default()
        };
        save_to(&path, &s1);
        let s2 = AppState {
            name: "second".into(),
            host_port: 4555,
            ..AppState::default()
        };
        save_to(&path, &s2);
        let loaded: AppState = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(loaded.name, "second");
        assert_eq!(loaded.host_port, 4555);
        let _ = fs::remove_dir_all(&dir);
    }
}
