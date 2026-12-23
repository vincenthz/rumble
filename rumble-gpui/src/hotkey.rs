//! Grabbing the recording hotkey system-wide.
//!
//! The point of this hotkey is to work while rumble is *not* the focused window —
//! that is what makes it usable mid-game or mid-meeting — so it cannot be a gpui
//! key binding, which only fires while the window has focus. `RegisterHotKey` has
//! no cross-platform equivalent, so this goes through
//! [`global-hotkey`](https://docs.rs/global-hotkey), which grabs the combination
//! with Carbon's `RegisterEventHotKey` on macOS (no Accessibility permission
//! needed, unlike an event tap) and with an X11 passive grab on Linux.
//!
//! **Wayland has no way to do this.** There is no protocol for an ordinary
//! client to grab a key system-wide, and the X11 grab only reaches XWayland
//! clients, so on a Wayland session [`GlobalHotkey::set`] reports failure and the
//! window says the hotkey is unavailable rather than pretending it works.
//!
//! The handler flips the shared transmit flag directly, on whichever thread the
//! platform delivers the event on. That is deliberate: the encoder thread reads
//! the same flag, so audio starts and stops the moment the key is pressed rather
//! than waiting for the window to notice and repaint.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Context as _, Result};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

use rumble_app::state::{Hotkey, Key};

/// The live system-wide registration for the recording hotkey.
///
/// One combination at a time: [`set`](Self::set) releases whatever was grabbed
/// before it. Dropping this releases the grab.
pub struct GlobalHotkey {
    manager: GlobalHotKeyManager,
    /// What is currently grabbed, so it can be released before the next grab and
    /// so the window can tell whether the grab succeeded.
    registered: Option<HotKey>,
}

impl GlobalHotkey {
    /// Create the manager and install the handler that drives `recording`
    /// whenever `in_call` is true: hold-to-talk when `push_to_talk` is set, or
    /// toggle on key press otherwise.
    ///
    /// On macOS this must happen on the main thread, which is where gpui runs the
    /// callback that builds the window.
    pub fn new(
        recording: Arc<AtomicBool>,
        in_call: Arc<AtomicBool>,
        push_to_talk: Arc<AtomicBool>,
    ) -> Result<Self> {
        let manager =
            GlobalHotKeyManager::new().context("failed to initialize the global hotkey manager")?;

        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            if !in_call.load(Ordering::Relaxed) {
                return;
            }
            if push_to_talk.load(Ordering::Relaxed) {
                match event.state() {
                    HotKeyState::Pressed => recording.store(true, Ordering::Relaxed),
                    HotKeyState::Released => recording.store(false, Ordering::Relaxed),
                }
            } else if event.state() == HotKeyState::Pressed {
                recording.fetch_xor(true, Ordering::Relaxed);
            }
        }));

        Ok(Self {
            manager,
            registered: None,
        })
    }

    /// Grab `hotkey`, releasing whatever was grabbed before.
    ///
    /// A combination with no modifier is refused rather than registered: a bare
    /// key would be taken from every other application on the machine.
    pub fn set(&mut self, hotkey: &Hotkey) -> Result<()> {
        if let Some(previous) = self.registered.take() {
            // A failure here would leave us unable to re-grab, but there is
            // nothing useful to do about it and reporting it would mask the
            // result of the registration the caller actually asked for.
            let _ = self.manager.unregister(previous);
        }

        if !hotkey.has_modifier() {
            return Ok(());
        }

        let combination = HotKey::new(Some(modifiers(hotkey)), code(hotkey.key)?);
        self.manager
            .register(combination)
            .with_context(|| format!("failed to grab {}", hotkey.label()))?;
        self.registered = Some(combination);
        Ok(())
    }

    /// Whether a combination is currently grabbed.
    pub fn is_registered(&self) -> bool {
        self.registered.is_some()
    }
}

/// Translate the modifiers rumble stores into `global-hotkey`'s bitflags.
///
/// `META` is the platform's own key: both the macOS and X11 backends treat
/// `META` and `SUPER` alike, so Command and Super need no distinction here.
fn modifiers(hotkey: &Hotkey) -> Modifiers {
    let mut mods = Modifiers::empty();
    if hotkey.ctrl {
        mods |= Modifiers::CONTROL;
    }
    if hotkey.alt {
        mods |= Modifiers::ALT;
    }
    if hotkey.shift {
        mods |= Modifiers::SHIFT;
    }
    if hotkey.meta {
        mods |= Modifiers::META;
    }
    mods
}

/// The physical key code for a [`Key`].
///
/// `global-hotkey` names keys the way the W3C UI Events spec does — `KeyR`,
/// `Digit7`, `F5` — which is exactly the shape rumble's three key families take,
/// so the name is built and parsed rather than matched out over 48 arms.
fn code(key: Key) -> Result<Code> {
    let name = match key {
        Key::Letter(c) => format!("Key{}", c as char),
        Key::Digit(c) => format!("Digit{}", c as char),
        Key::Function(n) => format!("F{n}"),
    };
    name.parse()
        .map_err(|_| anyhow!("'{}' is not a key this platform can grab", key.name()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every key the selector offers must map to a real code, or a user could
    /// choose one that silently fails to register.
    #[test]
    fn every_offered_key_has_a_code() {
        for key in Key::choices() {
            assert!(code(key).is_ok(), "{key:?} ({})", key.name());
        }
    }

    #[test]
    fn key_codes_are_the_expected_ones() {
        assert_eq!(code(Key::Letter(b'R')).unwrap(), Code::KeyR);
        assert_eq!(code(Key::Digit(b'7')).unwrap(), Code::Digit7);
        assert_eq!(code(Key::Function(5)).unwrap(), Code::F5);
    }

    #[test]
    fn modifiers_are_translated() {
        let hotkey = Hotkey {
            ctrl: true,
            alt: true,
            shift: false,
            meta: true,
            key: Key::Letter(b'R'),
        };
        let mods = modifiers(&hotkey);
        assert!(mods.contains(Modifiers::CONTROL | Modifiers::ALT | Modifiers::META));
        assert!(!mods.contains(Modifiers::SHIFT));
    }
}
