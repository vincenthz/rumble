//! The persisted application state: the configured servers, which one is
//! selected to connect to, the display name shown to other participants, the
//! port to host on, and the recording hotkey.
//!
//! This is what [`crate::config`] round-trips to disk, and what a front-end
//! renders. It is deliberately free of any windowing type, so the Win32 and gpui
//! front-ends hold it the way that suits each: `rumble-win` behind an
//! `Rc<RefCell<_>>` shared between its controls, `rumble-gpui` inside the gpui
//! entity that renders it.

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Default port for hosting and for new servers.
pub const DEFAULT_PORT: u16 = 4000;

/// A server to join, identified by host (IP or hostname) and port.
///
/// A session needs both a TCP control channel and a UDP audio channel, and uses
/// the same port number for each, so there is no transport to choose.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Server {
    pub host: String,
    pub port: u16,
}

impl Server {
    /// `host:port` (or `[host]:port` for bare IPv6 literals), the address used
    /// to connect.
    pub fn label(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// How the server appears in the UI.
    pub fn display(&self) -> String {
        self.label()
    }
}

/// The name to show other participants when none has been chosen yet: the
/// account name, or a neutral fallback.
///
/// Windows sets `USERNAME` and Unix sets `USER`, so both are tried rather than
/// assuming either platform.
pub fn default_name() -> String {
    ["USERNAME", "USER"]
        .into_iter()
        .filter_map(|var| std::env::var(var).ok())
        .map(|name| name.trim().to_string())
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| "guest".to_string())
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

fn default_true() -> bool {
    true
}

fn default_vad_threshold() -> f32 {
    0.5
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// A key that can be bound to the recording hotkey.
///
/// Only the three families the selector offers, which keeps the type total: any
/// `Key` can be named, and every name round-trips. Each front-end maps this onto
/// whatever its platform registers hotkeys with — a Win32 virtual-key code on
/// Windows, a `global_hotkey` code elsewhere — so no platform's numbering leaks
/// into the persisted config.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    /// `A`–`Z`, held as the uppercase ASCII byte.
    Letter(u8),
    /// `0`–`9`, held as the ASCII byte.
    Digit(u8),
    /// `F1`–`F12`, held as 1–12.
    Function(u8),
}

impl Default for Key {
    fn default() -> Self {
        Key::Letter(b'R')
    }
}

impl Key {
    /// How the key is written, both in the UI and in the config file.
    pub fn name(&self) -> String {
        match self {
            Key::Letter(c) | Key::Digit(c) => (*c as char).to_string(),
            Key::Function(n) => format!("F{n}"),
        }
    }

    /// Parse a [`Key::name`]. Case-insensitive for letters and `F`-keys.
    pub fn from_name(name: &str) -> Option<Self> {
        let name = name.trim();
        // An `F` followed by digits is a function key; an `F` on its own is the
        // letter, so the prefix alone does not decide it.
        if let Some(digits) = name.strip_prefix(['F', 'f']).filter(|d| !d.is_empty()) {
            // Guard the range: `F0` and `F13` are not offered, so they are not
            // representable, and silently clamping them would be worse than
            // falling back to the default.
            return match digits.parse::<u8>() {
                Ok(n) if (1..=12).contains(&n) => Some(Key::Function(n)),
                _ => None,
            };
        }
        let mut chars = name.chars();
        let (c, rest) = (chars.next()?, chars.next());
        if rest.is_some() {
            return None;
        }
        match c.to_ascii_uppercase() {
            c @ 'A'..='Z' => Some(Key::Letter(c as u8)),
            c @ '0'..='9' => Some(Key::Digit(c as u8)),
            _ => None,
        }
    }

    /// The Win32 virtual-key code for this key.
    ///
    /// Used by `rumble-win` for `RegisterHotKey`, and to read configs written
    /// before the key was stored by name — see [`Key::from_vk`]. Letters and
    /// digits share their ASCII value, and `VK_F1` is `0x70`.
    pub fn vk(&self) -> u32 {
        match self {
            Key::Letter(c) | Key::Digit(c) => *c as u32,
            Key::Function(n) => 0x70 + (*n as u32 - 1),
        }
    }

    /// The inverse of [`Key::vk`], for the legacy config format.
    pub fn from_vk(vk: u32) -> Option<Self> {
        match vk {
            0x41..=0x5A => Some(Key::Letter(vk as u8)), // 'A'..='Z'
            0x30..=0x39 => Some(Key::Digit(vk as u8)),  // '0'..='9'
            0x70..=0x7B => Some(Key::Function((vk - 0x70) as u8 + 1)),
            _ => None,
        }
    }

    /// The keys offered in the hotkey selector: letters, then digits, then
    /// `F1`–`F12`.
    pub fn choices() -> Vec<Key> {
        (b'A'..=b'Z')
            .map(Key::Letter)
            .chain((b'0'..=b'9').map(Key::Digit))
            .chain((1..=12).map(Key::Function))
            .collect()
    }
}

impl Serialize for Key {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.name())
    }
}

impl<'de> Deserialize<'de> for Key {
    /// Accepts either a name (`key = "R"`) or a bare Win32 virtual-key code
    /// (`vk = 82`), which is how the field was written before the key was stored
    /// by name. A config in the old form is migrated the next time it is saved.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;

        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = Key;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a key name such as \"R\", \"7\" or \"F5\"")
            }

            fn visit_str<E: de::Error>(self, name: &str) -> Result<Key, E> {
                Key::from_name(name).ok_or_else(|| E::custom(format!("unknown key '{name}'")))
            }

            fn visit_u64<E: de::Error>(self, vk: u64) -> Result<Key, E> {
                u32::try_from(vk)
                    .ok()
                    .and_then(Key::from_vk)
                    .ok_or_else(|| E::custom(format!("unknown virtual-key code {vk}")))
            }

            fn visit_i64<E: de::Error>(self, vk: i64) -> Result<Key, E> {
                let code = u64::try_from(vk)
                    .map_err(|_| E::custom(format!("unknown virtual-key code {vk}")))?;
                self.visit_u64(code)
            }
        }

        deserializer.deserialize_any(KeyVisitor)
    }
}

// ---------------------------------------------------------------------------
// Hotkey
// ---------------------------------------------------------------------------

/// The recording hotkey: a set of modifiers plus a [`Key`].
///
/// Held as intent rather than as any platform's encoding, so the same config
/// file means the same combination everywhere and each front-end does its own
/// mapping when it registers it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(default)] // tolerate a partial [hotkey] table in the config file
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// The platform's own modifier: Windows on Windows, Command on macOS, Super
    /// on Linux. Named `win` in configs written by the Win32-only build.
    #[serde(alias = "win")]
    pub meta: bool,
    #[serde(alias = "vk")]
    pub key: Key,
}

impl Default for Hotkey {
    fn default() -> Self {
        // Ctrl+Alt+R.
        Self {
            ctrl: true,
            alt: true,
            shift: false,
            meta: false,
            key: Key::Letter(b'R'),
        }
    }
}

impl Hotkey {
    /// A global hotkey needs at least one modifier — a bare key would be grabbed
    /// system-wide, which we refuse to register.
    pub fn has_modifier(&self) -> bool {
        self.ctrl || self.alt || self.shift || self.meta
    }

    /// Human-readable form, e.g. `Ctrl+Alt+R`, using each platform's own names
    /// for the modifiers.
    pub fn label(&self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push(ALT_NAME);
        }
        if self.shift {
            parts.push("Shift");
        }
        if self.meta {
            parts.push(META_NAME);
        }
        let key = self.key.name();
        if parts.is_empty() {
            key
        } else {
            format!("{}+{}", parts.join("+"), key)
        }
    }
}

/// What the platform calls its own modifier key.
pub const META_NAME: &str = if cfg!(windows) {
    "Win"
} else if cfg!(target_os = "macos") {
    "Cmd"
} else {
    "Super"
};

/// macOS labels this key Option rather than Alt.
pub const ALT_NAME: &str = if cfg!(target_os = "macos") {
    "Option"
} else {
    "Alt"
};

// ---------------------------------------------------------------------------
// Application state
// ---------------------------------------------------------------------------

// Field order matters for the TOML config: root scalars must precede tables and
// arrays-of-tables, so the scalars come before `hotkey` and `servers`.
#[derive(Serialize, Deserialize)]
pub struct AppState {
    /// Index into `servers` of the server to connect to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<usize>,
    /// Display name sent to the server when joining, and shown to everyone else.
    #[serde(default = "default_name")]
    pub name: String,
    /// Port to listen on when hosting a session.
    #[serde(default = "default_port")]
    pub host_port: u16,
    /// Persisted input device name (`None` = system default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_device: Option<String>,
    /// Persisted output device name (`None` = system default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_device: Option<String>,
    /// Hold hotkey to talk (`true`) vs press to toggle mute (`false`).
    #[serde(default)]
    pub push_to_talk: bool,
    /// Enable RNNoise noise suppression (default `true`).
    #[serde(default = "default_true")]
    pub denoise: bool,
    /// Enable voice-activity gating while unmuted so silence costs zero bandwidth.
    #[serde(default)]
    pub vad_enabled: bool,
    /// Voice-activity gate threshold (`0.0..=1.0`, default `0.5`).
    #[serde(default = "default_vad_threshold")]
    pub vad_threshold: f32,
    /// The global recording hotkey.
    #[serde(default)]
    pub hotkey: Hotkey,
    #[serde(default)]
    pub servers: Vec<Server>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            selected: None,
            name: default_name(),
            host_port: DEFAULT_PORT,
            input_device: None,
            output_device: None,
            push_to_talk: false,
            denoise: true,
            vad_enabled: false,
            vad_threshold: 0.5,
            hotkey: Hotkey::default(),
            servers: Vec::new(),
        }
    }
}

impl AppState {
    /// The currently selected server, if any.
    pub fn selected_server(&self) -> Option<&Server> {
        self.selected.and_then(|i| self.servers.get(i))
    }

    /// The display name to join with, falling back if it has been cleared.
    pub fn display_name(&self) -> String {
        let trimmed = self.name.trim();
        if trimmed.is_empty() {
            default_name()
        } else {
            trimmed.to_string()
        }
    }

    /// Build [`crate::engine::SessionOptions`] from persisted audio preferences
    /// plus an optional per-session room password.
    pub fn session_options(&self, password: Option<String>) -> crate::engine::SessionOptions {
        crate::engine::SessionOptions {
            password: password.filter(|p| !p.is_empty()),
            denoise: self.denoise,
            vad_threshold: if self.vad_enabled {
                self.vad_threshold.clamp(0.05, 0.99)
            } else {
                0.0
            },
            ..crate::engine::SessionOptions::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names_round_trip() {
        for key in Key::choices() {
            assert_eq!(Key::from_name(&key.name()), Some(key), "{key:?}");
        }
    }

    #[test]
    fn key_vk_codes_round_trip() {
        for key in Key::choices() {
            assert_eq!(Key::from_vk(key.vk()), Some(key), "{key:?}");
        }
    }

    #[test]
    fn key_names_are_case_insensitive() {
        assert_eq!(Key::from_name("r"), Some(Key::Letter(b'R')));
        assert_eq!(Key::from_name("f5"), Some(Key::Function(5)));
    }

    #[test]
    fn unrepresentable_key_names_are_rejected() {
        for name in ["", "F0", "F13", "RR", "Enter", "-"] {
            assert_eq!(Key::from_name(name), None, "{name:?}");
        }
    }

    #[test]
    fn hotkey_round_trips_through_toml() {
        let hotkey = Hotkey {
            ctrl: false,
            alt: true,
            shift: true,
            meta: true,
            key: Key::Function(9),
        };
        let text = toml::to_string(&hotkey).unwrap();
        assert!(text.contains(r#"key = "F9""#), "{text}");
        assert_eq!(toml::from_str::<Hotkey>(&text).unwrap(), hotkey);
    }

    /// Configs written by the Win32-only build stored the key as a virtual-key
    /// code under `vk`, and the meta modifier as `win`.
    #[test]
    fn legacy_win32_hotkey_is_migrated() {
        let legacy = "ctrl = true\nalt = false\nshift = false\nwin = true\nvk = 118\n";
        let hotkey: Hotkey = toml::from_str(legacy).unwrap();
        assert_eq!(
            hotkey,
            Hotkey {
                ctrl: true,
                alt: false,
                shift: false,
                meta: true,
                key: Key::Function(7), // 118 == 0x76 == VK_F7
            }
        );
    }

    /// A `[hotkey]` table missing fields, which `#[serde(default)]` is there to
    /// tolerate.
    #[test]
    fn partial_hotkey_table_falls_back_to_defaults() {
        let hotkey: Hotkey = toml::from_str("shift = true\n").unwrap();
        assert_eq!(
            hotkey,
            Hotkey {
                shift: true,
                ..Hotkey::default()
            }
        );
    }

    #[test]
    fn a_hotkey_needs_a_modifier() {
        assert!(Hotkey::default().has_modifier());
        let bare = Hotkey {
            ctrl: false,
            alt: false,
            shift: false,
            meta: false,
            ..Hotkey::default()
        };
        assert!(!bare.has_modifier());
    }

    #[test]
    fn selection_past_the_end_has_no_server() {
        let state = AppState {
            selected: Some(3),
            ..AppState::default()
        };
        assert!(state.selected_server().is_none());
    }

    #[test]
    fn a_blank_name_falls_back() {
        let state = AppState {
            name: "   ".to_string(),
            ..AppState::default()
        };
        assert_eq!(state.display_name(), default_name());
    }

    #[test]
    fn server_label_brackets_bare_ipv6_addresses() {
        let v4 = Server {
            host: "192.168.1.10".into(),
            port: 4000,
        };
        assert_eq!(v4.label(), "192.168.1.10:4000");

        let v6_bare = Server {
            host: "::1".into(),
            port: 4000,
        };
        assert_eq!(v6_bare.label(), "[::1]:4000");

        let v6_bracketed = Server {
            host: "[fe80::1]".into(),
            port: 4000,
        };
        assert_eq!(v6_bracketed.label(), "[fe80::1]:4000");
    }
}
